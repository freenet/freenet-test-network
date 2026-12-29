//! Tells whether the test run that owns a run directory or a Docker resource is still going.
//!
//! Every run holds an exclusive lock on `owner.lock` in its run directory for as long as
//! it lives. The operating system releases the lock when the process ends, however it
//! ends, so another process can tell a crashed run from one that is still going without
//! comparing process ids.

use crate::Result;
use std::fs::{self, File, TryLockError};
use std::path::{Path, PathBuf};
use std::time::Duration;

const LOCK_FILE: &str = "owner.lock";

/// Age after which something is removed although its owner cannot be checked: it was
/// made by a version without the lock, or its run directory is gone or not readable.
/// Longer than any test run is expected to take.
const UNKNOWN_OWNER_MAX_AGE: Duration = Duration::from_secs(60 * 60);

/// The lock a run holds on its run directory. Dropping it marks the run as ended.
pub(crate) struct RunLock {
    path: PathBuf,
    _file: File,
}

impl RunLock {
    /// Take the lock of a newly created run directory.
    pub(crate) fn acquire(run_root: &Path) -> Result<Self> {
        // Absolute, because other processes read this path from a Docker label.
        let path = std::path::absolute(run_root)?.join(LOCK_FILE);
        // Lock the file before it gets its final name, so that nobody can find an
        // `owner.lock` of a live run that is not locked yet.
        let pending = path.with_extension("lock.new");
        let file = File::create(&pending)?;
        match file.try_lock() {
            Ok(()) => fs::rename(&pending, &path)?,
            // Without an `owner.lock`, others fall back to the age limit.
            Err(err) => {
                tracing::warn!(
                    %err,
                    path = %pending.display(),
                    "Cannot lock the run directory; other runs will treat it as abandoned after an hour"
                );
                let _ = fs::remove_file(&pending);
            }
        }
        Ok(Self { path, _file: file })
    }

    pub(crate) fn path(&self) -> &Path {
        &self.path
    }
}

/// What a lock file says about the run that made it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Owner {
    Running,
    Ended,
    Unknown,
}

impl Owner {
    pub(crate) fn of_lock_file(path: &Path) -> Self {
        let Ok(file) = File::open(path) else {
            return Owner::Unknown;
        };
        // A shared lock, so that two processes checking at once do not see each other.
        match file.try_lock_shared() {
            Ok(()) => Owner::Ended,
            Err(TryLockError::WouldBlock) => Owner::Running,
            Err(TryLockError::Error(_)) => Owner::Unknown,
        }
    }

    pub(crate) fn of_run_directory(run_root: &Path) -> Self {
        Self::of_lock_file(&run_root.join(LOCK_FILE))
    }

    /// Whether something this owner left behind may be removed. `age` is `None` if it
    /// is not known.
    pub(crate) fn allows_removal(self, age: Option<Duration>) -> bool {
        match self {
            Owner::Running => false,
            Owner::Ended => true,
            Owner::Unknown => age.is_some_and(|age| age >= UNKNOWN_OWNER_MAX_AGE),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn owner_is_running_until_the_lock_is_dropped() {
        let dir = std::env::temp_dir().join(format!("ftn-run-lock-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        assert_eq!(Owner::of_run_directory(&dir), Owner::Unknown);

        // The base directory may be configured as a relative path.
        let up = "../".repeat(std::env::current_dir().unwrap().components().count());
        let relative = Path::new(&up).join(dir.strip_prefix("/").unwrap());
        let lock = RunLock::acquire(&relative).unwrap();
        assert!(lock.path().is_absolute());
        assert_eq!(Owner::of_lock_file(lock.path()), Owner::Running);
        assert_eq!(Owner::of_run_directory(&dir), Owner::Running);

        drop(lock);
        assert_eq!(Owner::of_run_directory(&dir), Owner::Ended);

        // Another process that is checking at the same moment does not look like an owner.
        let checker = File::open(dir.join(LOCK_FILE)).unwrap();
        checker.try_lock_shared().unwrap();
        assert_eq!(Owner::of_run_directory(&dir), Owner::Ended);
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn removal_depends_on_age_only_when_the_owner_is_unknown() {
        let young = Some(UNKNOWN_OWNER_MAX_AGE - Duration::from_secs(1));
        let old = Some(UNKNOWN_OWNER_MAX_AGE);
        for (owner, age, removable) in [
            (Owner::Running, young, false),
            (Owner::Running, old, false),
            (Owner::Running, None, false),
            (Owner::Ended, young, true),
            (Owner::Ended, old, true),
            (Owner::Ended, None, true),
            (Owner::Unknown, young, false),
            (Owner::Unknown, old, true),
            (Owner::Unknown, None, false),
        ] {
            assert_eq!(owner.allows_removal(age), removable, "{owner:?} {age:?}");
        }
    }
}

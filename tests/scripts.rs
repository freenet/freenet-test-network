//! Runs the log scripts in `scripts/` against small fixture logs.
//!
//! Uses only `std`, and a fake `docker` on `PATH`, so it needs neither a Freenet
//! binary nor a Docker daemon.
#![cfg(unix)]

use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

const TX: &str = "01KB1CERB6N7KT9XD0F0JR6F80";

/// A scratch directory holding `logs/`, `bin/` (first on `PATH`) and `tmp/` (`TMPDIR`).
struct Fixture {
    root: PathBuf,
}

impl Fixture {
    fn new(test: &str) -> Self {
        let root = std::env::temp_dir().join(format!("ftn-scripts-{}-{test}", std::process::id()));
        for dir in ["logs", "bin", "tmp"] {
            fs::create_dir_all(root.join(dir)).unwrap();
        }
        Self { root }
    }

    fn logs(&self) -> PathBuf {
        self.root.join("logs")
    }

    fn peer_log(&self, peer: &str, content: &str) {
        let dir = self.logs().join(peer);
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join("peer.log"), content).unwrap();
    }

    fn fake_docker(&self, body: &str) {
        let path = self.root.join("bin/docker");
        fs::write(&path, format!("#!/bin/bash\n{body}\n")).unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(0o755)).unwrap();
    }

    /// Run a script and check that it leaves no temp files behind.
    fn run(&self, script: &str, args: &[&str]) -> Output {
        let script = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("scripts")
            .join(script);
        let path = format!(
            "{}:{}",
            self.root.join("bin").display(),
            std::env::var("PATH").unwrap()
        );
        let out = Command::new(script)
            .args(args)
            .env("PATH", path)
            .env("TMPDIR", self.root.join("tmp"))
            .output()
            .unwrap();
        let left: Vec<_> = fs::read_dir(self.root.join("tmp")).unwrap().collect();
        assert!(left.is_empty(), "temp files left behind: {left:?}");
        out
    }

    /// Run a script that must succeed, and return its stdout lines.
    fn lines(&self, script: &str, args: &[&str]) -> Vec<String> {
        let out = self.run(script, args);
        assert!(out.status.success(), "{out:?}");
        stdout_lines(out.stdout)
    }

    fn aggregate(&self, args: &[&str]) -> Vec<String> {
        let logs = self.logs();
        let mut all = vec![logs.to_str().unwrap()];
        all.extend(args);
        self.lines("aggregate-logs.sh", &all)
    }

    fn trace(&self) -> Vec<String> {
        self.lines("trace-tx.sh", &[TX, self.logs().to_str().unwrap()])
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.root);
    }
}

fn stdout_lines(stdout: Vec<u8>) -> Vec<String> {
    let text = String::from_utf8(stdout).unwrap();
    text.lines().map(str::to_owned).collect()
}

/// The trace's log lines: those that start with a peer label.
fn messages(lines: &[String]) -> Vec<&str> {
    lines
        .iter()
        .map(String::as_str)
        .filter(|l| l.starts_with('['))
        .collect()
}

#[test]
fn trace_survives_peers_without_the_transaction() {
    let f = Fixture::new("trace-missing");
    f.peer_log(
        "gw0",
        &format!("2025-11-27T00:00:01.000000Z  INFO tx={TX}\n"),
    );
    f.peer_log("peer1", "2025-11-27T00:00:02.000000Z  INFO unrelated\n");

    let out = f.trace();
    assert_eq!(
        messages(&out),
        [format!("[gw0] 2025-11-27T00:00:01.000000Z  INFO tx={TX}")]
    );
    assert!(out.contains(&"Total messages: 1".to_owned()), "{out:?}");
    assert!(out.contains(&"Peers involved: gw0".to_owned()), "{out:?}");
}

#[test]
fn trace_reports_a_transaction_no_peer_saw() {
    let f = Fixture::new("trace-none");
    f.peer_log("gw0", "2025-11-27T00:00:01.000000Z  INFO unrelated\n");
    let expected = format!("No messages found for transaction {TX}");
    assert!(f.trace().contains(&expected));
}

#[test]
fn trace_is_in_time_order_across_peers() {
    let f = Fixture::new("trace-order");
    f.peer_log(
        "gw0",
        &format!(
            "2025-11-27T00:00:01.000000Z  INFO a {TX}\n\
             2025-11-27T00:00:03.000000Z  INFO c {TX}\n"
        ),
    );
    // The timestamp is coloured, as in real logs, and the backslash must survive.
    f.peer_log(
        "peer1",
        &format!("\x1b[2m2025-11-27T00:00:02.000000Z\x1b[0m  INFO b\\n {TX}\n"),
    );
    assert_eq!(
        messages(&f.trace()),
        [
            format!("[gw0] 2025-11-27T00:00:01.000000Z  INFO a {TX}"),
            format!("[peer1] 2025-11-27T00:00:02.000000Z  INFO b\\n {TX}"),
            format!("[gw0] 2025-11-27T00:00:03.000000Z  INFO c {TX}"),
        ]
    );
}

#[test]
fn trace_colours_a_line_without_changing_its_text() {
    let f = Fixture::new("trace-colour");
    let line = format!("2025-11-27T00:00:01.000000Z  INFO Connected \\n {TX}");
    f.peer_log("gw0", &format!("{line}\n"));
    let expected = format!("\x1b[32m[gw0] {line}\x1b[0m");
    assert!(f.trace().contains(&expected));
}

#[test]
fn trace_rejects_a_missing_log_directory() {
    let f = Fixture::new("trace-bad-dir");
    f.fake_docker("exit 0");
    let out = f.run("trace-tx.sh", &[TX, "/nonexistent/logs"]);
    assert!(!out.status.success());
    assert!(String::from_utf8_lossy(&out.stderr).contains("not a directory"));
}

#[test]
fn docker_trace_skips_containers_without_the_transaction() {
    let f = Fixture::new("docker-missing");
    f.fake_docker(&format!(
        r#"case "$1 ${{!#}}" in
    ps*) printf '%s\n' freenet-nat-x-router-1 freenet-nat-x-gone-1 freenet-nat-x-gw-0 freenet-nat-x-peer-1 ;;
    *router-1) echo 'router ready' ;;
    *gone-1) echo 'No such container' >&2; exit 1 ;;
    *gw-0) echo '2025-11-27T00:00:02.000000Z  INFO tx={TX}' ;;
    *peer-1) echo '2025-11-27T00:00:01.000000Z  INFO tx={TX}' >&2 ;;
esac"#
    ));
    let out = f.run("trace-tx.sh", &[TX]);
    assert!(out.status.success(), "{out:?}");
    let warnings = String::from_utf8(out.stderr).unwrap();
    assert_eq!(
        warnings,
        "Warning: could not read the logs of freenet-nat-x-gone-1\n"
    );
    let out = stdout_lines(out.stdout);
    assert_eq!(
        messages(&out),
        [
            format!("[peer1] 2025-11-27T00:00:01.000000Z  INFO tx={TX}"),
            format!("[gw0] 2025-11-27T00:00:02.000000Z  INFO tx={TX}"),
        ]
    );
}

#[test]
fn docker_trace_reports_docker_failure() {
    let f = Fixture::new("docker-down");
    f.fake_docker("echo 'Cannot connect to the Docker daemon' >&2; exit 1");
    let out = f.run("trace-tx.sh", &[TX]);
    assert!(!out.status.success());
    assert!(String::from_utf8_lossy(&out.stderr).contains("Cannot connect to the Docker daemon"));
    assert!(!String::from_utf8_lossy(&out.stdout).contains("No messages found"));
}

#[test]
fn aggregate_merges_peers_by_time() {
    let f = Fixture::new("agg-order");
    f.peer_log(
        "gw0",
        "2025-11-27T00:00:01.000000Z  INFO a\n2025-11-27T00:00:04.000000Z  INFO d\n",
    );
    f.peer_log(
        "peer1",
        "2025-11-27T00:00:02.000000Z  INFO b\n2025-11-27T00:00:03.000000Z  INFO c\n",
    );
    assert_eq!(
        f.aggregate(&[]),
        [
            "[gw0] 2025-11-27T00:00:01.000000Z  INFO a",
            "[peer1] 2025-11-27T00:00:02.000000Z  INFO b",
            "[peer1] 2025-11-27T00:00:03.000000Z  INFO c",
            "[gw0] 2025-11-27T00:00:04.000000Z  INFO d",
        ]
    );
    assert_eq!(
        f.aggregate(&["--last", "1"]),
        ["[gw0] 2025-11-27T00:00:04.000000Z  INFO d"]
    );
    assert_eq!(
        f.aggregate(&["--peer", "peer1", "--grep", "INFO b"]),
        ["[peer1] 2025-11-27T00:00:02.000000Z  INFO b"]
    );
}

/// Freenet logs with tracing-subscriber's `pretty` format: two spaces, a coloured
/// timestamp, then indented detail lines and a blank line.
#[test]
fn scripts_understand_the_format_freenet_writes() {
    let entry = |second: u32, text: &str| {
        format!(
            "  \x1b[2m2025-11-27T00:00:0{second}.000000Z\x1b[0m \x1b[32m INFO\x1b[0m {text}\n\
             \x20   \x1b[2;3mat\x1b[0m src/node.rs:1\n\n"
        )
    };
    let f = Fixture::new("pretty");
    f.peer_log("gw0", &(entry(1, TX) + &entry(3, TX)));
    f.peer_log("peer1", &entry(2, TX));

    let stamp = |peer: &str, second: u32| format!("[{peer}] 2025-11-27T00:00:0{second}.000000Z");
    let order = [("gw0", 1), ("peer1", 2), ("gw0", 3)];
    let heads = order.map(|(peer, second)| format!("{}  INFO {TX}", stamp(peer, second)));
    assert_eq!(messages(&f.trace()), heads);

    let mut all = Vec::new();
    for ((peer, second), head) in order.into_iter().zip(heads) {
        let ts = stamp(peer, second);
        all.extend([head, format!("{ts}     at src/node.rs:1"), format!("{ts} ")]);
    }
    assert_eq!(f.aggregate(&[]), all);
}

#[test]
fn aggregate_filters_take_text_that_looks_like_an_option() {
    let f = Fixture::new("agg-dash");
    f.peer_log("gw0", "2025-11-27T00:00:01.000000Z  INFO -x a.b\n");
    assert_eq!(f.aggregate(&["--grep", "-x"]).len(), 1);
    assert_eq!(f.aggregate(&["--trace", "-x a.b"]).len(), 1);
    assert_eq!(f.aggregate(&["--trace", "a.*b"]).len(), 0);
}

#[test]
fn aggregate_keeps_lines_without_a_timestamp() {
    let f = Fixture::new("agg-panic");
    // Ends without a newline, as a log cut short by a crash can.
    f.peer_log(
        "gw0",
        "starting up\n\
         2025-11-27T00:00:01.000000Z  INFO a\n\
         thread 'main' panicked at src/main.rs:1:1:\n\
         \x20  0: rust_begin_unwind\n\
         \x20  1: core::panicking::panic_fmt",
    );
    f.peer_log("peer1", "2025-11-27T00:00:02.000000Z  INFO b\n");
    assert_eq!(
        f.aggregate(&[]),
        [
            "[gw0] 0000-00-00T00:00:00Z starting up",
            "[gw0] 2025-11-27T00:00:01.000000Z  INFO a",
            "[gw0] 2025-11-27T00:00:01.000000Z thread 'main' panicked at src/main.rs:1:1:",
            "[gw0] 2025-11-27T00:00:01.000000Z    0: rust_begin_unwind",
            "[gw0] 2025-11-27T00:00:01.000000Z    1: core::panicking::panic_fmt",
            "[peer1] 2025-11-27T00:00:02.000000Z  INFO b",
        ]
    );
    assert_eq!(
        f.aggregate(&["--grep", "panicked"]),
        ["[gw0] 2025-11-27T00:00:01.000000Z thread 'main' panicked at src/main.rs:1:1:"]
    );
}

/// Two networks can be running at once, so a container cannot be matched to a log
/// directory by name. The script must say what is missing and not ask Docker.
#[test]
fn aggregate_warns_about_a_peer_without_a_log_file() {
    let f = Fixture::new("agg-no-log");
    f.peer_log("gw0", "2025-11-27T00:00:01.000000Z  INFO a\n");
    fs::create_dir_all(f.logs().join("peer1")).unwrap();
    let called = f.root.join("docker-called");
    f.fake_docker(&format!("touch '{}'", called.display()));

    let logs = f.logs();
    let logs = logs.to_str().unwrap();
    let out = f.run("aggregate-logs.sh", &[logs]);
    assert!(out.status.success(), "{out:?}");
    assert_eq!(
        String::from_utf8(out.stderr).unwrap(),
        format!(
            "Warning: peer1 is left out: {logs}/peer1/peer.log not found \
             (for a running container, use docker logs)\n"
        )
    );
    assert_eq!(
        stdout_lines(out.stdout),
        ["[gw0] 2025-11-27T00:00:01.000000Z  INFO a"]
    );
    assert!(!called.exists(), "the script asked Docker");
}

/// A remote peer has two directories: `<id>`, which never gets a log, and
/// `<id>-cache`, where its log is downloaded.
#[test]
fn aggregate_does_not_warn_about_a_remote_peer_with_a_downloaded_log() {
    let f = Fixture::new("agg-remote");
    fs::create_dir_all(f.logs().join("gw0")).unwrap();
    f.peer_log("gw0-cache", "2025-11-27T00:00:01.000000Z  INFO a\n");
    let out = f.run("aggregate-logs.sh", &[f.logs().to_str().unwrap()]);
    assert!(out.status.success(), "{out:?}");
    assert_eq!(String::from_utf8(out.stderr).unwrap(), "");
    assert_eq!(
        stdout_lines(out.stdout),
        ["[gw0-cache] 2025-11-27T00:00:01.000000Z  INFO a"]
    );
}

use crate::{process::ProcessState, Result, TestNetwork};
use chrono::{DateTime, Utc};
use std::cmp::Ordering;
use std::collections::HashMap;
use std::fs::File;
use std::io::{BufRead, BufReader};
use std::path::{Path, PathBuf};

/// A log entry from a peer with timestamp
#[derive(Debug, Clone)]
pub struct LogEntry {
    pub peer_id: String,
    pub timestamp_raw: Option<String>,
    pub timestamp: Option<DateTime<Utc>>,
    pub level: Option<String>,
    pub message: String,
}

impl std::fmt::Display for LogEntry {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "[{}]", self.peer_id)?;
        if let Some(timestamp) = &self.timestamp_raw {
            write!(f, " [{timestamp}]")?;
        }
        if let Some(level) = &self.level {
            write!(f, " {level}:")?;
        }
        write!(f, " {}", self.message)
    }
}

/// The last entries of one node's log. The middle of a very long entry is left out: a
/// backtrace belongs to the entry before it, and so does all output without timestamps.
pub(crate) fn log_tail(entries: &[LogEntry]) -> String {
    const ENTRIES: usize = 10;
    const LINES_AT_EACH_END: usize = 15;

    let mut tail = Vec::new();
    for entry in &entries[entries.len().saturating_sub(ENTRIES)..] {
        let text = entry.to_string();
        let mut lines: Vec<_> = text.lines().map(str::to_string).collect();
        let left_out = lines.len().saturating_sub(2 * LINES_AT_EACH_END);
        if left_out > 0 {
            lines.splice(
                LINES_AT_EACH_END..LINES_AT_EACH_END + left_out,
                [format!("... {left_out} lines left out ...")],
            );
        }
        tail.extend(lines);
    }
    tail.join("\n")
}

/// What to print when a network does not become ready: how each node (ID and state) is
/// doing, then the first and last entries of each node's log, in the order of `logs`.
pub(crate) fn failure_report(nodes: &[(&str, ProcessState)], logs: &[LogEntry]) -> String {
    // A node that fails at startup says why in its first entries.
    const FIRST: usize = 25;
    const LAST: usize = 75;

    let mut totals: HashMap<&str, usize> = HashMap::new();
    for entry in logs {
        *totals.entry(&entry.peer_id).or_default() += 1;
    }

    let mut report = String::from("--- Network connectivity check failed ---\n");
    for (id, state) in nodes {
        let total = totals.get(id).copied().unwrap_or(0);
        report.push_str(&format!("{id}: {state}, {total} log entries"));
        let left_out = total.saturating_sub(FIRST + LAST);
        if left_out > 0 {
            report.push_str(&format!(" ({left_out} left out after the first {FIRST})"));
        }
        report.push('\n');
    }

    let mut seen: HashMap<&str, usize> = HashMap::new();
    for entry in logs {
        let index = seen.entry(&entry.peer_id).or_default();
        if *index < FIRST || *index + LAST >= totals[entry.peer_id.as_str()] {
            report.push_str(&format!("{entry}\n"));
        }
        *index += 1;
    }
    report.push_str("--- End of network logs ---\n");
    report
}

impl TestNetwork {
    /// Get all log files from the network
    pub fn log_files(&self) -> Vec<(String, PathBuf)> {
        self.gateways
            .iter()
            .chain(self.peers.iter())
            .map(|p| (p.id().to_string(), p.log_path()))
            .collect()
    }

    /// Read all logs in chronological order
    ///
    /// For Docker containers, this fetches logs from the Docker API and caches them.
    /// For local processes, this reads directly from log files.
    pub fn read_logs(&self) -> Result<Vec<LogEntry>> {
        let mut entries = Vec::new();

        // Use process read_logs() to fetch from Docker API if needed
        for peer in self.gateways.iter().chain(self.peers.iter()) {
            match peer.read_logs() {
                Ok(peer_entries) => entries.extend(peer_entries.into_iter().map(|entry| {
                    // The log of a remote node is read from a directory with another name.
                    LogEntry {
                        peer_id: peer.id().to_string(),
                        ..entry
                    }
                })),
                Err(e) => {
                    tracing::warn!("Failed to read logs from {}: {}", peer.id(), e);
                    // Fallback to reading from file if process read fails
                    let log_path = peer.log_path();
                    if let Ok(file) = File::open(&log_path) {
                        let reader = BufReader::new(file);
                        for line in reader.lines().flatten() {
                            let parsed = parse_log_line(peer.id(), &line);
                            let is_new_entry = parsed.timestamp.is_some()
                                || parsed.timestamp_raw.is_some()
                                || entries.is_empty();

                            if is_new_entry {
                                entries.push(parsed);
                            } else if let Some(last) = entries.last_mut() {
                                if !parsed.message.is_empty() {
                                    if !last.message.is_empty() {
                                        last.message.push('\n');
                                    }
                                    last.message.push_str(&parsed.message);
                                }
                            }
                        }
                    }
                }
            }
        }

        // Sort by timestamp if parseable
        entries.sort_by(|a, b| match (&a.timestamp, &b.timestamp) {
            (Some(a_ts), Some(b_ts)) => a_ts.cmp(b_ts),
            (Some(_), None) => Ordering::Less,
            (None, Some(_)) => Ordering::Greater,
            _ => a.peer_id.cmp(&b.peer_id),
        });

        Ok(entries)
    }

    /// Tail logs from all peers (blocking)
    pub fn tail_logs(&self) -> Result<impl Iterator<Item = LogEntry> + '_> {
        // TODO: Implement proper log tailing with file watchers
        // For now, just read current logs
        Ok(self.read_logs()?.into_iter())
    }
}

fn parse_log_line(peer_id: &str, line: &str) -> LogEntry {
    let cleaned = strip_ansi_codes(line);
    let trimmed = cleaned.trim();

    if let Some(entry) = parse_rfc3339_style(peer_id, trimmed) {
        return entry;
    }

    if let Some(entry) = parse_bracket_style(peer_id, trimmed) {
        return entry;
    }

    LogEntry {
        peer_id: peer_id.to_string(),
        timestamp_raw: None,
        timestamp: None,
        level: None,
        message: trimmed.to_string(),
    }
}

fn parse_rfc3339_style(peer_id: &str, line: &str) -> Option<LogEntry> {
    let (ts_token, rest) = split_first_token(line)?;
    let parsed = chrono::DateTime::parse_from_rfc3339(ts_token).ok()?;
    let timestamp = parsed.with_timezone(&Utc);

    let (level_token, remainder) = split_first_token(rest).unwrap_or(("", ""));
    let level = if level_token.is_empty() {
        None
    } else {
        Some(
            level_token
                .trim_matches(|c| c == ':' || c == '-')
                .to_string(),
        )
    };

    Some(LogEntry {
        peer_id: peer_id.to_string(),
        timestamp_raw: Some(ts_token.to_string()),
        timestamp: Some(timestamp),
        level,
        message: remainder.trim().to_string(),
    })
}

fn parse_bracket_style(peer_id: &str, line: &str) -> Option<LogEntry> {
    let rest = line.strip_prefix('[')?;
    let end_idx = rest.find(']')?;
    let inside = &rest[..end_idx];

    let (ts_token, inside_rest) = split_first_token(inside)?;
    let parsed = chrono::DateTime::parse_from_rfc3339(ts_token).ok()?;
    let timestamp = parsed.with_timezone(&Utc);

    let (level_token, _) = split_first_token(inside_rest).unwrap_or(("", ""));
    let level = if level_token.is_empty() {
        None
    } else {
        Some(
            level_token
                .trim_matches(|c| c == ':' || c == '-')
                .to_string(),
        )
    };

    let remainder = rest[end_idx + 1..].trim();

    Some(LogEntry {
        peer_id: peer_id.to_string(),
        timestamp_raw: Some(ts_token.to_string()),
        timestamp: Some(timestamp),
        level,
        message: remainder.to_string(),
    })
}

fn split_first_token(input: &str) -> Option<(&str, &str)> {
    let trimmed = input.trim_start();
    if trimmed.is_empty() {
        return None;
    }

    if let Some(idx) = trimmed.find(char::is_whitespace) {
        let token = &trimmed[..idx];
        let rest = trimmed[idx..].trim_start();
        Some((token, rest))
    } else {
        Some((trimmed, ""))
    }
}

/// Read a single log file and parse its entries
pub(crate) fn read_log_file(log_path: &Path) -> Result<Vec<LogEntry>> {
    let peer_id = log_path
        .parent()
        .and_then(|p| p.file_name())
        .and_then(|n| n.to_str())
        .unwrap_or("unknown");

    let mut entries = Vec::new();

    if let Ok(file) = File::open(log_path) {
        let reader = BufReader::new(file);
        for line in reader.lines().flatten() {
            let parsed = parse_log_line(peer_id, &line);
            let is_new_entry =
                parsed.timestamp.is_some() || parsed.timestamp_raw.is_some() || entries.is_empty();

            if is_new_entry {
                entries.push(parsed);
            } else if let Some(last) = entries.last_mut() {
                if !parsed.message.is_empty() {
                    if !last.message.is_empty() {
                        last.message.push('\n');
                    }
                    last.message.push_str(&parsed.message);
                }
            }
        }
    }

    Ok(entries)
}

fn strip_ansi_codes(input: &str) -> String {
    if !input.contains('\x1b') {
        return input.to_string();
    }

    let mut output = String::with_capacity(input.len());
    let mut chars = input.chars().peekable();

    while let Some(ch) = chars.next() {
        if ch == '\x1b' {
            if matches!(chars.peek(), Some('[')) {
                chars.next(); // consume '['
                while let Some(&next) = chars.peek() {
                    // ANSI sequence ends with byte in 0x40..=0x7E
                    if ('@'..='~').contains(&next) {
                        chars.next();
                        break;
                    }
                    chars.next();
                }
            }
            continue;
        }
        output.push(ch);
    }

    output
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Entries of one node, one per second from `start` on.
    fn entries(peer_id: &str, start: u32, count: u32) -> Vec<LogEntry> {
        (start..start + count)
            .map(|i| {
                let line = format!(
                    "2027-01-01T00:{:02}:{:02}Z INFO {peer_id} entry {}",
                    i / 60,
                    i % 60,
                    i - start
                );
                parse_log_line(peer_id, &line)
            })
            .collect()
    }

    #[test]
    fn report_shows_the_whole_log_of_a_node_that_exited_early() {
        let mut logs = entries("gw0", 0, 7);
        logs.extend(entries("peer1", 7, 300));
        logs.extend(entries("peer2", 307, 100));
        let nodes = [
            ("gw0", ProcessState::Exited("exit status: 1".to_string())),
            ("peer1", ProcessState::Running),
            ("peer2", ProcessState::Running),
            ("peer3", ProcessState::Unknown("no answer".to_string())),
        ];
        let report = failure_report(&nodes, &logs);
        let lines: Vec<_> = report.lines().collect();

        assert_eq!(
            lines[1..5],
            [
                "gw0: exited (exit status: 1), 7 log entries",
                "peer1: running, 300 log entries (200 left out after the first 25)",
                "peer2: running, 100 log entries",
                "peer3: state unknown (no answer), 0 log entries",
            ]
        );
        let shown: Vec<_> = lines[5..lines.len() - 1]
            .iter()
            .map(|line| line.split_once("INFO: ").unwrap().1.to_string())
            .collect();
        let expected: Vec<_> = (0..7)
            .map(|i| format!("gw0 entry {i}"))
            .chain((0..25).chain(225..300).map(|i| format!("peer1 entry {i}")))
            .chain((0..100).map(|i| format!("peer2 entry {i}")))
            .collect();
        assert_eq!(shown, expected);
    }

    #[test]
    fn log_tail_keeps_both_ends_of_a_long_entry() {
        let mut log = entries("gw0", 0, 12);
        let backtrace: Vec<_> = (0..100).map(|i| format!("line {i}")).collect();
        log.push(parse_log_line("gw0", "thread 'main' panicked"));
        log[12].message = format!("{}\n{}", log[12].message, backtrace.join("\n"));

        let tail = log_tail(&log);
        let lines: Vec<_> = tail.lines().collect();
        assert_eq!(lines[0], "[gw0] [2027-01-01T00:00:03Z] INFO: gw0 entry 3");
        assert_eq!(lines[9], "[gw0] thread 'main' panicked");
        assert_eq!(lines[24], "... 71 lines left out ...");
        assert_eq!(lines[39], "line 99");
        assert_eq!(lines.len(), 40);
    }
}

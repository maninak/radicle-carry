//! The log and the status file the service writes and `rad carry status` reads.

use std::fs::{self, OpenOptions};
use std::io::{self, Write as _};
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Level {
    Info,
    Error,
}

/// How often the service writes the status file while nothing else happens, so its age says
/// whether the service still runs.
pub const HEARTBEAT: std::time::Duration = std::time::Duration::from_secs(60);

/// Seconds since the epoch.
pub fn now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |elapsed| elapsed.as_secs())
}

/// `secs` since the epoch as `YYYY-MM-DD HH:MM UTC`.
pub fn utc(secs: u64) -> String {
    let days = secs / 86_400;
    let rest = secs % 86_400;
    // Howard Hinnant's civil_from_days, for days since 1970-01-01
    let z = days + 719_468;
    let era = z / 146_097;
    let doe = z % 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = yoe + era * 400 + u64::from(month <= 2);
    format!(
        "{year:04}-{month:02}-{day:02} {:02}:{:02} UTC",
        rest / 3600,
        rest % 3600 / 60
    )
}

fn log_path(dir: &Path) -> PathBuf {
    dir.join("log")
}

/// Appends one line to the log and writes it to stderr, which the journal keeps.
pub fn log(dir: &Path, level: Level, message: &str) {
    let tag = match level {
        Level::Info => "info",
        Level::Error => "error",
    };
    let line = format!("{} {tag} {message}\n", utc(now()));
    eprintln!("{tag}: {message}");
    let append = || -> io::Result<()> {
        fs::create_dir_all(dir)?;
        OpenOptions::new()
            .create(true)
            .append(true)
            .open(log_path(dir))?
            .write_all(line.as_bytes())
    };
    if let Err(error) = append() {
        eprintln!("error: cannot write {}: {error}", log_path(dir).display());
    }
}

pub fn read_log(dir: &Path) -> io::Result<String> {
    match fs::read_to_string(log_path(dir)) {
        Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(String::new()),
        other => other,
    }
}

/// One carried merge as the last pass left it.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MergeStatus {
    pub rid: String,
    pub patch: String,
    pub carrier: String,
    /// The change that carries the Merge. A newer Merge of the same patch is a different merge,
    /// so a recorded error never carries over to it.
    #[serde(default)]
    pub entry: Option<String>,
    /// `waiting`, `landed`, `held` or `refused`.
    pub state: String,
    /// The line `rad carry status` prints for it.
    pub message: String,
    /// When the next try runs, in seconds since the epoch.
    #[serde(default)]
    pub next_try: Option<u64>,
    #[serde(default)]
    pub last_error: Option<String>,
}

/// A landing that went wrong, kept until a later landing in the same repo is clean.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Problem {
    pub rid: String,
    pub message: String,
}

/// What the service last saw.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Status {
    pub updated: u64,
    pub is_node_running: bool,
    #[serde(default)]
    pub problems: Vec<Problem>,
    #[serde(default)]
    pub merges: Vec<MergeStatus>,
}

impl Status {
    /// Whether the service stopped writing, three heartbeats having passed with no write.
    pub fn is_stale(&self, now: u64) -> bool {
        now.saturating_sub(self.updated) > 3 * HEARTBEAT.as_secs()
    }
}

/// `text` with every control character escaped, because a peer writes patch titles and fetch
/// errors, and a raw escape sequence in one would rewrite what the terminal shows.
pub fn printable(text: &str) -> String {
    text.chars()
        .map(|c| {
            if c.is_control() {
                c.escape_default().to_string()
            } else {
                c.to_string()
            }
        })
        .collect()
}

fn status_path(dir: &Path) -> PathBuf {
    dir.join("status.json")
}

pub fn write_status(dir: &Path, status: &Status) {
    let write = || -> io::Result<()> {
        fs::create_dir_all(dir)?;
        let staged = dir.join("status.json.staged");
        fs::write(
            &staged,
            serde_json::to_vec_pretty(status).map_err(io::Error::other)?,
        )?;
        fs::rename(staged, status_path(dir))
    };
    if let Err(error) = write() {
        eprintln!(
            "error: cannot write {}: {error}",
            status_path(dir).display()
        );
    }
}

pub fn read_status(dir: &Path) -> Option<Status> {
    let bytes = fs::read(status_path(dir)).ok()?;
    serde_json::from_slice(&bytes).ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_peer_written_title_prints_its_control_characters_escaped() {
        assert_eq!(printable("a\u{1b}[2Kb\nc é"), "a\\u{1b}[2Kb\\nc é");
    }
}

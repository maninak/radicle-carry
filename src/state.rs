//! The log and the status file the service writes and `rad carry status` reads.

use std::collections::{BTreeMap, BTreeSet};
use std::fs::{self, OpenOptions};
use std::io::{self, Write as _};
use std::path::{Path, PathBuf};
use std::sync::{Mutex, PoisonError};
use std::time::{SystemTime, UNIX_EPOCH};

use radicle::identity::RepoId;
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Level {
    Info,
    Error,
}

/// How often the service writes the status file while nothing else happens, so its age says
/// whether the service still runs.
pub const HEARTBEAT: std::time::Duration = std::time::Duration::from_secs(60);

/// Rule 7's day: a merge that needs a second node is pushed once it has waited for one this
/// long, by this node's own clock.
pub const DAY: u64 = 86_400;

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

/// Appends one line to the log and writes it to stderr, which the journal keeps. Only `run`
/// uses this, because a command a user types would print the line twice.
pub fn log(dir: &Path, level: Level, message: &str) {
    eprintln!("{}: {}", tag(level), printable(message));
    record(dir, level, message);
}

/// Says on stderr that `path` could not be written, once until a write works again, as the service
/// writes at each heartbeat and the Radicle home may be gone for long.
fn say_unwritten(path: PathBuf, written: io::Result<()>) {
    static UNWRITTEN: Mutex<BTreeSet<PathBuf>> = Mutex::new(BTreeSet::new());
    let mut unwritten = UNWRITTEN.lock().unwrap_or_else(PoisonError::into_inner);
    match written {
        Ok(()) => {
            unwritten.remove(&path);
        }
        Err(error) => {
            let line = format!("error: cannot write {}: {error}", path.display());
            if unwritten.insert(path) {
                eprintln!("{line}");
            }
        }
    }
}

/// Appends one line to the log file alone.
pub fn record(dir: &Path, level: Level, message: &str) {
    let line = format!("{}\n", log_line_at(now(), level, message));
    let append = || -> io::Result<()> {
        crate::config::make_dir(dir)?;
        OpenOptions::new()
            .create(true)
            .append(true)
            .open(log_path(dir))?
            .write_all(line.as_bytes())
    };
    say_unwritten(log_path(dir), append());
}

/// The line the log file keeps for `message` written at `secs`, without its newline.
pub fn log_line_at(secs: u64, level: Level, message: &str) -> String {
    format!("{} {} {}", utc(secs), tag(level), printable(message))
}

fn tag(level: Level) -> &'static str {
    match level {
        Level::Info => "info",
        Level::Error => "error",
    }
}

pub fn read_log(dir: &Path) -> io::Result<String> {
    match fs::read_to_string(log_path(dir)) {
        Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(String::new()),
        other => other,
    }
}

/// How `rad carry status` says one thing, kept apart from the log's plain line for it so
/// the status can set its parts out. Every part is optional.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Said {
    /// The repository's name, as its identity says.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub repo_name: Option<String>,
    /// Which change it is about, such as `R1 "Add README" from Pixel`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub subject: Option<String>,
    /// What there is to say of it, one clause with no full stop at the end.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
    /// A command that fixes it, for the user to copy.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fix: Option<String>,
    /// Whether only the user can clear it, which makes `rad carry status` exit 3.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub is_user_needed: bool,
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
    /// `waiting`, `pushed`, `up-to-date`, `refused` or `done`.
    pub state: String,
    /// The line `rad carry status` prints for it.
    pub message: String,
    /// When the next try runs, in seconds since the epoch.
    #[serde(default)]
    pub next_try: Option<u64>,
    #[serde(default)]
    pub last_error: Option<String>,
    #[serde(flatten)]
    pub said: Said,
}

/// The message of a problem that is a change the copy step kept out as it redacts or edits
/// your work its node did not make, or repeats a change of yours, or an object whose changes
/// have diverged. `status` shows it as waiting, marked `!`, not as an error. Each copy read
/// rebuilds these, so `run` drops the ones the status file kept when it starts.
pub const KEPT_OUT_CHANGE: &str = "A change kept out of your namespace";

/// The message of a problem that is a repo the copy step could not copy into, with the last
/// error. Tried again every minute, and dropped on start, as the first copy says it again.
pub const COPY_FAILED: &str = "A copy into your namespace failed";

/// The message of a problem that is a repo whose copies wait for a seed's answer. `status` shows it
/// as waiting, marked `!`. Tried again and dropped as `COPY_FAILED` is.
pub const COPY_WAITS: &str = "Not copied yet";

/// The message of a problem that is a repo where what rad carry last pushed or copied is not known
/// to be out. `status` shows it as waiting, marked `!`. `run` reads it back when it starts
/// and drops it once a seed announces that work.
pub const UNTAKEN: &str = "Not known to be on your seeds yet";

/// The message of a problem that is a change a merge push published as yours that no live node
/// of yours chose, or one it cannot tell. Nothing takes such a change back, so no later push
/// clears it: it stays, marked `✗`, until `rad carry status --clear` lists it in `cleared`.
pub const PUBLISHED: &str = "A push published a change no live node of yours chose";

/// The arguments that clear every `PUBLISHED` problem the status shows, after `rad carry`.
pub const CLEAR_ARGS: &str = "status --clear";

/// A push that went wrong, kept until a later push in the same repo is clean, or a
/// `PUBLISHED` one, kept until the user clears it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Problem {
    pub rid: String,
    pub message: String,
    #[serde(flatten)]
    pub said: Said,
}

/// What the service last saw.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Status {
    pub updated: u64,
    pub is_node_running: bool,
    #[serde(default)]
    pub problems: Vec<Problem>,
    #[serde(default)]
    pub merges: Vec<MergeStatus>,
    #[serde(flatten)]
    pub waits: Waits,
    /// The authors whose code this node pushed after rule 7 made it wait, by
    /// `<RID>/<your NID>/<author's NID>`, whose next merges rule 7 lets through. Lost with the
    /// file, and each then waits once more.
    #[serde(default)]
    pub known_authors: std::collections::BTreeSet<String>,
    /// The start sweep, which reads every report before anything is pushed.
    #[serde(default)]
    pub sweep: Sweep,
    /// Reports that named this node, which rad carry ignores.
    #[serde(default)]
    pub alarms: Vec<Alarm>,
    /// Takeover notices read.
    #[serde(default)]
    pub notices: Vec<Notice>,
    /// Why the sweep cannot read yet, while the node answers but its events cannot be followed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stalled: Option<String>,
}

/// When each merge began to wait for a second node, in seconds since the epoch by this node's
/// own clock, by `<RID>/<patch>/<revision>/<commit>/<node>`. Rule 7's day starts here.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Waits {
    #[serde(default)]
    pub waiting_since: BTreeMap<String, u64>,
    /// When each began again, while the clock reads earlier than every start it has. The
    /// earlier ones stay, and the newest the clock is past counts, as a clock that was only
    /// behind for a while would otherwise end the day early.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub waiting_again_since: BTreeMap<String, Vec<u64>>,
}

impl Waits {
    /// The newest start of the merge `key` names that the clock is past.
    fn in_force(&self, key: &str, now: u64) -> Option<u64> {
        let again = self.waiting_again_since.get(key).into_iter().flatten();
        newest_past(again.chain(self.waiting_since.get(key)), now)
    }

    /// When the merge `key` names began to wait. One with no record starts now, so a lost or
    /// unreadable status file makes a merge wait again and never lets one through. So does one
    /// with only times to come, or a clock set back could keep it waiting for years.
    pub fn began(&self, key: &str, now: u64) -> u64 {
        self.in_force(key, now).unwrap_or(now)
    }

    /// Whether the day of the merge `key` names is over. A day with no record never is, however
    /// long the try that asks has taken.
    pub fn is_over(&self, key: &str, now: u64) -> bool {
        self.in_force(key, now)
            .is_some_and(|since| now >= since.saturating_add(DAY))
    }

    pub fn has_begun(&self, key: &str) -> bool {
        self.waiting_since.contains_key(key)
    }

    /// Records that the merge `key` names waits at `now`.
    pub fn keep(&mut self, key: &str, now: u64) {
        if !self.has_begun(key) {
            self.waiting_since.insert(key.to_owned(), now);
        } else if self.in_force(key, now).is_none() {
            let again = self.waiting_again_since.entry(key.to_owned());
            again.or_default().push(now);
        }
    }

    pub fn end(&mut self, key: &str) {
        self.waiting_since.remove(key);
        self.waiting_again_since.remove(key);
    }

    /// Drops every merge `is_kept` says no to, and every start older than the one in force, so
    /// the next time the clock is behind the day begins again.
    pub fn retain(&mut self, now: u64, is_kept: impl Fn(&str) -> bool) {
        self.waiting_since.retain(|key, _| is_kept(key));
        self.waiting_again_since.retain(|key, starts| {
            let Some(first) = self.waiting_since.get(key) else {
                return false;
            };
            let in_force = newest_past(starts.iter().chain([first]), now);
            starts.retain(|since| Some(*since) >= in_force);
            !starts.is_empty()
        });
    }
}

fn newest_past<'a>(starts: impl Iterator<Item = &'a u64>, now: u64) -> Option<u64> {
    starts.copied().filter(|since| *since <= now).max()
}

/// Where the start sweep stands.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", tag = "state")]
pub enum Sweep {
    /// It has not finished, so nothing is pushed.
    #[default]
    Reading,
    /// These repos could not be fetched, so nothing is pushed in any repo. `seeds` names, by
    /// repo, your preferred seeds that were not read, and is left out when there are none, so a
    /// reader that predates it reads the rest. `unpublished` has the ones no other node is
    /// known to have, left out the same way.
    Unread {
        rids: Vec<String>,
        #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
        seeds: BTreeMap<String, Vec<String>>,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        unpublished: Vec<String>,
    },
    /// Every watched repo was fetched and read.
    Done,
}

impl Sweep {
    /// Counts `rid` as unread, whatever the sweep found, because storage could not read it.
    pub fn mark_unread(&mut self, rid: RepoId) {
        if !matches!(self, Sweep::Unread { .. }) {
            *self = Sweep::Unread {
                rids: Vec::new(),
                seeds: BTreeMap::new(),
                unpublished: Vec::new(),
            };
        }
        let rid = rid.to_string();
        if let Sweep::Unread { rids, .. } = self
            && !rids.contains(&rid)
        {
            rids.push(rid);
        }
    }
}

/// A report in the namespace of `by` that named this node.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Alarm {
    pub rid: String,
    pub by: String,
}

/// A takeover notice from the node `by`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Notice {
    pub rid: String,
    pub by: String,
    /// `writer`, `new-key`, or `None` for a body this build cannot read.
    #[serde(default)]
    pub act: Option<String>,
}

impl Status {
    /// Whether the service stopped writing, three heartbeats having passed with no write.
    pub fn is_stale(&self, now: u64) -> bool {
        now.saturating_sub(self.updated) > 3 * HEARTBEAT.as_secs()
    }
}

/// The marks that reorder the text around them, such as a right-to-left override.
fn is_bidi_format(c: char) -> bool {
    matches!(c, '\u{061c}' | '\u{200e}' | '\u{200f}' | '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}')
}

/// `text` with every control character escaped, because a peer writes patch titles and fetch
/// errors, and a raw escape sequence in one would rewrite what the terminal shows.
pub fn printable(text: &str) -> String {
    text.chars()
        .map(|c| {
            if c.is_control() || is_bidi_format(c) {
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
        crate::config::make_dir(dir)?;
        let staged = dir.join("status.json.staged");
        fs::write(
            &staged,
            serde_json::to_vec_pretty(status).map_err(io::Error::other)?,
        )?;
        fs::rename(staged, status_path(dir))?;
        crate::config::sync_dir(dir)
    };
    say_unwritten(status_path(dir), write());
}

pub fn read_status(dir: &Path) -> Option<Status> {
    let bytes = fs::read(status_path(dir)).ok()?;
    serde_json::from_slice(&bytes).ok()
}

/// Says the service still runs, where a pass over the repos outlasts a heartbeat. It repeats what
/// was last written, as the first pass since the start has not judged every merge yet.
pub fn renew_status(dir: &Path) {
    if let Some(mut status) = read_status(dir)
        && now().saturating_sub(status.updated) >= HEARTBEAT.as_secs()
    {
        status.updated = now();
        write_status(dir, &status);
    }
}

fn cleared_path(dir: &Path) -> PathBuf {
    dir.join("cleared")
}

/// The `PUBLISHED` problems the user cleared. `rad carry status --clear` writes the list and
/// the service only reads it, dropping each from its problems, so the file has one writer. An
/// absent or unreadable file clears nothing.
pub fn read_cleared(dir: &Path) -> Vec<Problem> {
    fs::read(cleared_path(dir))
        .ok()
        .and_then(|bytes| serde_json::from_slice(&bytes).ok())
        .unwrap_or_default()
}

/// Whether the user cleared `problem`. Only the whole problem matches, so a later alarm that
/// differs from a cleared one in any word still shows.
pub fn is_cleared(problem: &Problem, cleared: &[Problem]) -> bool {
    cleared.contains(problem)
}

/// Writes the cleared list through a temporary file and a rename, so a reader never sees half.
pub fn write_cleared(dir: &Path, cleared: &[Problem]) -> io::Result<()> {
    crate::config::make_dir(dir)?;
    let staged = dir.join("cleared.staged");
    fs::write(
        &staged,
        serde_json::to_vec_pretty(cleared).map_err(io::Error::other)?,
    )?;
    fs::rename(staged, cleared_path(dir))?;
    crate::config::sync_dir(dir)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A clock that is only behind for a while must not end a day early, nor make it start over.
    #[test]
    fn a_wait_counts_from_its_first_start_again_once_the_clock_is_past_it() {
        let first = 100 * DAY;
        let dir = tempfile::tempdir().expect("a temp dir");
        let mut kept = Waits::default();
        // Written and read each time, as a restart may come between any two
        let mut judged = |now: u64| {
            kept.retain(now, |_| true);
            kept.keep("merge", now);
            let status = Status {
                waits: kept.clone(),
                ..Status::default()
            };
            write_status(dir.path(), &status);
            kept = read_status(dir.path()).expect("read").waits;
            kept.began("merge", now)
        };
        assert_eq!(judged(first), first);
        assert_eq!(judged(DAY), DAY);
        assert_eq!(judged(DAY + 60), DAY);
        assert_eq!(judged(DAY - 60), DAY - 60, "set back once more");
        assert_eq!(judged(first + 60), first);
        assert_eq!(judged(5 * DAY), 5 * DAY, "behind for the second time");
        assert_eq!(judged(first + 120), first);
    }

    /// A clock that was years ahead leaves a start years ahead, and the day then runs from when
    /// the clock was set right.
    #[test]
    fn a_first_start_far_ahead_delays_a_merge_for_a_day_and_no_longer() {
        let mut waits = Waits::default();
        waits.keep("merge", 9_000);
        waits.keep("merge", 100);
        assert_eq!(waits.began("merge", 500), 100);
        waits.keep("merge", 10);
        waits.retain(500, |_| true);
        assert_eq!(waits.began("merge", 500), 100, "behind for a while");
        waits.end("merge");
        assert_eq!(waits, Waits::default());
    }

    /// A looser match would hide a later alarm, the only notice of what a push published.
    #[test]
    fn a_cleared_alarm_is_dropped_and_one_that_differs_only_in_detail_stays() {
        let dir = tempfile::tempdir().expect("a temp dir");
        let alarm = |detail: &str| Problem {
            rid: "rad:z2vj8AW1HqtMjqPBxTT85NJHKys1P".to_owned(),
            message: PUBLISHED.to_owned(),
            said: Said {
                repo_name: Some("carry".to_owned()),
                subject: Some("R1 \"Fix\" from phone".to_owned()),
                detail: Some(detail.to_owned()),
                fix: Some(CLEAR_ARGS.to_owned()),
                is_user_needed: true,
            },
        };
        let (cleared, later) = (alarm("on patch aaaaaaa"), alarm("on patch bbbbbbb"));
        write_cleared(dir.path(), std::slice::from_ref(&cleared)).expect("written");
        let read = read_cleared(dir.path());
        assert!(is_cleared(&cleared, &read));
        assert!(!is_cleared(&later, &read));
    }

    #[test]
    fn a_status_older_than_a_heartbeat_is_renewed_with_what_it_said() {
        let dir = tempfile::tempdir().expect("a temp dir");
        let written = Status {
            updated: now() - 2 * HEARTBEAT.as_secs(),
            is_node_running: true,
            ..Status::default()
        };
        write_status(dir.path(), &written);
        renew_status(dir.path());
        let read = read_status(dir.path()).expect("a status");
        assert!(read.updated >= written.updated + HEARTBEAT.as_secs());
        assert!(read.is_node_running);
    }

    #[test]
    fn a_peer_written_title_prints_its_control_characters_escaped() {
        assert_eq!(printable("a\u{1b}[2Kb\nc é"), "a\\u{1b}[2Kb\\nc é");
        assert_eq!(printable("a\u{202e}b\u{2066}"), "a\\u{202e}b\\u{2066}");
    }
}

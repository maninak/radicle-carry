use std::collections::BTreeMap;
use std::fs;
use std::io::{self, Read as _, Seek as _, Write as _};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use radicle::node::NodeId;
use serde::{Deserialize, Serialize};

use crate::rule::Standing;

/// The config format this build writes. It reads every version up to this one, a version 1
/// config reading as version 2 with no pause, report or queued act, and a write saves it as 2.
pub const VERSION: u32 = 2;

#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error("{path} was written by a newer rad carry, so update rad carry")]
    Newer { path: PathBuf },
    #[error("cannot read {path}: {source}")]
    Read { path: PathBuf, source: io::Error },
    #[error("cannot parse {path}: {source}")]
    Parse {
        path: PathBuf,
        source: serde_json::Error,
    },
    #[error("cannot write {path}: {source}")]
    Write { path: PathBuf, source: io::Error },
}

/// A carrier the user added with `rad carry add`, whose carried merges may be pushed.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Carrier {
    pub nid: NodeId,
    pub name: String,
    /// When `add` ran, in seconds since the epoch.
    pub added: u64,
    /// Whether the node already followed the NID when `add` ran, so `rm` leaves that
    /// follow in place.
    #[serde(rename = "followedBefore")]
    pub was_followed_before: bool,
    /// Fields a later rad carry wrote, kept on a rewrite.
    #[serde(flatten)]
    pub other: BTreeMap<String, serde_json::Value>,
}

/// A node a stop request paused: nothing it stamped is pushed until `add` lifts the pause or
/// `report` makes it final.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct Held {
    pub nid: NodeId,
    /// Its `add` name, when it was added.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    /// The node whose namespace holds the request.
    pub by: NodeId,
    /// The request's id, or its tree when its body carries no id this build reads, which `add`
    /// answers.
    pub id: String,
    /// When this node read the request, in seconds since the epoch.
    pub seen: u64,
    /// Set when the request's body is of a version this build cannot read in full. It pauses
    /// all the same.
    #[serde(default, rename = "unread", skip_serializing_if = "std::ops::Not::not")]
    pub is_unread: bool,
}

/// A stop request `add` answered: the node it paused and its id, or its tree when its body
/// carries no id this build reads. Keyed by the request's id and not its tree, because a node of
/// the user's that changes its key writes the same request again in its new namespace, which
/// is a new tree.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct Answered {
    pub nid: NodeId,
    pub id: String,
}

/// A node reported stolen, which is final.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct Reported {
    pub nid: NodeId,
    /// Its `add` name, or its Node ID when it had none.
    pub name: String,
    /// When `report` ran, in seconds since the epoch, which is the report commit's time.
    pub at: u64,
    /// The report's id, 16 random bytes as hex, the same in every repo.
    pub id: String,
    /// The repos the final report is written in here. A seed may not have it from there yet.
    #[serde(default)]
    pub published: Vec<String>,
}

/// What a queued act does.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq, PartialOrd, Ord)]
#[serde(rename_all = "kebab-case")]
pub enum Act {
    /// Block the node at this node, so it fetches nothing more from it.
    Block,
    /// Stop following the node.
    Unfollow,
    /// Publish the final report in `rid`.
    Publish,
}

/// An act `rm` or `report` could not run, because the node was down. `run` runs it before it
/// pushes anything.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, PartialOrd, Ord)]
pub struct Pending {
    pub act: Act,
    pub nid: NodeId,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rid: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Config {
    pub version: u32,
    #[serde(default)]
    pub carriers: Vec<Carrier>,
    /// Carriers `rm` removed. Rule 1 refuses a Merge their stamp names and rule 3 stops
    /// counting a revision it names, wherever the change is found.
    // `forgotten` is the key an older config wrote, and without the alias its removed carriers
    // would load as none and could push again. Revisit when 0.1.0 has shipped with `removed`
    // for a release cycle.
    #[serde(default, alias = "forgotten")]
    pub removed: Vec<NodeId>,
    /// Nodes a stop request paused.
    #[serde(default)]
    pub held: Vec<Held>,
    /// Nodes reported stolen.
    #[serde(default)]
    pub reported: Vec<Reported>,
    /// The stop requests `add` answered, which pause nothing again.
    #[serde(default)]
    pub answered: Vec<Answered>,
    /// Acts queued while the node was down.
    #[serde(default)]
    pub pending: Vec<Pending>,
    /// Every Merge a node had stamped on an open patch when `add` took it back from a pause or a
    /// removal, set aside so they are never pushed, each as
    /// `<RID>/<patch>/<revision>/<commit>/<node>`. Keyed by
    /// what the Merge asks, not its change, because a re-commit of the same Merge carries the
    /// same stamp under a new change id. An entry of any other shape fails the read, because
    /// one that matches nothing would let the Merge it meant be pushed.
    #[serde(default, deserialize_with = "intent_keys")]
    pub refused: Vec<String>,
    /// Fields a later rad carry wrote, kept on a rewrite.
    #[serde(flatten)]
    pub other: BTreeMap<String, serde_json::Value>,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            version: VERSION,
            carriers: Vec::new(),
            removed: Vec::new(),
            held: Vec::new(),
            reported: Vec::new(),
            answered: Vec::new(),
            pending: Vec::new(),
            refused: Vec::new(),
            other: BTreeMap::new(),
        }
    }
}

impl Config {
    pub fn carrier(&self, nid: &NodeId) -> Option<&Carrier> {
        self.carriers.iter().find(|carrier| carrier.nid == *nid)
    }

    pub fn reported(&self, nid: &NodeId) -> Option<&Reported> {
        self.reported.iter().find(|reported| reported.nid == *nid)
    }

    pub fn held(&self, nid: &NodeId) -> Option<&Held> {
        self.held.iter().find(|held| held.nid == *nid)
    }

    /// Where `nid` stands. The strictest list it is on decides, so a node on two lists never
    /// reads looser than either says.
    pub fn standing(&self, nid: &NodeId) -> Standing {
        if self.reported(nid).is_some() {
            Standing::Reported
        } else if self.removed.contains(nid) {
            Standing::Forgotten
        } else if self.held(nid).is_some() {
            Standing::Held
        } else if self.carrier(nid).is_some() {
            Standing::Live
        } else {
            Standing::NotAdded
        }
    }

    /// Every node the config names, with where it stands. A node it leaves out is not added.
    pub fn standings(&self) -> BTreeMap<NodeId, Standing> {
        let nids = self
            .carriers
            .iter()
            .map(|carrier| carrier.nid)
            .chain(self.removed.iter().copied())
            .chain(self.held.iter().map(|held| held.nid))
            .chain(self.reported.iter().map(|reported| reported.nid));
        nids.map(|nid| (nid, self.standing(&nid))).collect()
    }

    /// How status names `nid`: its `add` or report name, else `None`.
    pub fn name_of(&self, nid: &NodeId) -> Option<&str> {
        self.carrier(nid)
            .map(|carrier| carrier.name.as_str())
            .or_else(|| self.reported(nid).map(|reported| reported.name.as_str()))
            .or_else(|| self.held(nid).and_then(|held| held.name.as_deref()))
    }
}

/// How far back a lock note's mtime may sit before the wait began and still be the holder's.
const MTIME_SLACK: std::time::Duration = std::time::Duration::from_secs(2);

/// Where rad carry keeps its state: `$RAD_HOME/carry`.
pub fn dir(rad_home: &Path) -> PathBuf {
    rad_home.join("carry")
}

/// The config's bytes as they are now, `None` when it is absent or cannot be read, so a
/// change shows even for a write made in the same mtime tick as the last look.
pub fn bytes(dir: &Path) -> Option<Vec<u8>> {
    fs::read(path(dir)).ok()
}

fn path(dir: &Path) -> PathBuf {
    dir.join("config.json")
}

/// Reads the config, an absent file reading as no carriers.
pub fn load(dir: &Path) -> Result<Config, Error> {
    let path = path(dir);
    let bytes = match fs::read(&path) {
        Ok(bytes) => bytes,
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(Config::default()),
        Err(source) => return Err(Error::Read { path, source }),
    };
    parse(&bytes).map_err(|err| match err {
        ParseError::Newer => Error::Newer { path: path.clone() },
        ParseError::Json(source) => Error::Parse { path, source },
    })
}

enum ParseError {
    Newer,
    Json(serde_json::Error),
}

/// Parses a config, refusing one a newer rad carry wrote before reading anything else of it.
fn parse(bytes: &[u8]) -> Result<Config, ParseError> {
    #[derive(Deserialize)]
    struct Versioned {
        version: u32,
    }
    let versioned: Versioned = serde_json::from_slice(bytes).map_err(ParseError::Json)?;
    if versioned.version > VERSION {
        return Err(ParseError::Newer);
    }
    let mut config: Config = serde_json::from_slice(bytes).map_err(ParseError::Json)?;
    // A version 1 config has none of version 2's lists, so it reads as version 2 as it is
    config.version = VERSION;
    Ok(config)
}

/// Reads `refused`, refusing any entry that is not `<RID>/<patch>/<revision>/<commit>/<node>`,
/// the node being a NID, `none` or `newer` as a Merge's key spells it.
fn intent_keys<'de, D: serde::Deserializer<'de>>(deserializer: D) -> Result<Vec<String>, D::Error> {
    let keys = Vec::<String>::deserialize(deserializer)?;
    for key in &keys {
        if !is_intent_key(key) {
            return Err(serde::de::Error::custom(format!(
                "refused entry {key:?} is not <RID>/<patch>/<revision>/<commit>/<node>"
            )));
        }
    }
    Ok(keys)
}

fn is_intent_key(key: &str) -> bool {
    let parts: Vec<&str> = key.split('/').collect();
    let [rid, patch, revision, commit, node] = parts.as_slice() else {
        return false;
    };
    rid.parse::<radicle::identity::RepoId>().is_ok()
        && [patch, revision, commit]
            .iter()
            .all(|oid| oid.len() == 40 && oid.parse::<radicle::git::Oid>().is_ok())
        && (matches!(*node, "none" | "newer") || node.parse::<NodeId>().is_ok())
}

/// Writes the config through a temporary file and a rename, so a crash leaves the old one.
pub fn save(dir: &Path, config: &Config) -> Result<(), Error> {
    let path = path(dir);
    let write = || -> io::Result<()> {
        make_dir(dir)?;
        let staged = dir.join("config.json.staged");
        let mut file = fs::File::create(&staged)?;
        let json = serde_json::to_vec_pretty(config).map_err(io::Error::other)?;
        file.write_all(&json)?;
        file.write_all(b"\n")?;
        file.sync_all()?;
        fs::rename(&staged, &path)?;
        sync_dir(dir)
    };
    write().map_err(|source| Error::Write { path, source })
}

/// Makes `dir`, rad carry's folder in the Radicle home. A home that was moved away is not made
/// again, as an empty one would stand in the way of the one put back.
pub fn make_dir(dir: &Path) -> io::Result<()> {
    match fs::create_dir(dir) {
        Err(err) if err.kind() == io::ErrorKind::AlreadyExists => Ok(()),
        made => made,
    }
}

/// Flushes `dir`'s entries, so a rename into it outlives a crash.
pub fn sync_dir(dir: &Path) -> io::Result<()> {
    // Windows opens no folder as a file, and NTFS keeps its own journal of renames
    if cfg!(windows) {
        return Ok(());
    }
    fs::File::open(dir)?.sync_all()
}

/// How long a command waits for the lock before it says why it waits.
const LOCK_PATIENCE: Duration = Duration::from_secs(10);

/// `carry/lock`, held by `run` from the re-read of standing before a push until the push is
/// done, and by every command that changes standing. While `run` holds it the file names the
/// push under way, so a command that waited can say what finished first.
pub struct Lock {
    file: fs::File,
}

/// What a command found when it took the lock.
pub enum Took {
    /// Nothing held it.
    Free(Lock),
    /// A push held it. The line names the push and how it ended.
    AfterPush(Lock, String),
}

fn lock_path(dir: &Path) -> PathBuf {
    dir.join("lock")
}

fn open_lock(dir: &Path) -> Result<fs::File, Error> {
    let path = lock_path(dir);
    let open = || -> io::Result<fs::File> {
        make_dir(dir)?;
        fs::OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(&path)
    };
    open().map_err(|source| Error::Write { path, source })
}

/// Takes the lock, or gives `None` at once where something holds it.
pub fn try_lock(dir: &Path) -> Result<Option<Lock>, Error> {
    let file = open_lock(dir)?;
    match file.try_lock() {
        Ok(()) => Ok(Some(Lock { file })),
        Err(fs::TryLockError::WouldBlock) => Ok(None),
        Err(fs::TryLockError::Error(source)) => Err(Error::Write {
            path: lock_path(dir),
            source,
        }),
    }
}

/// Takes the lock, calling `on_wait` once when it is still held after ten seconds, then waiting
/// on, because a stop that skipped the lock could miss the push it should stop.
pub fn lock(dir: &Path, on_wait: impl FnOnce()) -> Result<Took, Error> {
    let path = lock_path(dir);
    let mut file = open_lock(dir)?;
    let started = Instant::now();
    // Filesystems round mtimes down to their clock tick, so a note written in the tick the
    // wait began would read as older than the wait without this slack
    let now = std::time::SystemTime::now();
    let waited_since = now.checked_sub(MTIME_SLACK).unwrap_or(now);
    let mut on_wait = Some(on_wait);
    let mut waited = false;
    loop {
        match file.try_lock() {
            Ok(()) => break,
            Err(fs::TryLockError::WouldBlock) => {
                waited = true;
                if started.elapsed() >= LOCK_PATIENCE
                    && let Some(on_wait) = on_wait.take()
                {
                    on_wait();
                }
                std::thread::sleep(Duration::from_millis(100));
            }
            Err(fs::TryLockError::Error(source)) => return Err(Error::Write { path, source }),
        }
    }
    // The note is left in place, so a lock the service takes for something else never erases
    // it before the command that waited reads it. A note older than the wait is another push's.
    let mut line = String::new();
    let is_fresh = file
        .metadata()
        .and_then(|metadata| metadata.modified())
        .is_ok_and(|modified| modified >= waited_since);
    let read = file.read_to_string(&mut line).and_then(|_| file.rewind());
    read.map_err(|source| Error::Write { path, source })?;
    let line = line.trim().to_owned();
    if waited && is_fresh && !line.is_empty() {
        Ok(Took::AfterPush(Lock { file }, line))
    } else {
        Ok(Took::Free(Lock { file }))
    }
}

impl Took {
    pub fn into_lock(self) -> Lock {
        match self {
            Took::Free(lock) | Took::AfterPush(lock, _) => lock,
        }
    }
}

impl Lock {
    /// Names the push under way, or how it ended, for a command that waits on the lock.
    pub fn note(&mut self, line: &str) {
        // A note that fails to write only loses the waiting command's line, never the lock
        let _ = self
            .file
            .set_len(0)
            .and_then(|()| self.file.rewind())
            .and_then(|()| self.file.write_all(line.as_bytes()));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_set_aside_entry_of_another_shape_fails_the_read_so_its_merge_is_not_pushed() {
        let dir = tempfile::tempdir().expect("a temp dir");
        let oid = "a".repeat(40);
        let key = format!(
            "rad:z2vj8AW1HqtMjqPBxTT85NJHKys1P/{oid}/{oid}/{oid}/z6MkiTBz1ymuepAQ4HEHYSF1H8quG5GLVVQR3djdX3mDooWp"
        );
        let config = |entry: &str| format!(r#"{{"version":2,"refused":[{entry:?}]}}"#);
        fs::write(path(dir.path()), config(&key)).expect("the config is written");
        assert_eq!(
            load(dir.path()).expect("a whole key reads").refused,
            std::slice::from_ref(&key)
        );
        let cut = key.rsplit_once('/').expect("a key has slashes").0;
        fs::write(path(dir.path()), config(cut)).expect("the config is written");
        assert!(matches!(load(dir.path()), Err(Error::Parse { .. })));
    }

    #[test]
    fn a_config_from_a_newer_rad_carry_is_refused_not_rewritten() {
        let dir = tempfile::tempdir().expect("a temp dir");
        let newer = br#"{"version":3,"carriers":[{"shape":"unknown to this build"}]}"#;
        fs::write(path(dir.path()), newer).expect("the config is written");
        assert!(matches!(load(dir.path()), Err(Error::Newer { .. })));
        assert_eq!(
            fs::read(path(dir.path())).expect("the config is still there"),
            newer
        );
    }

    #[test]
    fn a_version_1_config_reads_with_its_removed_nodes_and_keeps_unknown_fields_on_save() {
        let dir = tempfile::tempdir().expect("a temp dir");
        let phone = "z6MkwVDfCg9LbbY6xjH3EZk8YSFQZujV5Y4y1ZWeER9tDiN3";
        let old = "z6MkmNL6xksdEJENGk9Z1qqGsY5njKQdjU1UhnUEUvWyQUVX";
        let v1 = format!(
            r#"{{"version":1,"carriers":[{{"nid":"{phone}","name":"phone","added":1,"followedBefore":false}}],"forgotten":["{old}"],"later":{{"kept":true}}}}"#
        );
        fs::write(path(dir.path()), &v1).expect("the config is written");
        let config = load(dir.path()).expect("a version 1 config reads");
        let (phone, old): (NodeId, NodeId) =
            (phone.parse().expect("nid"), old.parse().expect("nid"));
        assert_eq!(config.standing(&phone), Standing::Live);
        assert_eq!(config.standing(&old), Standing::Forgotten);
        assert_eq!(
            fs::read_to_string(path(dir.path())).expect("read"),
            v1,
            "reading never writes"
        );
        save(dir.path(), &config).expect("saved");
        let saved: serde_json::Value =
            serde_json::from_slice(&fs::read(path(dir.path())).expect("read")).expect("json");
        assert_eq!(saved["version"], 2);
        assert_eq!(saved["removed"][0], old.to_string());
        assert_eq!(saved["later"], serde_json::json!({ "kept": true }));
    }
}

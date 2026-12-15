use std::fs;
use std::io::{self, Write as _};
use std::path::{Path, PathBuf};

use radicle::node::NodeId;
use serde::{Deserialize, Serialize};

/// The config format this build writes and reads.
pub const VERSION: u32 = 1;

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
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Config {
    pub version: u32,
    #[serde(default)]
    pub carriers: Vec<Carrier>,
    /// carriers `rm` removed. A Merge their patch history holds is not pushed through a
    /// added carrier whose later change took it as a parent, as every COB change takes the tips
    /// it saw. This reads the removed carrier's refs as they are now, so a holder of its
    /// unlock who rewinds them, or copies the Merge into another namespace first, gets past
    /// it. The unlock is the barrier, as the spec's CM-12 says.
    // `forgotten` is the key an older config wrote, and without the alias its removed carriers
    // would load as none and could push again. Revisit when 0.1.0 has shipped with `removed`
    // for a release cycle.
    #[serde(default, alias = "forgotten")]
    pub removed: Vec<NodeId>,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            version: VERSION,
            carriers: Vec::new(),
            removed: Vec::new(),
        }
    }
}

impl Config {
    pub fn carrier(&self, nid: &NodeId) -> Option<&Carrier> {
        self.carriers.iter().find(|carrier| carrier.nid == *nid)
    }
}

/// Where rad carry keeps its state: `$RAD_HOME/carry`.
pub fn dir(rad_home: &Path) -> PathBuf {
    rad_home.join("carry")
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
    serde_json::from_slice(bytes).map_err(ParseError::Json)
}

/// Writes the config through a temporary file and a rename, so a crash leaves the old one.
pub fn save(dir: &Path, config: &Config) -> Result<(), Error> {
    let path = path(dir);
    let write = || -> io::Result<()> {
        fs::create_dir_all(dir)?;
        let staged = dir.join("config.json.staged");
        let mut file = fs::File::create(&staged)?;
        let json = serde_json::to_vec_pretty(config).map_err(io::Error::other)?;
        file.write_all(&json)?;
        file.write_all(b"\n")?;
        file.sync_all()?;
        fs::rename(&staged, &path)
    };
    write().map_err(|source| Error::Write { path, source })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_config_from_a_newer_rad_carry_is_refused_not_rewritten() {
        let dir = tempfile::tempdir().expect("a temp dir");
        let newer = br#"{"version":2,"carriers":[{"shape":"unknown to this build"}]}"#;
        fs::write(path(dir.path()), newer).expect("the config is written");
        assert!(matches!(load(dir.path()), Err(Error::Newer { .. })));
        assert_eq!(
            fs::read(path(dir.path())).expect("the config is still there"),
            newer
        );
    }
}

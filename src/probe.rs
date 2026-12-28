//! A short-lived node with a throwaway key that asks a seed for the user's newest signed refs in
//! a public repo. The user's own node cannot, as heartwood never fetches a node's own refs into a
//! repo it has.

use std::fmt::Write as _;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

use radicle::Profile;
use radicle::crypto::Seed;
use radicle::crypto::ssh::Keystore;
use radicle::git::{Oid, raw};
use radicle::node::db::config::Config;
use radicle::node::policy::Scope;
use radicle::node::{
    Address, ConnectOptions, ConnectResult, FetchResult, Handle as _, Node, NodeId,
};
use radicle::profile::Home;
use radicle::storage::git::Repository;
use radicle::storage::refs::FeatureLevel;

use crate::config;
use crate::error::{Context as _, Error};
use crate::node::{FETCH_TIMEOUT, REFUSED};
use crate::report;
use crate::service::{self, Unit};

const START_TIMEOUT: Duration = Duration::from_secs(20);
const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
/// How long a node that was told to stop may keep its files open.
const STOP_TIMEOUT: Duration = Duration::from_secs(5);
/// How long a node that a killed process had just started may take to open its control socket.
const SOCKET_TIMEOUT: Duration = Duration::from_secs(5);

/// What one seed showed of the user's signed refs.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Reply {
    /// The head it has, which heartwood checked the signature of. `None` when it has none, or one
    /// heartwood does not accept.
    Head(Option<Oid>),
    /// It closed the fetch before sending anything, as a seed without the repo does.
    TurnedAway,
    /// It could not be connected to, with why.
    Unreached(String),
    Failed(String),
}

/// The running node, in `carry/ask`, which is stopped and deleted when this is dropped. It serves one
/// ask, as heartwood fetches by itself what a connected seed announces, so its repo must not change
/// once it is connected.
pub struct Probe {
    node: Node,
    child: Child,
    home: PathBuf,
    /// Held until the home is gone, so whoever takes it next knows that what is there was left
    /// by a process that was killed.
    _lock: fs::File,
    storage: PathBuf,
    user: NodeId,
}

/// What to do where `radicle-node` cannot be started. `rad carry service install` keeps the `PATH`
/// it ran with, and refuses under the NixOS module.
fn missing_node(unit: Unit) -> String {
    let step = match unit {
        Unit::TiedToNode | Unit::AtLogin => {
            "Put it on your PATH and run `rad carry service install` again"
        }
        Unit::Missing | Unit::System | Unit::Manual => "Put it there and run rad carry again",
    };
    format!(
        "radicle-node is missing from the PATH rad carry runs with, and rad carry needs it to ask your seeds for newer work of yours. {step}"
    )
}

/// What the node keeps of the environment. Windows opens no network socket without
/// `SystemRoot`.
const KEPT_VARIABLES: &[&str] = if cfg!(windows) {
    &["PATH", "SystemRoot", "TEMP", "TMP"]
} else {
    &["PATH"]
};

/// Creates a folder only the user can open, as that node's throwaway key is in it.
#[cfg(unix)]
fn make_private_dir_from_env(path: &Path) -> std::io::Result<()> {
    use std::os::unix::fs::DirBuilderExt as _;
    fs::DirBuilder::new().mode(0o700).create(path)
}

/// How `icacls` shows each account that has rights, whatever the language.
#[cfg(windows)]
const ENTRY: &str = ":(";

#[cfg(windows)]
fn not_private(shown: &str) -> std::io::Error {
    std::io::Error::other(format!(
        "icacls could not make the folder private: {}",
        shown.trim()
    ))
}

/// Creates a folder only the user can open, as that node's throwaway key is in it. A new one
/// takes the rights of the folder it is in, which others can read where the Radicle home is
/// not under the user's own.
#[cfg(windows)]
fn make_private_dir_from_env(path: &Path) -> std::io::Result<()> {
    // Windows' own name for whoever owns the folder, the same in every language
    const OWNER_ONLY: &str = "*S-1-3-4:(OI)(CI)F";
    fs::create_dir(path)?;
    // By its full path, so no `icacls` earlier on PATH runs
    let root = std::env::var_os("SystemRoot")
        .ok_or_else(|| std::io::Error::other("SystemRoot is not set"))?;
    let program = Path::new(&root).join("System32").join("icacls.exe");
    let run = |args: &[&str]| {
        let output = Command::new(&program).arg(path).args(args).output()?;
        let shown = String::from_utf8_lossy(&output.stdout).into_owned();
        if output.status.success() {
            return Ok(shown);
        }
        Err(not_private(&format!(
            "{shown}{}",
            String::from_utf8_lossy(&output.stderr)
        )))
    };
    // `/inheritance:r` removes only the entries marked as inherited, so `/reset` first drops
    // any that Windows gave the folder itself
    run(&["/reset"])?;
    run(&["/grant:r", OWNER_ONLY])?;
    run(&["/inheritance:r"])?;
    let shown = run(&[])?;
    let entries: Vec<&str> = shown.lines().filter(|line| line.contains(ENTRY)).collect();
    if entries.len() == 1 {
        Ok(())
    } else {
        Err(not_private(&entries.join(", ")))
    }
}

fn home_in(carry_dir: &Path) -> PathBuf {
    carry_dir.join("ask")
}

fn lock_file(carry_dir: &Path) -> Result<fs::File, Error> {
    config::make_dir(carry_dir).context("creating rad carry's folder")?;
    fs::OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(false)
        .open(carry_dir.join("ask.lock"))
        .context("opening carry/ask.lock")
}

/// Stops and deletes a probe that a killed process left. Hold the lock.
fn clear(home: &Path) -> Result<(), Error> {
    // A run as administrator that was killed leaves one that only an administrator can delete
    const CLEARING: &str = if cfg!(windows) {
        "deleting carry/ask (if access is denied, delete it from a terminal run as administrator)"
    } else {
        "deleting carry/ask"
    };
    match fs::symlink_metadata(home) {
        Ok(found) if found.is_dir() => {}
        // A link leads to a home that is not the probe's
        Ok(_) => return fs::remove_file(home).context(CLEARING),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(err) => return Err(err).context(CLEARING),
    }
    let socket = home.join("node").join("control.sock");
    // A node that was just started has no socket to stop it through yet, and would open one in the
    // next probe's home once this one is deleted
    let deadline = Instant::now() + SOCKET_TIMEOUT;
    while home.join("config.json").exists() && !socket.exists() && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(50));
    }
    let node = Node::new(socket);
    if node.is_running() {
        node.shutdown()
            .context("stopping the node a killed rad carry left")?;
    }
    delete_home(home).context(CLEARING)
}

/// Deletes the home of a node that was told to stop. Windows deletes no file the node still
/// has open, so there this waits for the node to be gone.
fn delete_home(home: &Path) -> std::io::Result<()> {
    let deadline = Instant::now() + STOP_TIMEOUT;
    loop {
        match fs::remove_dir_all(home) {
            Err(_) if cfg!(windows) && Instant::now() < deadline => {
                std::thread::sleep(Duration::from_millis(50));
            }
            deleted => return deleted,
        }
    }
}

/// Clears what a killed process left, unless a probe runs now.
pub fn clear_leftover(carry_dir: &Path) -> Result<(), Error> {
    let lock = lock_file(carry_dir)?;
    match lock.try_lock() {
        Ok(()) => clear(&home_in(carry_dir)),
        Err(fs::TryLockError::WouldBlock) => Ok(()),
        Err(fs::TryLockError::Error(err)) => Err(err).context("locking carry/ask.lock"),
    }
}

/// The `node` section of the user's config with everything that names the user or reaches another
/// node taken out, so that proxy, Tor and network settings still apply.
fn config_from(users: &str) -> Result<serde_json::Value, Error> {
    let mut config: serde_json::Value =
        serde_json::from_str(users).context("reading the node's config")?;
    let mut node = config["node"].take();
    let section = node
        .as_object_mut()
        .ok_or_else(|| Error::msg("reading the node's config", "it has no node section"))?;
    // It names the user's own private key
    section.remove("secret");
    section.remove("userAgent");
    // It can set a minimum feature level, below which signed refs are left out in silence
    section.remove("fetch");
    for (key, value) in [
        ("alias", serde_json::json!("rad-carry")),
        ("listen", serde_json::json!([])),
        ("externalAddresses", serde_json::json!([])),
        ("connect", serde_json::json!([])),
        ("peers", serde_json::json!({"type": "static"})),
        ("relay", serde_json::json!("never")),
        ("seedingPolicy", serde_json::json!({"default": "block"})),
    ] {
        section.insert(key.to_owned(), value);
    }
    Ok(serde_json::json!({"preferredSeeds": [], "node": node}))
}

/// Writes a repo at `at` with the refs of the one at `storage`, and its objects by reference. Each
/// ref is a plain one, as a fetch refuses to update the symbolic ones heartwood keeps.
fn copy_refs(storage: &raw::Repository, at: &Path, left_out: Option<NodeId>) -> Result<(), Error> {
    const COPYING: &str = "copying the repo's refs";
    let copy = raw::Repository::init_bare(at).context(COPYING)?;
    let left_out = left_out.map(|nid| format!("refs/namespaces/{nid}/"));
    let mut refs = Vec::new();
    for reference in storage.references().context(COPYING)? {
        let reference = reference.context(COPYING)?;
        let name = reference.name().context(COPYING)?.to_owned();
        if left_out
            .as_ref()
            .is_some_and(|prefix| name.starts_with(prefix))
        {
            continue;
        }
        match reference.resolve() {
            Ok(target) => refs.extend(target.target().map(|oid| (name, oid))),
            // A symbolic one that points at nothing
            Err(err) if err.code() == raw::ErrorCode::NotFound => {}
            Err(err) => return Err(err).context(COPYING),
        }
    }
    refs.sort();
    let mut packed = String::new();
    for (name, oid) in refs {
        let _ = writeln!(packed, "{oid} {name}");
    }
    fs::write(copy.path().join("packed-refs"), packed).context(COPYING)?;
    let objects = storage.path().join("objects");
    fs::write(
        copy.path().join("objects/info/alternates"),
        format!("{}\n", objects.display()),
    )
    .context(COPYING)
}

/// Gives a node that never ran an announcement dated 3 minutes ahead. Heartwood asks a seed
/// for announcements from 3 minutes before the last one it has, so this one asks for none
/// from the past. Without one it asks for a whole day of them, and heartwood computes a
/// slow proof-of-work for each node in there before it answers rad carry again, which can
/// take longer than [`FETCH_TIMEOUT`].
fn skip_past_announcements(home: &Home, config: Config) -> Result<(), Error> {
    const SKIPPING: &str = "making the database of a node to ask your seeds with";
    home.database_mut(config)
        .context(SKIPPING)?
        .execute(
            "INSERT INTO announcements (node, repo, type, message, signature, timestamp)
             VALUES ('', '', 'node', x'', x'', strftime('%s', 'now', '+3 minutes') * 1000)",
        )
        .context(SKIPPING)
}

impl Probe {
    /// Starts a node that has no repo and is connected to no one.
    pub fn start(profile: &Profile) -> Result<Self, Error> {
        const STARTING: &str = "starting a node to ask your seeds for newer work of yours";
        let carry_dir = config::dir(profile.home.path());
        let lock = lock_file(&carry_dir)?;
        lock.lock().context("locking carry/ask.lock")?;
        let path = home_in(&carry_dir);
        clear(&path)?;
        make_private_dir_from_env(&path).context(STARTING)?;
        let home = Home::new(&path).context(STARTING)?;
        let keystore = Keystore::new(&home.keys());
        let own = keystore
            .init("rad-carry", None, Seed::new(report::random_bytes()?))
            .context(STARTING)?;
        let users = fs::read_to_string(profile.home.config()).context(STARTING)?;
        fs::write(home.config(), config_from(&users)?.to_string()).context(STARTING)?;
        skip_past_announcements(&home, profile.config.node.database)?;
        let log = fs::File::create(path.join("node.log")).context(STARTING)?;
        // Its environment could name the user's private key, passphrase or control socket
        let child = Command::new("radicle-node")
            .env_clear()
            .envs(
                KEPT_VARIABLES
                    .iter()
                    .filter_map(|name| Some((name, std::env::var_os(name)?))),
            )
            .env("RAD_HOME", home.path())
            .stdin(Stdio::null())
            .stdout(log.try_clone().context(STARTING)?)
            .stderr(log)
            .spawn()
            .map_err(|err| match err.kind() {
                std::io::ErrorKind::NotFound => {
                    Error::refusal(missing_node(service::unit_from_env()))
                }
                _ => Error::msg(STARTING, err.to_string()),
            })?;
        let mut probe = Self {
            node: Node::new(home.socket_default()),
            child,
            home: path,
            _lock: lock,
            storage: home.storage().to_owned(),
            user: *profile.id(),
        };
        let deadline = Instant::now() + START_TIMEOUT;
        while !probe.node.is_running() {
            let has_exited = probe.child.try_wait().context(STARTING)?.is_some();
            if has_exited || Instant::now() >= deadline {
                let log = fs::read_to_string(probe.home.join("node.log")).unwrap_or_default();
                let last = log.lines().last().unwrap_or("it did not answer");
                return Err(Error::msg(STARTING, crate::state::printable(last)));
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        if probe.node.nid().context(STARTING)? != own {
            return Err(Error::msg(
                STARTING,
                "it runs with another key than its own",
            ));
        }
        probe
            .node
            .follow(probe.user, None)
            .context("telling that node to follow you")?;
        Ok(probe)
    }

    /// Asks the seed `nid`, reached at `address`, for the user's newest signed refs in `repo`. The
    /// repo must be public, as its id is named to the seed.
    ///
    /// With yours in place heartwood names your namespace when the seed's is the same or newer. It
    /// says nothing of one that is older or split, or fails, and this gives `None`. Then ask with
    /// `is_yours_left_out`, which gives the head the seed has. Not at once, as that node then
    /// announces the repo as one it has.
    pub fn ask(
        mut self,
        repo: &Repository,
        nid: NodeId,
        address: Address,
        is_yours_left_out: bool,
    ) -> Result<Option<Reply>, Error> {
        const ASKING: &str = "asking a seed for newer work of yours";
        self.node.seed(repo.id, Scope::Followed).context(ASKING)?;
        let copy = self.storage.join(repo.id.canonical());
        copy_refs(&repo.backend, &copy, is_yours_left_out.then_some(self.user))?;
        let options = ConnectOptions {
            persistent: false,
            timeout: CONNECT_TIMEOUT,
        };
        match self.node.connect(nid, address, options) {
            Ok(ConnectResult::Connected) => {}
            Ok(ConnectResult::Disconnected { reason }) => {
                return Ok(Some(Reply::Unreached(crate::state::printable(&reason))));
            }
            Err(err) => return Ok(Some(Reply::Unreached(err.to_string()))),
        }
        let fetched = self
            .node
            .fetch(repo.id, nid, FETCH_TIMEOUT, Some(FeatureLevel::None));
        Ok(match fetched {
            Ok(FetchResult::Success { namespaces, .. })
                if is_yours_left_out || namespaces.contains(&self.user) =>
            {
                Some(Reply::Head(self.head(&copy)?))
            }
            Ok(FetchResult::Failed { reason }) if reason == REFUSED => Some(Reply::TurnedAway),
            Ok(FetchResult::Failed { reason }) if is_yours_left_out => {
                Some(Reply::Failed(crate::state::printable(&reason)))
            }
            Ok(_) => None,
            Err(err) => Some(Reply::Failed(err.to_string())),
        })
    }

    fn head(&self, copy: &Path) -> Result<Option<Oid>, Error> {
        const READING: &str = "reading the signed refs a seed showed";
        let repo = raw::Repository::open_bare(copy).context(READING)?;
        match repo.refname_to_id(&crate::push::sigrefs_ref(&self.user)) {
            Ok(head) => Ok(Some(head.into())),
            Err(err) if err.code() == raw::ErrorCode::NotFound => Ok(None),
            Err(err) => Err(err).context(READING),
        }
    }
}

impl Drop for Probe {
    fn drop(&mut self) {
        // Nothing of it is kept, so it needs no clean stop
        let _ = self.child.kill();
        let _ = self.child.wait();
        // What stays is deleted by the next one
        let _ = fs::remove_dir_all(&self.home);
    }
}

#[cfg(test)]
pub mod tests {
    #[cfg(unix)]
    pub use std::os::unix::net::UnixListener;
    #[cfg(windows)]
    pub use uds_windows::UnixListener;

    use std::io::{BufRead as _, BufReader, Write as _};

    use super::*;

    #[test]
    fn a_node_left_while_it_was_starting_is_stopped_before_its_home_is_deleted() {
        let dir = tempfile::tempdir().expect("a temp dir");
        let home = home_in(dir.path());
        fs::create_dir_all(home.join("node")).expect("a home");
        fs::write(home.join("config.json"), "{}").expect("a config");
        let socket = home.join("node").join("control.sock");
        let node = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(300));
            let listener = UnixListener::bind(&socket).ok()?;
            loop {
                let (mut stream, _) = listener.accept().ok()?;
                let mut command = String::new();
                BufReader::new(&stream).read_line(&mut command).ok()?;
                stream.write_all(b"{\"success\":true}\n").ok()?;
                if command.contains("shutdown") {
                    return Some(());
                }
            }
        });
        clear(&home).expect("it clears");
        assert!(!home.exists());
        assert_eq!(node.join().expect("the node's thread"), Some(()));
    }

    #[test]
    fn the_nodes_folder_opens_only_for_the_user() {
        let dir = tempfile::tempdir().expect("a temp dir");
        let path = dir.path().join("private");
        #[cfg(windows)]
        let shown = |path: &Path| {
            let output = Command::new("icacls").arg(path).output().expect("icacls");
            String::from_utf8_lossy(&output.stdout).into_owned()
        };
        #[cfg(windows)]
        println!("The folder it is in: {}", shown(dir.path()));
        make_private_dir_from_env(&path).expect("a folder");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            let mode = fs::metadata(&path)
                .expect("the folder")
                .permissions()
                .mode();
            assert_eq!(mode & 0o777, 0o700);
        }
        #[cfg(windows)]
        {
            let own = shown(&path);
            assert_eq!(own.matches(":(").count(), 1, "{own}");
            assert!(shown(dir.path()).matches(":(").count() > 1);
        }
        fs::write(path.join("key"), "x").expect("a file in it");
        assert_eq!(fs::read(path.join("key")).expect("the file"), b"x");
        fs::remove_dir_all(&path).expect("it is deleted");
    }

    #[cfg(windows)]
    #[test]
    fn a_home_with_a_file_still_open_is_deleted_once_the_file_is_closed() {
        use std::os::windows::fs::OpenOptionsExt as _;
        let dir = tempfile::tempdir().expect("a temp dir");
        let home = home_in(dir.path());
        fs::create_dir(&home).expect("a home");
        let open = fs::OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(true)
            .share_mode(0)
            .open(home.join("node.log"))
            .expect("a file");
        assert!(fs::remove_dir_all(&home).is_err());
        let closing = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(300));
            drop(open);
        });
        clear(&home).expect("it clears");
        closing.join().expect("the closing thread");
        assert!(!home.exists());
    }

    // A link needs extra rights on Windows
    #[cfg(unix)]
    #[test]
    fn a_link_in_place_of_the_home_is_deleted_and_the_node_it_leads_to_is_left_alone() {
        let dir = tempfile::tempdir().expect("a temp dir");
        let (other, home) = (dir.path().join("other"), home_in(dir.path()));
        fs::create_dir_all(other.join("node")).expect("a home");
        let node = UnixListener::bind(other.join("node/control.sock")).expect("a socket");
        node.set_nonblocking(true).expect("non-blocking");
        std::os::unix::fs::symlink(&other, &home).expect("a link");
        clear(&home).expect("it clears");
        assert!(fs::symlink_metadata(&home).is_err());
        assert!(node.accept().is_err());
    }

    #[test]
    fn the_nodes_config_keeps_the_users_network_and_not_the_users_key() {
        let config = config_from(
            r#"{"preferredSeeds":["a@b:1"],"publicExplorer":"https://me.example/$rid","node":{"alias":"me","secret":"/key","fetch":{"signedReferences":{"featureLevel":{"minimum":"parent"}}},"listen":["0.0.0.0:8776"],
            "externalAddresses":["me.example:8776"],"connect":["a@b:1"],"network":"test","proxy":"127.0.0.1:9050"}}"#,
        )
        .expect("a config");
        assert_eq!(
            config,
            serde_json::json!({"preferredSeeds":[],"node":{"alias":"rad-carry","listen":[],
                "externalAddresses":[],"connect":[],"network":"test","proxy":"127.0.0.1:9050",
                "peers":{"type":"static"},"relay":"never","seedingPolicy":{"default":"block"}}})
        );
    }
}

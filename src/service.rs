//! `rad carry service`: the systemd user unit that keeps `rad carry run` going.

use std::env;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

use radicle::Profile;

use crate::error::{Context as _, Error};
use crate::view::KeyProblem;

const UNIT: &str = include_str!("../packaging/systemd/rad-carry.service");
const UNIT_NAME: &str = "rad-carry.service";
/// Heartwood's own user unit for the node, `systemd/user/radicle-node.service` in its repo.
const NODE_UNIT: &str = "radicle-node.service";

/// The unit with `ExecStart` pointing at `exe`, and the environment the service needs pinned.
/// `path` is pinned as given, so pass it through `absolute_path` first. With `is_tied_to_node` it
/// starts and stops with heartwood's node unit, else it starts at login and waits for the node.
pub fn unit(exe: &Path, path: &str, rad_home: Option<&Path>, is_tied_to_node: bool) -> String {
    let mut text = String::new();
    for line in UNIT.lines() {
        if is_tied_to_node && line == "WantedBy=default.target" {
            text.push_str(&format!("WantedBy={NODE_UNIT}\n"));
            continue;
        }
        if line.starts_with("ExecStart=") {
            // `$` is expanded in ExecStart and nowhere else
            let exe = quoted(&exe.display().to_string()).replace('$', "$$");
            text.push_str(&format!("ExecStart=\"{exe}\" run\n"));
        } else {
            text.push_str(line);
            text.push('\n');
        }
        if is_tied_to_node && line.starts_with("After=") {
            text.push_str(&format!("After={NODE_UNIT}\nPartOf={NODE_UNIT}\n"));
        }
        if line == "[Service]" {
            // The user manager's PATH often lacks ~/.radicle/bin, where git-remote-rad lives
            text.push_str(&format!("Environment=\"PATH={}\"\n", quoted(path)));
            if let Some(home) = rad_home {
                let home = quoted(&home.display().to_string());
                text.push_str(&format!("Environment=\"RAD_HOME={home}\"\n"));
            }
        }
    }
    text
}

/// `value` escaped for a double-quoted systemd value, where `%` starts a specifier.
fn quoted(value: &str) -> String {
    value
        .replace('\\', "\\\\")
        .replace('"', "\\\"")
        .replace('%', "%%")
}

/// `path` with every entry that is not absolute dropped, because the service would resolve one
/// against its own working directory and could run a `git` planted there.
pub fn absolute_path(path: &str) -> String {
    let dirs: Vec<PathBuf> = env::split_paths(path)
        .filter(|dir| dir.is_absolute())
        .collect();
    env::join_paths(dirs)
        .expect("entries split on the separator hold none, so they join back")
        .to_string_lossy()
        .into_owned()
}

fn unit_dir_from_env() -> Result<PathBuf, Error> {
    let config = env::var_os("XDG_CONFIG_HOME")
        .map(PathBuf::from)
        .or_else(|| env::var_os("HOME").map(|home| PathBuf::from(home).join(".config")))
        .ok_or_else(|| {
            Error::msg(
                "finding the unit directory",
                "neither XDG_CONFIG_HOME nor HOME is set",
            )
        })?;
    Ok(config.join("systemd").join("user"))
}

fn on_path(name: &str, path: &str) -> bool {
    env::split_paths(path).any(|dir| dir.join(name).is_file())
}

fn systemctl(args: &[&str]) -> Result<(), Error> {
    let status = Command::new("systemctl")
        .arg("--user")
        .args(args)
        .status()
        .context("running systemctl")?;
    if status.success() {
        Ok(())
    } else {
        Err(Error::msg(
            "running systemctl",
            format!("systemctl --user {} failed", args.join(" ")),
        ))
    }
}

/// What `systemctl --user <query> radicle-node.service` prints, trimmed.
fn node_unit(query: &str) -> Result<String, Error> {
    let output = Command::new("systemctl")
        .args(["--user", query, NODE_UNIT])
        .output()
        .context("asking systemctl about radicle-node.service")?;
    Ok(String::from_utf8_lossy(&output.stdout).trim().to_owned())
}

/// How the node runs, as far as tying to its unit goes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NodeUnit {
    /// Enabled and running now, so the node runs as that unit and rad carry ties to it.
    Running,
    /// Enabled but not running. An enabled unit that never starts is common (heartwood's sample
    /// needs a network-online.target the user manager lacks), and tying to it would leave rad
    /// carry never started, so rad carry does not tie.
    EnabledStopped,
    /// Not enabled, so the node starts some other way, `rad node start` most often.
    Absent,
}

/// Only an enabled unit counts. A runtime enable is gone after a reboot while rad carry's link
/// to it stays, which would leave rad carry never started.
fn node_unit_from_env() -> Result<NodeUnit, Error> {
    if node_unit("is-enabled")? != "enabled" {
        return Ok(NodeUnit::Absent);
    }
    Ok(if node_unit("is-active")? == "active" {
        NodeUnit::Running
    } else {
        NodeUnit::EnabledStopped
    })
}

/// What the installed unit file says about how the service starts.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Unit {
    /// No unit file, so `install` has not run, or `uninstall` removed it.
    Missing,
    /// It starts and stops with radicle-node.service.
    TiedToNode,
    /// It starts at every login and waits for the node.
    AtLogin,
    /// The NixOS module's system unit, which the module manages and starts and stops with
    /// radicle-node.service. This program wrote no file for it, so the environment says so.
    System,
    /// No systemd on this platform, as on Windows and macOS, so the user starts `rad carry
    /// run`.
    Manual,
}

/// Only Linux has a service this program can install.
const HAS_SYSTEMD: bool = cfg!(target_os = "linux");

/// Why there is no service to install or remove here.
const NO_SYSTEMD: &str = if cfg!(windows) {
    "rad carry has no service on Windows. Start it with `rad carry run`, and it runs until you close that window"
} else {
    "only systemd is supported. Run `rad carry run` from your own service manager"
};

/// The variable the NixOS module sets on `rad-carry.service` and in `rad-carry-system`.
const SYSTEM_UNIT_VARIABLE: &str = "RAD_CARRY_SYSTEM_UNIT";

/// Whether this process runs as, or through, the NixOS module's system unit.
pub fn is_system_unit_from_env() -> bool {
    env::var_os(SYSTEM_UNIT_VARIABLE).is_some_and(|value| !value.is_empty())
}

/// The unit file's text read as a `Unit`.
fn unit_of(text: Option<&str>) -> Unit {
    let wanted_by = format!("WantedBy={NODE_UNIT}");
    match text {
        None => Unit::Missing,
        Some(text) if text.lines().any(|line| line == wanted_by) => Unit::TiedToNode,
        Some(_) => Unit::AtLogin,
    }
}

/// The unit file `install` wrote, read afresh. A missing or unreadable file reads as missing.
/// The NixOS module's system unit wins, because no user unit file describes it.
pub fn unit_from_env() -> Unit {
    if is_system_unit_from_env() {
        return Unit::System;
    }
    if !HAS_SYSTEMD {
        return Unit::Manual;
    }
    let text = unit_dir_from_env()
        .ok()
        .and_then(|dir| fs::read_to_string(dir.join(UNIT_NAME)).ok());
    unit_of(text.as_deref())
}

/// Whether the systemd user manager's environment, which the service starts with, holds a way
/// to the key. `None` when `systemctl` cannot say. It only reads, never imports anything.
pub fn has_key_source_from_env() -> Option<bool> {
    let output = Command::new("systemctl")
        .args(["--user", "show-environment"])
        .output()
        .ok()
        .filter(|output| output.status.success())?;
    Some(has_key_source(&String::from_utf8_lossy(&output.stdout)))
}

/// Why `profile` has no signer, from the keystore and whether `RAD_PASSPHRASE` is set, which is
/// how the NixOS unit hands on the passphrase credential.
pub fn key_problem_from_env(profile: &Profile) -> KeyProblem {
    let has_passphrase = env::var_os("RAD_PASSPHRASE").is_some_and(|value| !value.is_empty());
    match (profile.keystore.is_encrypted(), has_passphrase) {
        (Ok(true), false) => KeyProblem::NeedsPassphrase,
        (Ok(true), true) => KeyProblem::WrongPassphrase,
        _ => KeyProblem::Absent,
    }
}

/// Whether this shell reaches your Radicle CLI's private key, told without unlocking it: a key
/// with no passphrase, or a passphrase in `RAD_PASSPHRASE`, counts as reached, so a wrong
/// passphrase is left to the service to report. Only with neither is the ssh agent asked.
pub fn is_key_reachable_from_env(profile: &Profile) -> bool {
    match profile.keystore.is_encrypted() {
        Ok(false) => true,
        Ok(true) if env::var_os("RAD_PASSPHRASE").is_some_and(|value| !value.is_empty()) => true,
        // radicle reads no passphrase here, so this asks the agent and decrypts nothing
        Ok(true) => profile.signer().is_ok(),
        Err(_) => false,
    }
}

/// Whether `show-environment`'s output names an ssh agent socket or a passphrase.
fn has_key_source(environment: &str) -> bool {
    environment
        .lines()
        .any(|line| line.starts_with("SSH_AUTH_SOCK=") || line.starts_with("RAD_PASSPHRASE="))
}

/// How `install` set the service up.
pub struct Installed {
    pub file: PathBuf,
    /// How the node ran at install. Only `Running` ties rad carry to it.
    pub node_unit: NodeUnit,
    /// Whether the user manager can hand the service a key source, `None` when unknown.
    pub has_key_source: Option<bool>,
}

/// Writes the user unit and starts it. Beside an enabled and running `radicle-node.service` it
/// starts and stops with the node, else it starts at every login and waits for the node.
pub fn install_from_env() -> Result<Installed, Error> {
    if !HAS_SYSTEMD {
        return Err(Error::msg("installing the service", NO_SYSTEMD));
    }
    let path = absolute_path(&env::var("PATH").context("reading PATH")?);
    for needed in ["git", "git-remote-rad", "radicle-node"] {
        if !on_path(needed, &path) {
            return Err(Error::msg(
                "installing the service",
                format!("{needed} is not on PATH"),
            ));
        }
    }
    let exe = env::current_exe().context("finding the rad-carry binary")?;
    let rad_home = env::var_os("RAD_HOME").map(PathBuf::from);
    let dir = unit_dir_from_env()?;
    fs::create_dir_all(&dir).context("creating the unit directory")?;
    let node_unit = node_unit_from_env()?;
    let is_tied_to_node = node_unit == NodeUnit::Running;
    let file = dir.join(UNIT_NAME);
    fs::write(
        &file,
        unit(&exe, &path, rad_home.as_deref(), is_tied_to_node),
    )
    .context("writing the unit")?;
    systemctl(&["daemon-reload"])?;
    // `reenable` drops the link an earlier install made under the other target, and `restart`
    // runs the unit just written even when an older one is running
    systemctl(&["reenable", UNIT_NAME])?;
    systemctl(&["restart", UNIT_NAME])?;
    Ok(Installed {
        file,
        node_unit,
        has_key_source: has_key_source_from_env(),
    })
}

/// Stops the service and removes the unit `install` wrote.
pub fn uninstall_from_env() -> Result<(), Error> {
    if !HAS_SYSTEMD {
        return Err(Error::msg("removing the service", NO_SYSTEMD));
    }
    let file = unit_dir_from_env()?.join(UNIT_NAME);
    systemctl(&["disable", "--now", UNIT_NAME])?;
    if file.exists() {
        fs::remove_file(&file).context("removing the unit")?;
    }
    systemctl(&["daemon-reload"])
}

// A unit file is written on Linux only, and its paths are not Windows ones
#[cfg(all(test, not(windows)))]
mod tests {
    use super::*;

    #[test]
    fn the_unit_file_says_whether_the_service_is_missing_tied_or_started_at_login() {
        assert_eq!(unit_of(None), Unit::Missing);
        let at_login = unit(Path::new("/usr/bin/rad-carry"), "/usr/bin", None, false);
        assert_eq!(unit_of(Some(&at_login)), Unit::AtLogin);
        let tied = unit(Path::new("/usr/bin/rad-carry"), "/usr/bin", None, true);
        assert_eq!(unit_of(Some(&tied)), Unit::TiedToNode);
    }

    #[test]
    fn the_user_manager_has_a_key_source_when_it_holds_an_agent_socket_or_a_passphrase() {
        assert!(has_key_source(
            "HOME=/h\nSSH_AUTH_SOCK=/run/user/1000/agent\n"
        ));
        assert!(has_key_source("RAD_PASSPHRASE=x\n"));
        assert!(!has_key_source("HOME=/h\nXSSH_AUTH_SOCK=/x\nPATH=/bin\n"));
    }

    #[test]
    fn the_unit_pins_only_absolute_path_entries_and_escapes_what_systemd_expands() {
        let path = absolute_path("/usr/bin:bin::.:/home/u/100%/.radicle/bin");
        assert_eq!(path, "/usr/bin:/home/u/100%/.radicle/bin");
        let text = unit(
            Path::new("/home/u/$x \"q\"/rad-carry"),
            &path,
            Some(Path::new("/home/u/100%/.radicle")),
            false,
        );
        assert!(text.contains("ExecStart=\"/home/u/$$x \\\"q\\\"/rad-carry\" run\n"));
        assert!(text.contains("Environment=\"PATH=/usr/bin:/home/u/100%%/.radicle/bin\"\n"));
        assert!(text.contains("Environment=\"RAD_HOME=/home/u/100%%/.radicle\"\n"));
        assert!(text.contains("WantedBy=default.target\n"));
        assert!(!text.contains("radicle-node.service"));
        // Beside heartwood's node unit, it starts and stops with the node
        let tied = unit(Path::new("/usr/bin/rad-carry"), "/usr/bin", None, true);
        assert!(tied.contains("After=radicle-node.service\nPartOf=radicle-node.service\n"));
        assert!(tied.contains("WantedBy=radicle-node.service\n"));
        assert!(!tied.contains("default.target"));
    }
}

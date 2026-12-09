//! `rad carry service`: the systemd user unit that keeps `rad carry run` going.

use std::env;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

use crate::error::{Context as _, Error};

const UNIT: &str = include_str!("../packaging/systemd/rad-carry.service");
const UNIT_NAME: &str = "rad-carry.service";

/// The unit with `ExecStart` pointing at `exe`, and the environment the service needs pinned.
pub fn unit(exe: &Path, path: &str, rad_home: Option<&Path>) -> String {
    let mut text = String::new();
    for line in UNIT.lines() {
        if line.starts_with("ExecStart=") {
            text.push_str(&format!("ExecStart=\"{}\" run\n", exe.display()));
        } else {
            text.push_str(line);
            text.push('\n');
        }
        if line == "[Service]" {
            // The user manager's PATH often lacks ~/.radicle/bin, where git-remote-rad lives
            text.push_str(&format!("Environment=\"PATH={path}\"\n"));
            if let Some(home) = rad_home {
                text.push_str(&format!("Environment=\"RAD_HOME={}\"\n", home.display()));
            }
        }
    }
    text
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

/// Writes the user unit and starts it now and at every login.
pub fn install_from_env() -> Result<PathBuf, Error> {
    if !cfg!(target_os = "linux") {
        return Err(Error::msg(
            "installing the service",
            "only systemd is supported. Run `rad carry run` from your own service manager",
        ));
    }
    let path = env::var("PATH").context("reading PATH")?;
    for needed in ["git", "git-remote-rad"] {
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
    let file = dir.join(UNIT_NAME);
    fs::write(&file, unit(&exe, &path, rad_home.as_deref())).context("writing the unit")?;
    systemctl(&["daemon-reload"])?;
    systemctl(&["enable", "--now", UNIT_NAME])?;
    Ok(file)
}

/// Stops the service and removes the unit `install` wrote.
pub fn uninstall_from_env() -> Result<(), Error> {
    let file = unit_dir_from_env()?.join(UNIT_NAME);
    systemctl(&["disable", "--now", UNIT_NAME])?;
    if file.exists() {
        fs::remove_file(&file).context("removing the unit")?;
    }
    systemctl(&["daemon-reload"])
}

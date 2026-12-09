//! `rad carry service`: the systemd user unit that keeps `rad carry run` going.

use std::env;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

use crate::error::{Context as _, Error};

const UNIT: &str = include_str!("../packaging/systemd/rad-carry.service");
const UNIT_NAME: &str = "rad-carry.service";

/// The unit with `ExecStart` pointing at `exe`, and the environment the service needs pinned.
/// `path` is pinned as given, so pass it through `absolute_path` first.
pub fn unit(exe: &Path, path: &str, rad_home: Option<&Path>) -> String {
    let mut text = String::new();
    for line in UNIT.lines() {
        if line.starts_with("ExecStart=") {
            // `$` is expanded in ExecStart and nowhere else
            let exe = quoted(&exe.display().to_string()).replace('$', "$$");
            text.push_str(&format!("ExecStart=\"{exe}\" run\n"));
        } else {
            text.push_str(line);
            text.push('\n');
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

/// Writes the user unit and starts it now and at every login.
pub fn install_from_env() -> Result<PathBuf, Error> {
    if !cfg!(target_os = "linux") {
        return Err(Error::msg(
            "installing the service",
            "only systemd is supported. Run `rad carry run` from your own service manager",
        ));
    }
    let path = absolute_path(&env::var("PATH").context("reading PATH")?);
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_unit_pins_only_absolute_path_entries_and_escapes_what_systemd_expands() {
        let path = absolute_path("/usr/bin:bin::.:/home/u/100%/.radicle/bin");
        assert_eq!(path, "/usr/bin:/home/u/100%/.radicle/bin");
        let text = unit(
            Path::new("/home/u/$x \"q\"/rad-carry"),
            &path,
            Some(Path::new("/home/u/100%/.radicle")),
        );
        assert!(text.contains("ExecStart=\"/home/u/$$x \\\"q\\\"/rad-carry\" run\n"));
        assert!(text.contains("Environment=\"PATH=/usr/bin:/home/u/100%%/.radicle/bin\"\n"));
        assert!(text.contains("Environment=\"RAD_HOME=/home/u/100%%/.radicle\"\n"));
    }
}

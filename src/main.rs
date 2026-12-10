//! `rad carry`: pushes Radicle changes a carrier node signed with this node's key.

mod carried;
mod config;
mod error;
mod land;
mod node;
mod rule;
mod run;
mod service;
mod state;

use std::env;
use std::process::ExitCode;

use clap::{Parser, Subcommand};
use radicle::Profile;
use radicle::node::{Handle as _, NodeId};

use crate::config::Carrier;
use crate::error::{Context as _, Error};
use crate::state::Level;

// Set as `about`, since clap drops a doc comment's final full stop.
#[derive(Parser)]
#[command(
    name = "rad-carry",
    bin_name = "rad carry",
    version,
    about = "A handy Radicle helper automatically pushing with your Radicle CLI's node changes \
             you've signed with your carrier nodes, so they reach the Radicle network. Helpful \
             when you've set up your carrier-writer Multi-Device Identity scheme."
)]
struct Cli {
    #[command(subcommand)]
    command: Option<Command>,
}

#[derive(Subcommand)]
enum Command {
    /// List a carrier node whose signed changes rad carry may push, and follow it
    Add {
        nid: NodeId,
        /// What the log calls it
        #[arg(long, default_value = "carrier")]
        name: String,
    },
    /// Stop pushing a carrier node's changes, and unfollow it unless you followed it before `add`
    Forget { nid: NodeId },
    /// Print the listed carrier nodes
    List,
    /// Print what waits and why (the default)
    Status,
    /// Print every landing and error so far
    Log,
    /// Watch the node and push carried changes, as the service does
    Run,
    /// Manage the systemd user unit
    Service {
        #[command(subcommand)]
        action: ServiceAction,
    },
}

#[derive(Subcommand)]
enum ServiceAction {
    /// Write the unit and start it, with the node if radicle-node.service runs it, else at login
    Install,
    /// Stop the unit and remove it
    Uninstall,
}

/// A command's failure: rad carry's own refusal, printed as is, or an error.
enum Failure {
    Refused(String),
    Error(Error),
}

impl From<Error> for Failure {
    fn from(err: Error) -> Self {
        Failure::Error(err)
    }
}

fn main() -> ExitCode {
    let cli = Cli::parse();
    let outcome = match cli.command.unwrap_or(Command::Status) {
        Command::Add { nid, name } => add(nid, name),
        Command::Forget { nid } => forget(nid),
        Command::List => list(),
        Command::Status => status(),
        Command::Log => log(),
        Command::Run => run(),
        Command::Service { action } => match action {
            ServiceAction::Install => service::install_from_env()
                .map(|installed| {
                    println!("Installed and started {}", installed.file.display());
                    println!(
                        "{}",
                        match installed.node_unit {
                            service::NodeUnit::Running => {
                                "It starts and stops with radicle-node.service."
                            }
                            service::NodeUnit::EnabledStopped => {
                                "It starts at every login and waits whenever the node is not running. \
                                 radicle-node.service is enabled but not running, so rad carry is not tied to it. \
                                 If radicle-node.service runs your node, install again while it runs."
                            }
                            service::NodeUnit::Absent => {
                                "It starts at every login and waits whenever the node is not running."
                            }
                        }
                    );
                })
                .map_err(Failure::from),
            ServiceAction::Uninstall => service::uninstall_from_env()
                .map(|()| println!("Stopped and removed the rad carry service"))
                .map_err(Failure::from),
        },
    };
    match outcome {
        Ok(()) => ExitCode::SUCCESS,
        Err(Failure::Refused(message)) => {
            eprintln!("{message}");
            ExitCode::FAILURE
        }
        Err(Failure::Error(err)) => {
            eprintln!("error: {err}");
            ExitCode::FAILURE
        }
    }
}

fn profile() -> Result<Profile, Error> {
    Profile::load().context("loading the Radicle profile (run rad auth)")
}

fn short(nid: &NodeId) -> String {
    let nid = nid.to_string();
    nid[nid.len().saturating_sub(8)..].to_owned()
}

fn add(nid: NodeId, name: String) -> Result<(), Failure> {
    let profile = profile()?;
    let dir = config::dir(profile.home.path());
    let mut config = config::load(&dir).context("reading the carrier list")?;
    if nid == *profile.id() {
        return Err(Failure::Refused("That is this node's own NID.".to_owned()));
    }
    if config.carrier(&nid).is_some() {
        println!("{nid} is already listed.");
        return Ok(());
    }
    let Some(mut node) = node::running(&profile) else {
        return Err(Failure::Refused(node::NOT_RUNNING.to_owned()));
    };
    let policies = profile.policies().context("opening the policy database")?;
    if policies
        .is_blocked(&nid)
        .context("reading the follow policy")?
    {
        return Err(Failure::Refused(format!(
            "This node blocks {nid}, so rad carry won't list it. If this carrier node is yours, run `rad unblock {nid}` first."
        )));
    }
    let was_followed_before = policies
        .is_following(&nid)
        .context("reading the follow policy")?;
    drop(policies);
    // The list is written before the follow, so a follow never happens without its record
    let was_forgotten = config.forgotten.contains(&nid);
    if was_forgotten {
        println!("{nid} was forgotten. Merges it signed meanwhile can land again.");
    }
    config.forgotten.retain(|forgotten| *forgotten != nid);
    config.carriers.push(Carrier {
        nid,
        name: name.clone(),
        added: state::now(),
        was_followed_before,
    });
    config::save(&dir, &config).context("writing the carrier list")?;
    if !was_followed_before && let Err(err) = node.follow(nid, None) {
        config.carriers.retain(|carrier| carrier.nid != nid);
        if was_forgotten {
            config.forgotten.push(nid);
        }
        config::save(&dir, &config).context("writing the carrier list")?;
        return Err(Failure::Error(Error::msg(
            "following the carrier",
            err.to_string(),
        )));
    }
    state::log(
        &dir,
        Level::Info,
        &format!("Listed {name} (node {})", short(&nid)),
    );
    println!("Listed {name} ({nid}). rad carry lands the merges it carries from now on.");
    Ok(())
}

fn forget(nid: NodeId) -> Result<(), Failure> {
    let profile = profile()?;
    let dir = config::dir(profile.home.path());
    let mut config = config::load(&dir).context("reading the carrier list")?;
    let Some(carrier) = config.carrier(&nid).cloned() else {
        return Err(Failure::Refused(format!("{nid} is not listed.")));
    };
    // Unlisting comes first and needs no node, because it is what stops a lost carrier's merges
    config.carriers.retain(|listed| listed.nid != nid);
    if !config.forgotten.contains(&nid) {
        config.forgotten.push(nid);
    }
    config::save(&dir, &config).context("writing the carrier list")?;
    state::log(
        &dir,
        Level::Info,
        &format!("Forgot {} (node {})", carrier.name, short(&nid)),
    );
    println!(
        "Unlisted {} ({nid}). rad carry lands none of its merges now.",
        carrier.name
    );
    if carrier.was_followed_before {
        return Ok(());
    }
    let Some(mut node) = node::running(&profile) else {
        return Err(Failure::Refused(format!(
            "{}\nIt stays followed. Run `rad unfollow {nid}` once the node runs, if you want that.",
            node::NOT_RUNNING
        )));
    };
    let policies = profile.policies().context("opening the policy database")?;
    // Node::unfollow deletes the policy row whatever it holds, so a Block the user set stays
    if policies
        .is_blocked(&nid)
        .context("reading the follow policy")?
    {
        println!("It stays blocked, as you set.");
        return Ok(());
    }
    if policies
        .is_following(&nid)
        .context("reading the follow policy")?
    {
        drop(policies);
        node.unfollow(nid)
            .map_err(|err| Error::msg("unfollowing the carrier", err.to_string()))?;
        println!("Unfollowed it, as rad carry followed it at `add`.");
    }
    Ok(())
}

fn list() -> Result<(), Failure> {
    let profile = profile()?;
    let config =
        config::load(&config::dir(profile.home.path())).context("reading the carrier list")?;
    if config.carriers.is_empty() {
        println!("No carriers listed. Run `rad carry add <NID>`.");
    }
    for carrier in &config.carriers {
        println!(
            "{}\t{}\tadded {}",
            carrier.name,
            carrier.nid,
            state::utc(carrier.added)
        );
    }
    Ok(())
}

/// The minutes from now until `at`, at least 1.
fn minutes_until(at: u64) -> u64 {
    at.saturating_sub(state::now()).div_ceil(60).max(1)
}

/// The node line when the service starts with radicle-node.service: `rad node start` runs the
/// node outside that unit, so rad carry would stay stopped.
const NOT_RUNNING_TIED: &str = "Not writing: the Radicle CLI's node is not running. rad carry starts with radicle-node.service (systemctl --user start radicle-node)";

fn status() -> Result<(), Failure> {
    let profile = profile()?;
    let dir = config::dir(profile.home.path());
    let config = config::load(&dir).context("reading the carrier list")?;
    // A service tied to the node stops with it, so only starting the node's unit brings it back
    let is_node_down = node::running(&profile).is_none();
    let is_stopped_with_node = is_node_down && service::is_tied_from_env();
    if is_stopped_with_node {
        println!("{NOT_RUNNING_TIED}");
    } else if is_node_down {
        println!("{}", node::NOT_RUNNING);
    }
    // This shell's environment, not the service's, which may differ: the service's own key
    // wait shows on each merge's line below
    if profile.signer().is_err() {
        println!(
            "Your key is not reachable from this shell (rad auth). The service checks its own environment, and its lines below say if it waits for the key."
        );
    }
    if config.carriers.is_empty() {
        println!("No carriers listed. Run `rad carry add <NID>`.");
    }
    let status = state::read_status(&dir);
    let now = state::now();
    // The service's own record carries its retry times, but it only reflects what the service
    // last judged. With none running, storage is read afresh with the service's judgement.
    let mut errors = Vec::new();
    let stored = if status.as_ref().is_some_and(|status| !status.is_stale(now)) {
        Vec::new()
    } else {
        run::stored_merges(&profile, &mut errors)
    };
    let lines = report(status.as_ref(), now, &stored, is_stopped_with_node);
    // After the header the report opens with, so a read failure reads as part of it
    let header = lines.len().min(1);
    for line in &lines[..header] {
        println!("{line}");
    }
    for error in errors {
        println!("{error}");
    }
    for line in &lines[header..] {
        println!("{line}");
    }
    Ok(())
}

/// The lines `rad carry status` prints below the node and key checks. `stored` is what storage
/// holds, used when the service is not running and so not keeping `status` current.
fn report(
    status: Option<&state::Status>,
    now: u64,
    stored: &[state::MergeStatus],
    is_stopped_with_node: bool,
) -> Vec<String> {
    let mut lines = Vec::new();
    // Every line that advises reinstalling takes this one suffix. A service tied to the node
    // stops with it, and the node line above says to start the node's unit, while reinstalling
    // then would untie it.
    let install = if is_stopped_with_node {
        ""
    } else {
        " Run `rad carry service install`."
    };
    // Each merge with the label of its last error, which differs when it comes from the
    // service's record and not from this read
    let merges: Vec<(&state::MergeStatus, Option<(&str, &str)>)> = match status {
        None => {
            lines.push(format!("rad carry has not run yet.{install}"));
            stored
                .iter()
                .map(|merge| (merge, own_error(merge)))
                .collect()
        }
        Some(status) if status.is_stale(now) => {
            lines.push(format!(
                "rad carry is not running (last seen {}).{install}",
                state::utc(status.updated)
            ));
            // The fresh judgement stands, but the last diagnosis the service recorded for the
            // same merge (a failed push, a failed fetch) is what the user needs to see
            stored
                .iter()
                .map(|merge| {
                    let recorded = status
                        .merges
                        .iter()
                        .find(|old| {
                            (&old.rid, &old.patch, &old.carrier)
                                == (&merge.rid, &merge.patch, &merge.carrier)
                                && old.entry.is_some()
                                && old.entry == merge.entry
                        })
                        .and_then(|old| old.last_error.as_deref());
                    let error = own_error(merge)
                        .or(recorded.map(|error| ("last error (when rad carry last ran)", error)));
                    (merge, error)
                })
                .collect()
        }
        Some(status) => status
            .merges
            .iter()
            .map(|merge| (merge, own_error(merge)))
            .collect(),
    };
    if let Some(status) = status
        && !status.problems.is_empty()
    {
        lines.push(
            "Landings that went wrong, until the next clean landing in that repository:".to_owned(),
        );
        for problem in &status.problems {
            lines.push(format!("  {}", problem.message));
        }
    }
    let waiting: Vec<_> = merges
        .iter()
        .filter(|(merge, _)| merge.state == "waiting")
        .collect();
    lines.push(match waiting.len() {
        0 => "No merges waiting to land.".to_owned(),
        1 => "1 merge waiting:".to_owned(),
        count => format!("{count} merges waiting:"),
    });
    for (merge, error) in &waiting {
        let next = merge
            .next_try
            .map(|at| format!(", next try in {} min", minutes_until(at)))
            .unwrap_or_default();
        lines.push(format!("  {}{next}", merge.message));
        if let Some((label, error)) = error {
            lines.push(format!("    {label}: {}", error.replace('\n', "\n    ")));
        }
    }
    for (merge, _) in merges.iter().filter(|(merge, _)| merge.state != "waiting") {
        lines.push(format!("  {}", merge.message));
    }
    lines
}

/// The merge's own last error, labelled for a line that reflects the latest read.
fn own_error(merge: &state::MergeStatus) -> Option<(&str, &str)> {
    merge
        .last_error
        .as_deref()
        .map(|error| ("last error", error))
}

fn log() -> Result<(), Failure> {
    let profile = profile()?;
    let log = state::read_log(&config::dir(profile.home.path())).context("reading the log")?;
    print!("{log}");
    Ok(())
}

fn run() -> Result<(), Failure> {
    let profile = profile()?;
    require_key_source(&profile)?;
    run::run(profile).map_err(Failure::from)
}

/// Refuses to start with no key source at all. Exiting lets systemd restart rad carry with the
/// manager's current environment, which may hold an agent by then.
fn require_key_source(profile: &Profile) -> Result<(), Failure> {
    if let Err(error) = profile.signer()
        && env::var_os("SSH_AUTH_SOCK").is_none()
        && env::var_os("RAD_PASSPHRASE").is_none()
    {
        return Err(Failure::Error(Error::msg(
            "Waiting for the key. Run rad auth, or start an ssh-agent",
            error.to_string(),
        )));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn merge(message: &str) -> state::MergeStatus {
        state::MergeStatus {
            rid: "rad:z".to_owned(),
            patch: "p".to_owned(),
            carrier: "n".to_owned(),
            entry: Some("e1".to_owned()),
            state: "waiting".to_owned(),
            message: message.to_owned(),
            next_try: None,
            last_error: None,
        }
    }

    #[test]
    fn report_over_a_stale_status_shows_stored_merges_with_the_last_recorded_error() {
        let mut recorded = merge("R1 of patch x: waiting for a fetch");
        recorded.last_error = Some("push refused".to_owned());
        let mut gone = merge("R1 of patch y: waiting for a fetch");
        gone.patch = "q".to_owned();
        gone.last_error = Some("gone error".to_owned());
        let mut replaced = merge("R1 of patch z: waiting for a fetch");
        replaced.patch = "z".to_owned();
        replaced.last_error = Some("old merge error".to_owned());
        let mut newer = merge("R2 of patch z: ready");
        newer.patch = "z".to_owned();
        newer.entry = Some("e2".to_owned());
        let status = state::Status {
            updated: 1_000,
            is_node_running: true,
            problems: Vec::new(),
            merges: vec![recorded, gone, replaced],
        };
        let now = 1_000 + 4 * state::HEARTBEAT.as_secs();
        let lines = report(
            Some(&status),
            now,
            &[merge("R1 of patch x: ready"), newer.clone()],
            false,
        );
        assert!(lines[0].starts_with("rad carry is not running"));
        assert!(lines.contains(&"2 merges waiting:".to_owned()));
        assert!(lines.contains(&"  R1 of patch x: ready".to_owned()));
        assert!(
            lines.contains(&"    last error (when rad carry last ran): push refused".to_owned())
        );
        assert!(!lines.iter().any(|line| line.contains("gone error")));
        assert!(!lines.iter().any(|line| line.contains("old merge error")));
        assert!(lines[0].contains("service install"));
        // A service tied to the node stops with it, so reinstalling is no fix then
        let lines = report(Some(&status), now, &[], true);
        assert!(lines[0].starts_with("rad carry is not running"));
        assert!(!lines[0].contains("service install"));
        let lines = report(None, now, &[], true);
        assert_eq!(lines[0], "rad carry has not run yet.");
    }
}

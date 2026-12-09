//! `rad carry`: lands Radicle merges that a Grove signed with this node's key.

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

/// Land Radicle merges you signed on another device, from the computer that holds your key.
#[derive(Parser)]
#[command(name = "rad-carry", bin_name = "rad carry", version)]
struct Cli {
    #[command(subcommand)]
    command: Option<Command>,
}

#[derive(Subcommand)]
enum Command {
    /// List a Grove whose signed merges may land, and follow it
    Add {
        nid: NodeId,
        /// What the log calls it
        #[arg(long, default_value = "Grove")]
        name: String,
    },
    /// Stop landing a Grove's merges, and unfollow it unless you followed it before `add`
    Forget { nid: NodeId },
    /// Print the listed Groves
    List,
    /// Print what waits and why (the default)
    Status,
    /// Print every landing and error so far
    Log,
    /// Watch the node and land merges, as the service does
    Run,
    /// Manage the systemd user unit
    Service {
        #[command(subcommand)]
        action: ServiceAction,
    },
}

#[derive(Subcommand)]
enum ServiceAction {
    /// Write the unit and start it now and at every login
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
                .map(|file| println!("Installed and started {}", file.display()))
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
            "This node blocks {nid}, so rad carry won't list it. If this Grove is yours, run `rad unblock {nid}` first."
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
            "following the Grove",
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
    // Unlisting comes first and needs no node, because it is what stops a lost Grove's merges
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
            .map_err(|err| Error::msg("unfollowing the Grove", err.to_string()))?;
        println!("Unfollowed it, as rad carry followed it at `add`.");
    }
    Ok(())
}

fn list() -> Result<(), Failure> {
    let profile = profile()?;
    let config =
        config::load(&config::dir(profile.home.path())).context("reading the carrier list")?;
    if config.carriers.is_empty() {
        println!("No Groves listed. Run `rad carry add <NID>`.");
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

fn status() -> Result<(), Failure> {
    let profile = profile()?;
    let dir = config::dir(profile.home.path());
    let config = config::load(&dir).context("reading the carrier list")?;
    if node::running(&profile).is_none() {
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
        println!("No Groves listed. Run `rad carry add <NID>`.");
    }
    let Some(status) = state::read_status(&dir) else {
        println!("rad carry has not run yet. Run `rad carry service install`.");
        return Ok(());
    };
    if status.is_stale(state::now()) {
        println!(
            "rad carry is not running (last seen {}). Run `rad carry service install`.",
            state::utc(status.updated)
        );
    }
    if !status.problems.is_empty() {
        println!("Landings that went wrong, until the next clean landing in that repository:");
        for problem in &status.problems {
            println!("  {}", problem.message);
        }
    }
    let waiting: Vec<_> = status
        .merges
        .iter()
        .filter(|merge| merge.state == "waiting")
        .collect();
    match waiting.len() {
        0 => println!("No merges waiting."),
        1 => println!("1 merge waiting:"),
        count => println!("{count} merges waiting:"),
    }
    for merge in &waiting {
        let next = merge
            .next_try
            .map(|at| format!(", next try in {} min", minutes_until(at)))
            .unwrap_or_default();
        println!("  {}{next}", merge.message);
        if let Some(last_error) = &merge.last_error {
            println!("    last error: {}", last_error.replace('\n', "\n    "));
        }
    }
    for merge in status
        .merges
        .iter()
        .filter(|merge| merge.state != "waiting")
    {
        println!("  {}", merge.message);
    }
    Ok(())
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

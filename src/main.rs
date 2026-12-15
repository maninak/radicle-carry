//! `rad carry`: pushes Radicle changes a carrier node signed with this node's key.

mod carried;
mod config;
mod credits;
mod error;
mod node;
mod push;
mod rule;
mod run;
mod service;
mod state;
mod term;
mod view;

use std::env;
use std::io::{IsTerminal as _, Write as _};
use std::process::ExitCode;

use clap::{CommandFactory as _, Parser, Subcommand};
use radicle::Profile;
use radicle::node::policy::Policy;
use radicle::node::{AliasStore as _, Handle as _, NodeId};

use crate::config::Carrier;
use crate::error::{Context as _, Error};
use crate::state::Level;
use crate::term::Style;

// Set as `about`, since clap drops a doc comment's final full stop.
#[derive(Parser)]
#[command(
    name = "rad-carry",
    bin_name = "rad carry",
    version,
    about = "Auto-push carrier-signed changes to the Radicle network from your Radicle CLI's node.",
    long_about = "Auto-push carrier-signed changes to the Radicle network from your Radicle CLI's node.\n\n\
                  A carrier node, such as Grove on your phone, can sign changes with your key, \
                  but it does not move your default branch. Only a node that holds your full repository and is online can push it. \
                  rad carry runs beside the Radicle CLI's node, sees a change a carrier signed when \
                  the node fetches it, checks it, and pushes it with `git push rad`. Today the \
                  changes it pushes are patch merges.",
    after_long_help = credits::help_footer()
)]
struct Cli {
    #[command(subcommand)]
    command: Option<Command>,
}

#[derive(Subcommand)]
enum Command {
    /// Add a carrier node, so rad carry pushes the changes it signs, and follow it
    Add {
        /// The carrier node's Node ID
        nid: NodeId,
        /// What status and log call it. Defaults to the node's alias, else "node" and the last 8 characters of its Node ID
        #[arg(long, value_parser = parse_name)]
        name: Option<String>,
    },
    /// Remove a carrier node, and unfollow it unless you followed it before `add`
    Rm {
        /// The carrier node's Node ID
        nid: NodeId,
    },
    /// Show the carrier nodes you added
    List,
    /// Show whether all is well, what waits and why (the default)
    Status,
    /// Show every push and error so far, newest last
    Log,
    /// Push merges until stopped. The service runs this
    Run,
    /// Run rad carry as a systemd user service
    Service {
        #[command(subcommand)]
        action: ServiceAction,
    },
    /// Print shell completions, for a package build to save
    #[command(hide = true)]
    Completions {
        /// The shell to write completions for
        #[arg(value_enum)]
        shell: clap_complete::Shell,
    },
    /// Print the man page, for a package build to save
    #[command(hide = true)]
    Man,
}

#[derive(Subcommand)]
enum ServiceAction {
    /// Write the unit and start it, with the node if radicle-node.service runs it, else at login
    Install,
    /// Stop the unit and remove it
    Uninstall,
}

/// What `status` exits with when something in it needs the user to act.
const EXIT_NEEDS_USER: u8 = 3;

/// The longest name a carrier gets, in characters.
const NAME_LIMIT: usize = 64;

/// A refusal rad carry makes on its own, with what to read and run next.
struct Refusal {
    message: String,
    /// Lines under the message that explain it.
    notes: Vec<String>,
    /// A command that fixes it.
    command: Option<String>,
}

impl Refusal {
    fn new(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
            notes: Vec::new(),
            command: None,
        }
    }

    fn run(mut self, command: impl Into<String>) -> Self {
        self.command = Some(command.into());
        self
    }

    fn note(mut self, note: impl Into<String>) -> Self {
        self.notes.push(note.into());
        self
    }
}

/// A command's failure: rad carry's own refusal, or an error.
enum Failure {
    Refused(Refusal),
    Error(Error),
}

impl From<Error> for Failure {
    fn from(err: Error) -> Self {
        Failure::Error(err)
    }
}

/// What a package build asks the binary to print, which needs no node and no key.
enum Generated {
    Completions(clap_complete::Shell),
    Man,
}

/// Writes completions or the man page to stdout. A closed pipe is success, because `| head`
/// closes it on purpose, and the bytes are rendered first, because clap_complete panics when
/// its writer fails.
fn generated(what: &Generated) -> Result<ExitCode, Failure> {
    let mut command = Cli::command();
    let mut rendered = Vec::new();
    match what {
        Generated::Completions(shell) => {
            let name = command.get_name().to_owned();
            clap_complete::generate(*shell, &mut command, name, &mut rendered);
            if matches!(shell, clap_complete::Shell::Bash) {
                // clap_complete 4.6 spells a hyphenated binary's command names two ways, so
                // the loop picks `rad__carry__subcmd__add` and no case branch matches it, and
                // nothing after a command completes. Revisit when clap_complete fixes it.
                rendered = String::from_utf8_lossy(&rendered)
                    .replace("rad__subcmd__carry", "rad__carry")
                    .into_bytes();
            }
        }
        Generated::Man => {
            // The page is roff, which is noise on a terminal, and a capture through a pty
            // would save the refusal as the page, so the terminal is refused.
            if std::io::stdout().is_terminal() {
                return Err(refused(
                    "`rad-carry man` prints a file to save, not a page to read. To read the \
                     manual, run `man rad-carry`, or save it with `rad-carry man > rad-carry.1` \
                     and open that with `man ./rad-carry.1`",
                ));
            }
            render_man(command, &mut rendered).map_err(|error| refused(error.to_string()))?;
        }
    }
    let mut stdout = std::io::stdout();
    match stdout.write_all(&rendered).and_then(|()| stdout.flush()) {
        Err(error) if error.kind() != std::io::ErrorKind::BrokenPipe => {
            Err(refused(error.to_string()))
        }
        _ => Ok(ExitCode::SUCCESS),
    }
}

/// One page, because a package installs one. clap_mangen would list every command as a
/// `rad-carry-<command>(1)` reference to a page that is never written, so the commands are
/// written out here, with `service`'s two beneath it.
fn render_man(mut command: clap::Command, page: &mut Vec<u8>) -> std::io::Result<()> {
    command = command.subcommand_value_name("command");
    command.build();
    let man = clap_mangen::Man::new(command.clone());
    man.render_title(page)?;
    // Each section render opens with the same two-line string definition the title wrote
    let mut sections = Vec::new();
    man.render_name_section(&mut sections)?;
    man.render_synopsis_section(&mut sections)?;
    man.render_description_section(&mut sections)?;
    man.render_options_section(&mut sections)?;
    for line in String::from_utf8_lossy(&sections).lines() {
        if !line.starts_with(".ie \\n(.g .ds Aq") && !line.starts_with(".el .ds Aq") {
            page.extend_from_slice(line.as_bytes());
            page.push(b'\n');
        }
    }
    page.extend_from_slice(b".SH COMMANDS\n");
    for verb in command
        .get_subcommands()
        .filter(|verb| !verb.is_hide_set() && verb.get_name() != "help")
    {
        let nested: Vec<_> = verb
            .get_subcommands()
            .filter(|inner| inner.get_name() != "help")
            .collect();
        if nested.is_empty() {
            man_command(page, verb.get_name(), verb);
        }
        for inner in nested {
            man_command(
                page,
                &format!("{} {}", verb.get_name(), inner.get_name()),
                inner,
            );
        }
    }
    // Written here and not by clap_mangen's own section, which would title it EXTRA
    writeln!(page, ".SH SECURITY\n{}", credits::help_footer())?;
    Ok(())
}

fn man_command(page: &mut Vec<u8>, name: &str, verb: &clap::Command) {
    let about = verb
        .get_about()
        .map(ToString::to_string)
        .unwrap_or_default();
    let line = format!(".TP\n\\fB{name}\\fR\n\\&{about}\n").replace('-', "\\-");
    page.extend_from_slice(line.as_bytes());
}

fn refused(message: impl Into<String>) -> Failure {
    Failure::Refused(Refusal::new(message))
}

fn main() -> ExitCode {
    let cli = Cli::parse();
    let command = cli.command.unwrap_or(Command::Status);
    let is_run = matches!(command, Command::Run);
    let outcome = match command {
        Command::Completions { shell } => generated(&Generated::Completions(shell)),
        Command::Man => generated(&Generated::Man),
        Command::Add { nid, name } => add(nid, name).map(|()| ExitCode::SUCCESS),
        Command::Rm { nid } => rm(nid).map(|()| ExitCode::SUCCESS),
        Command::List => list().map(|()| ExitCode::SUCCESS),
        Command::Status => status(),
        Command::Log => log().map(|()| ExitCode::SUCCESS),
        Command::Run => run().map(|()| ExitCode::SUCCESS),
        Command::Service { .. } if service::is_system_unit_from_env() => Err(refused(
            "The NixOS module manages the rad carry service, so change services.radicle.carry in your configuration",
        )),
        Command::Service { action } => match action {
            ServiceAction::Install => service::install_from_env()
                .map(|installed| print_installed(&installed, is_key_unencrypted()))
                .map_err(Failure::from)
                .map(|is_needing_user| {
                    if is_needing_user {
                        ExitCode::from(EXIT_NEEDS_USER)
                    } else {
                        ExitCode::SUCCESS
                    }
                }),
            ServiceAction::Uninstall => service::uninstall_from_env()
                .map(|()| {
                    let style = Style::for_stdout_from_env();
                    println!(
                        "{} Stopped and removed the rad carry service.",
                        style.ok_mark()
                    );
                })
                .map_err(Failure::from)
                .map(|()| ExitCode::SUCCESS),
        },
    };
    match outcome {
        Ok(code) => code,
        Err(failure) => {
            // `run` is the service's own process, so it never colours.
            let style = if is_run {
                Style::PLAIN
            } else {
                Style::for_stderr_from_env()
            };
            print_failure(style, &failure);
            ExitCode::FAILURE
        }
    }
}

/// Prints a failure to stderr as a mark and a sentence, with what to run under it.
fn print_failure(style: Style, failure: &Failure) {
    let refusal = match failure {
        Failure::Refused(refusal) => refusal,
        Failure::Error(err) => &Refusal::new(format!("Failed while {err}")),
    };
    let message = term::sentence(&refusal.message);
    let mut message_lines = message.lines();
    eprintln!(
        "{} {}",
        style.fail_mark(),
        style.bold(&state::printable(message_lines.next().unwrap_or_default()))
    );
    for line in message_lines {
        eprintln!("  {}", style.dim(&state::printable(line)));
    }
    for note in &refusal.notes {
        eprintln!("  {}", style.dim(&state::printable(note)));
    }
    if let Some(command) = &refusal.command {
        eprintln!("    {}", style.command(command));
    }
}

/// Whether the key needs no agent and no passphrase, so the service can sign without either.
fn is_key_unencrypted() -> bool {
    Profile::load().is_ok_and(|profile| matches!(profile.keystore.is_encrypted(), Ok(false)))
}

/// Whether the shell that runs `rad carry` has an ssh-agent to hand on.
fn has_agent_in_shell_from_env() -> bool {
    env::var_os("SSH_AUTH_SOCK").is_some()
}

/// What `service install` prints. It returns whether the service cannot start until the user
/// gives it a key, which makes the exit code 3.
fn print_installed(installed: &service::Installed, is_key_plain: bool) -> bool {
    let style = Style::for_stdout_from_env();
    let (how, later) = match installed.node_unit {
        service::NodeUnit::Running => (
            "It starts and stops with your node.",
            "Once it can, it starts and stops with your node.",
        ),
        service::NodeUnit::EnabledStopped | service::NodeUnit::Absent => (
            "It starts at login and waits while your node is stopped.",
            "Once it can, it starts at login and waits while your node is stopped.",
        ),
    };
    let is_agent_missing = installed.has_key_source == Some(false) && !is_key_plain;
    if is_agent_missing {
        if has_agent_in_shell_from_env() {
            println!(
                "{} {}",
                style.warn_mark(),
                style.bold(
                    "rad carry is installed, but it cannot start until the service can reach your ssh-agent. To pass the agent in, run:"
                )
            );
            println!(
                "    {}",
                style.command("systemctl --user import-environment SSH_AUTH_SOCK")
            );
            println!(
                "  {}",
                style.dim(
                    "Add it to a login script too, because the user manager forgets it at logout."
                )
            );
        } else {
            println!(
                "{} {}",
                style.warn_mark(),
                style.bold(
                    "rad carry is installed, but it cannot start until it can reach your key. Start an ssh-agent that holds your key, or run:"
                )
            );
            println!("    {}", style.command("rad auth"));
        }
        println!("  {}", style.dim(later));
    } else {
        println!(
            "{} {}",
            style.ok_mark(),
            style.bold(&format!("rad carry runs as a service. {how}"))
        );
    }
    println!("  {}", style.dim(&installed.file.display().to_string()));
    match installed.node_unit {
        service::NodeUnit::Running => {}
        service::NodeUnit::EnabledStopped => println!(
            "  {}",
            style.dim(
                "radicle-node.service is enabled but not running, so rad carry is not tied to it. If radicle-node.service runs your node, install again while it runs."
            )
        ),
        service::NodeUnit::Absent => println!(
            "  {}",
            style.dim(
                "To start and stop it with your node, enable radicle-node.service and install again."
            )
        ),
    }
    is_agent_missing
}

fn profile() -> Result<Profile, Failure> {
    Profile::load().map_err(|err| {
        // Under the NixOS module `services.radicle` makes the profile, and `rad auth` would
        // make a second one
        let fix = match service::unit_from_env() {
            service::Unit::System => "sudo systemctl status radicle-node",
            _ => "rad auth",
        };
        Failure::Refused(
            Refusal::new("Cannot load your Radicle profile")
                .note(err.to_string())
                .run(fix),
        )
    })
}

fn short(nid: &NodeId) -> String {
    let nid = nid.to_string();
    nid[nid.len().saturating_sub(8)..].to_owned()
}

/// A carrier as the log names it: its name, and its Node ID's tail unless the name already
/// is `node <tail>`, the default for a carrier without an alias.
pub fn log_who(name: &str, nid: &NodeId) -> String {
    let tail = short(nid);
    if name == format!("node {tail}") {
        name.to_owned()
    } else {
        format!("{name} (node {tail})")
    }
}

/// Whether `name` can go on a line of output: not empty, no control character that could
/// move the cursor or rewrite the screen, and not longer than `NAME_LIMIT`.
fn is_name(name: &str) -> bool {
    !name.trim().is_empty()
        && !name.chars().any(char::is_control)
        && name.chars().count() <= NAME_LIMIT
}

/// The `--name` a user typed, refused when it could not be printed safely.
fn parse_name(name: &str) -> Result<String, String> {
    if is_name(name) {
        Ok(name.trim().to_owned())
    } else {
        Err(format!(
            "a name is 1 to {NAME_LIMIT} characters with no control characters"
        ))
    }
}

/// The name a carrier gets when `--name` is left out: the node's alias when it has one that
/// passes the name check, else `node` and the last 8 characters of its Node ID, which tell two
/// alias-less carriers apart in `status`. The alias comes from a peer's announcement.
fn carrier_name(alias: Option<&str>, nid: &NodeId) -> String {
    alias.filter(|alias| is_name(alias)).map_or_else(
        || format!("node {}", short(nid)),
        |alias| alias.trim().to_owned(),
    )
}

/// What a command that touches the service says when the service is not running, so the user
/// knows how to start it.
fn is_service_running(dir: &std::path::Path) -> bool {
    let status = state::read_status(dir);
    view::service_of(status.as_ref(), state::now()) == view::Service::Running
}

fn print_service_hint(style: Style, dir: &std::path::Path) {
    let status = state::read_status(dir);
    let (service, unit) = (
        view::service_of(status.as_ref(), state::now()),
        service::unit_from_env(),
    );
    let how = match service {
        view::Service::Running => return,
        view::Service::NeverRan => "rad carry is not running yet. To start it, run:",
        view::Service::Stopped { .. } => "rad carry is not running. To start it, run:",
    };
    println!("  {}", style.dim(how));
    println!(
        "    {}",
        style.command(view::service_fix(unit, false).command)
    );
}

fn add(nid: NodeId, name: Option<String>) -> Result<(), Failure> {
    let profile = profile()?;
    let dir = config::dir(profile.home.path());
    let mut config = config::load(&dir).context("reading your carriers")?;
    let name = name.unwrap_or_else(|| {
        carrier_name(
            profile
                .alias(&nid)
                .as_ref()
                .map(radicle::node::Alias::as_str),
            &nid,
        )
    });
    let style = Style::for_stdout_from_env();
    if nid == *profile.id() {
        return Err(refused(
            "That is this node's own NID, which rad carry never adds",
        ));
    }
    if let Some(added) = config.carrier(&nid) {
        println!(
            "{} {} was already added.",
            style.dot_mark(),
            style.bold(&state::printable(&added.name))
        );
        return Ok(());
    }
    let Some(mut node) = node::running(&profile) else {
        return Err(Failure::Refused(
            Refusal::new(format!(
                "Your node is not running, so rad carry cannot follow {}. Start it and run this again",
                state::printable(&name)
            ))
            .run(view::node_fix(service::unit_from_env())),
        ));
    };
    let policies = profile.policies().context("opening the policy database")?;
    if policies
        .is_blocked(&nid)
        .context("reading the follow policy")?
    {
        return Err(Failure::Refused(
            Refusal::new(format!(
                "This node blocks {nid}, so rad carry won't add it. If this carrier node is yours, unblock it first"
            ))
            .run(view::rad_command(
                service::unit_from_env(),
                &format!("unblock {nid}"),
            )),
        ));
    }
    let was_followed_before = policies
        .is_following(&nid)
        .context("reading the follow policy")?;
    drop(policies);
    // The carrier is recorded before the follow, so a follow never happens without its record
    let was_removed = config.removed.contains(&nid);
    config.removed.retain(|removed| *removed != nid);
    config.carriers.push(Carrier {
        nid,
        name: name.clone(),
        added: state::now(),
        was_followed_before,
    });
    config::save(&dir, &config).context("writing your carriers")?;
    if !was_followed_before && let Err(err) = node.follow(nid, None) {
        config.carriers.retain(|carrier| carrier.nid != nid);
        if was_removed {
            config.removed.push(nid);
        }
        config::save(&dir, &config).context("writing your carriers")?;
        return Err(Failure::Error(Error::msg(
            "following the carrier",
            err.to_string(),
        )));
    }
    state::record(
        &dir,
        Level::Info,
        &format!("Added {}", log_who(&name, &nid)),
    );
    let shown = state::printable(&name);
    // Said once, and only while it is true: a stopped service pushes nothing yet
    let outlook = if is_service_running(&dir) {
        " rad carry pushes the merges it signs from now on."
    } else {
        ""
    };
    println!(
        "{} {}{outlook}",
        style.ok_mark(),
        style.bold(&format!("Added {shown}."))
    );
    if !was_followed_before {
        println!(
            "  {}",
            style.dim(&format!(
                "Followed {nid} so your node fetches what it signs."
            ))
        );
    }
    if was_removed {
        println!(
            "  {}",
            style.dim("Merges it signed while it was removed can be pushed again.")
        );
    }
    print_service_hint(style, &dir);
    Ok(())
}

fn rm(nid: NodeId) -> Result<(), Failure> {
    let profile = profile()?;
    let dir = config::dir(profile.home.path());
    let mut config = config::load(&dir).context("reading your carriers")?;
    let Some(carrier) = config.carrier(&nid).cloned() else {
        return Err(Failure::Refused(
            Refusal::new(format!("No carrier with the node ID {nid} is added"))
                .run(view::carry_command(service::unit_from_env(), "list")),
        ));
    };
    // Removing comes first and needs no node, because it is what stops a lost carrier's merges
    config.carriers.retain(|carrier| carrier.nid != nid);
    if !config.removed.contains(&nid) {
        config.removed.push(nid);
    }
    config::save(&dir, &config).context("writing your carriers")?;
    state::record(
        &dir,
        Level::Info,
        &format!("Removed {}", log_who(&carrier.name, &nid)),
    );
    let style = Style::for_stdout_from_env();
    let shown = state::printable(&carrier.name);
    let report_removed = |style: Style| {
        println!(
            "{} {} rad carry no longer pushes merges from its node.",
            style.ok_mark(),
            style.bold(&format!("Removed {shown}."))
        );
    };
    if carrier.was_followed_before {
        report_removed(style);
        return Ok(());
    }
    // One read of the node's follow policy serves both branches. The database needs no node.
    // `rad unfollow` deletes the row whatever it holds, a Block too, so a block is left alone.
    let policy = profile
        .policies()
        .and_then(|policies| policies.follow_policy(&nid))
        .map(|found| found.map(|found| found.policy));
    let policy = match policy {
        Ok(policy) => policy,
        Err(err) => {
            // The removal is done and is what matters for a lost carrier. Never claim a
            // state that is unknown, and never unfollow blind, which could lift a block.
            report_removed(style);
            let message = format!("Could not read your node's follow policy ({err})");
            state::record(
                &dir,
                Level::Error,
                &format!("{message} for {}", short(&nid)),
            );
            println!(
                "{} {}",
                style.warn_mark(),
                style.bold(&format!(
                    "{message}. If rad carry followed it at add and you have not blocked it, unfollow it with:"
                ))
            );
            println!("    {}", style.command(&unfollow_command(&nid)));
            return Ok(());
        }
    };
    match policy {
        Some(Policy::Block) => {
            report_removed(style);
            println!("  {}", style.dim("It stays blocked, as you set."));
        }
        None => report_removed(style),
        Some(Policy::Allow) => match node::running(&profile) {
            // A node that is down leaves the unfollow to the user and is no failure. The `!`
            // only informs.
            None => {
                println!(
                    "{} {}",
                    style.warn_mark(),
                    style.bold(&format!(
                        "Removed {shown}, but your node is not running, so it stays followed. Once it runs, unfollow it with:"
                    ))
                );
                println!("    {}", style.command(&unfollow_command(&nid)));
            }
            Some(mut node) => {
                report_removed(style);
                node.unfollow(nid)
                    .map_err(|err| Error::msg("unfollowing the carrier", err.to_string()))?;
                println!(
                    "  {}",
                    style.dim(&format!(
                        "Unfollowed {nid}, as rad carry followed it at `add`."
                    ))
                );
            }
        },
    }
    Ok(())
}

/// The command that unfollows `nid`, as the user types it under the running setup.
fn unfollow_command(nid: &NodeId) -> String {
    view::rad_command(service::unit_from_env(), &format!("unfollow {nid}"))
}

fn list() -> Result<(), Failure> {
    let profile = profile()?;
    let config =
        config::load(&config::dir(profile.home.path())).context("reading your carriers")?;
    let carriers: Vec<view::AddedCarrier<'_>> = config
        .carriers
        .iter()
        .map(|carrier| view::AddedCarrier {
            name: &carrier.name,
            nid: carrier.nid.to_string(),
            added: carrier.added,
        })
        .collect();
    let unit = service::unit_from_env();
    for line in view::list(Style::for_stdout_from_env(), unit, &carriers, state::now()) {
        println!("{line}");
    }
    Ok(())
}

fn status() -> Result<ExitCode, Failure> {
    let profile = profile()?;
    let dir = config::dir(profile.home.path());
    let config = config::load(&dir).context("reading your carriers")?;
    let status = state::read_status(&dir);
    let now = state::now();
    // The service's own record carries its retry times, but it only reflects what the service
    // last judged. With none running, storage is read afresh with the service's judgement.
    let mut errors = Vec::new();
    let stored = if view::service_of(status.as_ref(), now) == view::Service::Running {
        Vec::new()
    } else {
        run::stored_merges(&profile, service::unit_from_env(), &mut errors)
    };
    let carriers: Vec<String> = config
        .carriers
        .iter()
        .map(|carrier| carrier.name.clone())
        .collect();
    let report = view::status(
        Style::for_stdout_from_env(),
        &view::StatusInput {
            status: status.as_ref(),
            now,
            stored: &stored,
            carriers: &carriers,
            unit: service::unit_from_env(),
            is_node_down: node::running(&profile).is_none(),
            has_key: profile.signer().is_ok(),
            key_problem: service::key_problem_from_env(&profile),
            errors: &errors,
        },
    );
    for line in &report.lines {
        println!("{line}");
    }
    Ok(if report.needs_user {
        ExitCode::from(EXIT_NEEDS_USER)
    } else {
        ExitCode::SUCCESS
    })
}

fn log() -> Result<(), Failure> {
    let profile = profile()?;
    let log = state::read_log(&config::dir(profile.home.path())).context("reading the log")?;
    let style = Style::for_stdout_from_env();
    for line in log.lines() {
        println!("{}", view::log_line(style, line));
    }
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
        let message = match view::key_fix(service::unit_from_env(), service::key_problem_from_env(profile)) {
            view::KeyFix::Command(_) => "There is no key to sign with. If your shell has an ssh-agent, pass it to the service with systemctl --user import-environment SSH_AUTH_SOCK. Otherwise run rad auth".to_owned(),
            view::KeyFix::Instruction(step) => format!("There is no key to sign with. {step}"),
        };
        return Err(Failure::Refused(
            Refusal::new(message).note(error.to_string()),
        ));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A finder reads `--help` or the man page before anything else, and an issue is public for
    /// good, so both must send a vulnerability somewhere else.
    #[test]
    fn help_and_the_man_page_send_a_vulnerability_away_from_the_issues() {
        let footer = credits::help_footer();
        assert!(footer.contains(credits::SECURITY), "{footer}");
        let help = Cli::command().render_long_help().to_string();
        assert!(help.contains(&footer), "{help}");
        assert!(!Cli::command().render_help().to_string().contains(&footer));
        let mut page = Vec::new();
        render_man(Cli::command(), &mut page).expect("the page renders");
        assert!(String::from_utf8_lossy(&page).contains(&footer));
    }

    #[test]
    fn a_name_with_a_control_character_or_no_text_is_refused_and_an_alias_falls_back() {
        assert_eq!(parse_name(" Pixel "), Ok("Pixel".to_owned()));
        assert!(parse_name("").is_err());
        assert!(parse_name("   ").is_err());
        assert!(parse_name("a\u{1b}[2Jb").is_err());
        assert!(parse_name("two\nlines").is_err());
        assert!(parse_name(&"x".repeat(NAME_LIMIT + 1)).is_err());
        let nid = NodeId::from(radicle::crypto::PublicKey::from([7; 32]));
        assert_eq!(carrier_name(Some("Pixel"), &nid), "Pixel");
        assert_eq!(
            carrier_name(Some("a\u{1b}]0;owned\u{7}"), &nid),
            "node EwHD9Z3L"
        );
        assert_eq!(carrier_name(Some("evil\nname"), &nid), "node EwHD9Z3L");
        assert_eq!(carrier_name(None, &nid), "node EwHD9Z3L");
    }
}

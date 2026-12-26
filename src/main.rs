//! `rad carry`: pushes Radicle changes a carrier node signed with your Radicle CLI's private key.

mod carried;
mod config;
mod copy;
mod credits;
mod error;
mod node;
mod probe;
mod push;
mod report;
mod rule;
mod run;
mod service;
mod stamp;
mod state;
mod term;
mod view;

use std::collections::{BTreeMap, BTreeSet};
use std::env;
use std::io::{IsTerminal as _, Write as _};
use std::path::{Path, PathBuf};
use std::process::ExitCode;

use clap::{CommandFactory as _, Parser, Subcommand};
use radicle::Profile;
use radicle::identity::RepoId;
use radicle::node::policy::Policy;
use radicle::node::{AliasStore as _, Handle as _, NodeId};
use radicle::storage::ReadStorage as _;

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
                  A carrier node, such as Grove on your phone or laptop, can sign changes with your Radicle CLI's private key, \
                  but it does not advance your default branch. Only a node that has your full repository and is online can push it. \
                  rad carry runs beside the Radicle CLI's node, sees a change a carrier signed once \
                  that node has fetched it, checks it, and pushes it with `git push rad`. It pushes patch merges \
                  to your default branch, and copies the issue and patch changes a carrier signed into your namespace.",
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
    /// Report a node stolen: rad carry pushes nothing that node signed, before or after, blocks it, and tells your other nodes. Works with the Radicle CLI's node stopped, and cannot be undone
    Report {
        /// The node's Node ID, or the name it was added with
        node: String,
        /// Its name, typed out, in place of the prompt when there is no terminal
        #[arg(long, value_name = "NAME")]
        confirm: Option<String>,
    },
    /// Show the nodes you added, paused and reported
    List,
    /// Show whether all is well, what waits and why (the default)
    Status {
        /// Clear the `✗` rows that say a push published a change no live node of yours chose, once you have read them. `rad carry log` keeps them
        #[arg(long)]
        clear: bool,
    },
    /// Show every push and error so far, newest last
    Log,
    /// Push merges and copy carriers' changes until stopped. The service runs this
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
    let command = cli.command.unwrap_or(Command::Status { clear: false });
    let is_run = matches!(command, Command::Run);
    let outcome = match command {
        Command::Completions { shell } => generated(&Generated::Completions(shell)),
        Command::Man => generated(&Generated::Man),
        Command::Add { nid, name } => add(nid, name).map(|()| ExitCode::SUCCESS),
        Command::Rm { nid } => rm(nid).map(|()| ExitCode::SUCCESS),
        Command::Report { node, confirm } => report(&node, confirm.as_deref()),
        Command::List => list().map(|()| ExitCode::SUCCESS),
        Command::Status { clear: false } => status(),
        Command::Status { clear: true } => clear().map(|()| ExitCode::SUCCESS),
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
            "It starts and stops with the Radicle CLI's node.",
            "Once it can, it will start and stop with the Radicle CLI's node.",
        ),
        service::NodeUnit::EnabledStopped | service::NodeUnit::Absent => (
            "It starts at login and waits while the Radicle CLI's node is stopped.",
            "Once it can, it will start at login and wait while the Radicle CLI's node is stopped.",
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
                    "rad carry is installed, but it cannot start until it can reach your Radicle CLI's private key. Start an ssh-agent that has that key, or run:"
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
                "radicle-node.service is enabled but not running, so rad carry is not tied to it. If radicle-node.service runs the Radicle CLI's node, install again while it runs."
            )
        ),
        service::NodeUnit::Absent => println!(
            "  {}",
            style.dim(
                "To start and stop it with the Radicle CLI's node, enable radicle-node.service and install again."
            )
        ),
    }
    println!(
        "  {}",
        style.dim("To stop and remove it later, run `rad carry service uninstall`.")
    );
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

/// The `--name` argument of an `add` command printed for `name` to paste, a `<name>` placeholder
/// unless every character of `name` reads as plain text inside single quotes in any shell, since
/// a user may paste it into fish, which quotes differently, and a name may contain bidi
/// controls.
fn name_arg(name: &str) -> String {
    let is_plain = !name.is_empty()
        && name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, ' ' | '.' | '_' | '@' | '-'));
    if is_plain {
        format!(" --name='{name}'")
    } else {
        " --name <name>".to_owned()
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

/// Where `RAD_HOME` points, else `~/.radicle`, read without loading the profile, because
/// `rm`, `report`, `list` and `status` must run where no profile loads: with the key locked, or
/// on a NixOS host, whose `/var/lib/radicle` lacks the profile's config and public key.
fn rad_home_from_env() -> Result<PathBuf, Failure> {
    if let Some(home) = env::var_os("RAD_HOME") {
        return Ok(PathBuf::from(home));
    }
    // As radicle finds it, which reads USERPROFILE on Windows only
    env::var_os("HOME")
        .or_else(|| env::var_os("USERPROFILE").filter(|_| cfg!(windows)))
        .map(|home| PathBuf::from(home).join(".radicle"))
        .ok_or_else(|| {
            refused("Neither RAD_HOME nor HOME is set, so rad carry cannot find its files")
        })
}

/// The profile when it loads. A verb that can do without it says what it skipped, with the
/// reason, rather than refusing.
fn try_profile() -> Result<Profile, String> {
    // Loading makes radicle's directories in a home that lacks them, so a home with no profile
    // is left as it is
    let home = rad_home_from_env().map_err(|_| "neither RAD_HOME nor HOME is set".to_owned())?;
    if !home.join("config.json").exists() {
        return Err(format!("no Radicle profile at {}", home.display()));
    }
    Profile::load().map_err(|err| err.to_string())
}

/// Takes `carry/lock`, so no push starts while this command changes standing. Returns the
/// line of a push that was under way, for the command to print once it is done.
fn take_lock(dir: &Path) -> Result<(config::Lock, Option<String>), Failure> {
    let style = Style::for_stderr_from_env();
    let took = config::lock(dir, || {
        eprintln!(
            "{} Waiting for a push or another rad carry command to finish...",
            style.dot_mark()
        );
    })
    .context("taking rad carry's lock")?;
    Ok(match took {
        config::Took::Free(lock) => (lock, None),
        config::Took::AfterPush(lock, line) => (lock, Some(line)),
    })
}

fn print_after_push(style: Style, line: Option<&str>) {
    if let Some(line) = line {
        println!(
            "  {}",
            style.dim(&term::sentence(&format!(
                "A push was under way and finished first: {}",
                state::printable(line)
            )))
        );
    }
}

/// Fetches every watched repo before `add` takes a node back, so a Merge it signed while
/// paused or removed that a seed has and this node did not fetch yet is set aside too. One
/// that cannot be fetched refuses the `add`, because that Merge would push once it arrived.
fn fetch_every_repo(profile: &Profile, name: &str) -> Result<(), Failure> {
    let shown = state::printable(name);
    let Some(mut node) = node::running(profile) else {
        return Err(Failure::Refused(
            Refusal::new(format!(
                "rad carry can't fetch what {shown} signed, and so won't add {shown} again yet, because the Radicle CLI's node is not running. Start it and run this again"
            ))
            .run(view::node_fix(service::unit_from_env())),
        ));
    };
    let user = *profile.id();
    for rid in run::repos(profile.storage.path())? {
        match run::is_watched(profile, rid, &user) {
            Ok(true) => {}
            Ok(false) => continue,
            Err(reason) => {
                return Err(Failure::Refused(Refusal::new(format!(
                    "Couldn't read {rid} ({}), so rad carry won't add {shown} again yet: a merge {shown} signed in the meantime could be in that repository",
                    run::unreadable(profile, rid, &reason)
                ))));
            }
        }
        let unit = service::unit_from_env();
        let fetch = || Some(view::rad_command(unit, &format!("sync --fetch {rid}")));
        let (reason, fix) = match node::fetch(
            &mut node,
            profile,
            rid,
            &mut node::Refusals::default(),
        ) {
            Ok(node::Fetched::Reached) => continue,
            // That Merge may sit only at a preferred seed, which no plain fetch reaches
            Ok(node::Fetched::Missed { seeds }) => {
                return Err(Failure::Refused(Refusal::new(format!(
                    "Your preferred {} for {rid} not read ({}), and a merge {shown} signed in the meantime may sit only there, so rad carry won't add {shown} again yet. Run this again once {} answers. A preferred seed that turns the fetch away does not count as answering here, so if one no longer seeds this repository, take it out of preferredSeeds in {} for now. That drops it as a preferred seed in every repository, for rad carry, `git push rad` and `rad sync` and for the Radicle CLI's node once it restarts, so put it back once this is done",
                    if seeds.len() == 1 {
                        "seed was"
                    } else {
                        "seeds were"
                    },
                    run::seed_whys(&seeds),
                    if seeds.len() == 1 { "it" } else { "each" },
                    run::preferred_config(unit),
                ))));
            }
            // The node it takes back could have put one on a seed this node never heard of.
            // Its reason names both ways out, since a plain fetch asks no seed
            Ok(node::Fetched::Unpublished { dropped }) => {
                (run::no_seed_known(unit, rid, &dropped), None)
            }
            Ok(node::Fetched::NoNode { asked: 0, .. }) => {
                ("no connected node seeds it".to_owned(), fetch())
            }
            Ok(node::Fetched::NoNode { last_error, .. }) => (
                last_error.unwrap_or_else(|| "no node that seeds it answered".to_owned()),
                fetch(),
            ),
            Err(error) => (error.to_string(), fetch()),
        };
        let refusal = Refusal::new(format!(
            "Couldn't fetch {rid} ({reason}), so rad carry won't add {shown} again yet: a merge {shown} signed in the meantime could arrive later and be pushed. Fetch the repository and run this again"
        ));
        return Err(Failure::Refused(match fix {
            Some(command) => refusal.run(command),
            None => refusal,
        }));
    }
    Ok(())
}

/// Every Merge `nid` stamped that storage has now, of a commit your default branch lacks,
/// for `add` to set aside when it lifts a pause or takes back a removed node, each with
/// whether its patch may still be open. One on an archived or merged patch is set aside too,
/// since that patch can be opened again, while one your branch has leaves nothing to push. A
/// repo that cannot be read refuses the `add`, because a Merge left out would be pushed.
fn stamped_merges(
    profile: &Profile,
    nid: &NodeId,
) -> Result<Vec<(RepoId, carried::Carried, bool)>, Failure> {
    let user = *profile.id();
    let dir = config::dir(profile.home.path());
    let mut found = Vec::new();
    for rid in run::repos(profile.storage.path())? {
        let repo = profile
            .storage
            .repository(rid)
            .map_err(|err| Error::msg(format!("opening {rid}"), err.to_string()))?;
        let mut errors = Vec::new();
        let merges = carried::find_all(&repo, &user, &Default::default(), &mut errors)
            .map_err(|err| Error::msg(format!("reading the merges in {rid}"), err.to_string()))?;
        if let Some(error) = errors.first() {
            return Err(Failure::Error(Error::msg(
                format!("reading the merges in {rid}"),
                error.clone(),
            )));
        }
        for merge in merges
            .into_iter()
            .filter(|merge| merge.node() == Some(*nid))
        {
            if carried::is_on_default_branch(&repo, &user, merge.commit) {
                continue;
            }
            let mut notes = Vec::new();
            let may_be_open = carried::may_be_open(&repo, &merge, &mut notes);
            found.push((rid, merge, may_be_open));
            for note in notes {
                state::record(&dir, Level::Error, &format!("{rid}: {note}"));
            }
        }
    }
    Ok(found)
}

/// Every report in storage that names `nid`, which `add` answers so none of them pauses
/// it again.
fn reports_naming(profile: &Profile, nid: &NodeId) -> Result<Vec<report::Report>, Failure> {
    let mut reports = Vec::new();
    for rid in run::repos(profile.storage.path())? {
        let read = run::read_repo_reports(profile, rid)
            .map_err(|err| Error::msg(format!("reading the reports in {rid}"), err))?;
        reports.extend(
            read.reports
                .into_iter()
                .filter(|report| report.node == *nid),
        );
    }
    Ok(reports)
}

/// How a message names a reported node at its start: its name, or `Node <NID>` when it had none.
fn reported_who(reported: &config::Reported) -> String {
    if reported.name == reported.nid.to_string() {
        format!("Node {}", reported.nid)
    } else {
        state::printable(&reported.name)
    }
}

fn add(nid: NodeId, name: Option<String>) -> Result<(), Failure> {
    let profile = profile()?;
    let dir = config::dir(profile.home.path());
    let style = Style::for_stdout_from_env();
    if nid == *profile.id() {
        return Err(refused(
            "That is the Node ID of the Radicle CLI's node, which rad carry never adds",
        ));
    }
    let (_lock, after_push) = take_lock(&dir)?;
    let mut config = config::load(&dir).context("reading your carriers")?;
    if let Some(reported) = config.reported(&nid) {
        return Err(refused(format!(
            "{} was reported stolen, and a report is final. Reset that node and add its new Node ID",
            reported_who(reported)
        )));
    }
    // The report is still in storage when a restored home lost the config that named it. A
    // storage this cannot read stops every push, so the error shows there
    if reports_naming(&profile, &nid)
        .is_ok_and(|reports| reports.iter().any(|report| report.is_final))
    {
        return Err(refused(format!(
            "Node {nid} was reported stolen, and a report is final. Reset that node and add its new Node ID"
        )));
    }
    let paused = config.paused(&nid).cloned();
    let name = name
        .or_else(|| config.carrier(&nid).map(|carrier| carrier.name.clone()))
        .or_else(|| paused.as_ref().and_then(|paused| paused.name.clone()))
        .unwrap_or_else(|| {
            carrier_name(
                profile
                    .alias(&nid)
                    .as_ref()
                    .map(radicle::node::Alias::as_str),
                &nid,
            )
        });
    let is_added = config.carrier(&nid).is_some();
    if is_added && paused.is_none() {
        println!(
            "{} {} was already added.",
            style.dot_mark(),
            style.bold(&state::printable(&name))
        );
        return Ok(());
    }
    let was_removed = config.removed.contains(&nid);
    // A lift or a return sets aside every Merge the node stamped until now, because the user
    // does not know what it signed while it was paused or removed. Only merging again
    // from another node pushes.
    let set_aside = if paused.is_some() || was_removed {
        fetch_every_repo(&profile, &name)?;
        stamped_merges(&profile, &nid)?
    } else {
        Vec::new()
    };
    let answered = if paused.is_some() {
        reports_naming(&profile, &nid)?
    } else {
        Vec::new()
    };
    let mut node = None;
    let mut was_followed_before = false;
    if !is_added {
        let Some(running) = node::running(&profile) else {
            return Err(Failure::Refused(
                Refusal::new(format!(
                    "rad carry can't follow {}, because the Radicle CLI's node is not running. Start it and run this again",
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
                    "The Radicle CLI's node blocks {nid}, so rad carry won't add it. If that carrier is yours, unblock it first"
                ))
                .run(view::rad_command(
                    service::unit_from_env(),
                    &format!("unblock {nid}"),
                )),
            ));
        }
        was_followed_before = policies
            .is_following(&nid)
            .context("reading the follow policy")?;
        node = Some(running);
    }
    let before = config.clone();
    run::answer(&mut config, &nid, &answered);
    for (rid, merge, _) in &set_aside {
        let key = merge.key(*rid);
        if !config.refused.contains(&key) {
            config.refused.push(key);
        }
    }
    config.removed.retain(|removed| *removed != nid);
    config.pending.retain(|pending| pending.nid != nid);
    if !is_added {
        // The carrier is recorded before the follow, so a follow never happens without its record
        config.carriers.push(Carrier {
            nid,
            name: name.clone(),
            added: state::now(),
            was_followed_before,
            other: Default::default(),
        });
    }
    config::save(&dir, &config).context("writing your carriers")?;
    if let Some(mut node) = node
        && !was_followed_before
        && let Err(err) = node.follow(nid, None)
    {
        config::save(&dir, &before).context("writing your carriers")?;
        return Err(Failure::Error(Error::msg(
            "following the carrier",
            err.to_string(),
        )));
    }
    let shown = state::printable(&name);
    let verb = if is_added { "Let" } else { "Added" };
    state::record(
        &dir,
        Level::Info,
        &format!(
            "{verb} {}{}",
            log_who(&name, &nid),
            if paused.is_some() {
                " push again after a pause"
            } else {
                ""
            }
        ),
    );
    // A stopped rad carry pushes and copies nothing yet, so it says when this starts. The copy
    // takes what the node signed before today too, so it is said either way
    let when = if is_service_running(&dir) {
        "From now on, rad carry"
    } else {
        "Once rad carry runs, it"
    };
    let outlook = format!(
        " {when} will push the merges {shown} signs and copy into your namespace its issue and patch changes, those it signed before now included."
    );
    let head = if is_added {
        format!("{shown} is no longer paused.")
    } else {
        format!("Added {shown}.")
    };
    println!("{} {}{outlook}", style.ok_mark(), style.bold(&head));
    if !is_added && !was_followed_before {
        println!(
            "  {}",
            style.dim(&format!(
                "Followed {nid} so the Radicle CLI's node will fetch what {shown} signs."
            ))
        );
    }
    if !set_aside.is_empty() {
        println!(
            "  {}",
            style.dim(&format!(
                "Set aside {} {shown} made before now, so rad carry will never push {}:",
                plural(
                    set_aside.len(),
                    "a merge",
                    &format!("{} merges", set_aside.len())
                ),
                plural(set_aside.len(), "it", "them"),
            ))
        );
        // Only the ones that can be pushed now are listed, as a node paused for long may have
        // merged on many patches since archived
        let mut closed = 0;
        for (rid, merge, may_be_open) in &set_aside {
            if !may_be_open {
                closed += 1;
                continue;
            }
            let repo = run::repo_name(&profile, *rid).unwrap_or_else(|| rid.to_string());
            println!(
                "    {}",
                style.dim(&format!("{repo}  patch {}", &merge.patch.to_string()[..7]))
            );
        }
        if closed > 0 {
            println!(
                "    {}",
                style.dim(&format!(
                    "{closed} on patches closed now, in case one opens again"
                ))
            );
        }
    }
    if !is_added {
        println!(
            "  {}",
            style.dim(&format!(
                "To undo, run `{}`.",
                view::carry_command(service::unit_from_env(), &format!("rm {nid}"))
            ))
        );
    }
    print_after_push(style, after_push.as_deref());
    print_service_hint(style, &dir);
    Ok(())
}

fn plural<'a>(count: usize, one: &'a str, many: &'a str) -> &'a str {
    if count == 1 { one } else { many }
}

fn rm(nid: NodeId) -> Result<(), Failure> {
    let dir = config::dir(&rad_home_from_env()?);
    let (_lock, after_push) = take_lock(&dir)?;
    let mut config = config::load(&dir).context("reading your carriers")?;
    let Some(carrier) = config.carrier(&nid).cloned() else {
        return Err(Failure::Refused(
            Refusal::new(format!("No carrier with the Node ID {nid} is added"))
                .run(view::carry_command(service::unit_from_env(), "list")),
        ));
    };
    // Removing comes first and needs no node and no profile, because it is what stops a
    // node's merges
    config.carriers.retain(|carrier| carrier.nid != nid);
    config.paused.retain(|paused| paused.nid != nid);
    if !config.removed.contains(&nid) {
        config.removed.push(nid);
    }
    let unfollow = config::Pending {
        act: config::Act::Unfollow,
        nid,
        rid: None,
    };
    if !carrier.was_followed_before && !config.pending.contains(&unfollow) {
        config.pending.push(unfollow.clone());
    }
    config::save(&dir, &config).context("writing your carriers")?;
    state::record(
        &dir,
        Level::Info,
        &format!("Removed {}", log_who(&carrier.name, &nid)),
    );
    let style = Style::for_stdout_from_env();
    let shown = state::printable(&carrier.name);
    println!(
        "{} {} rad carry no longer pushes merges made on that node.",
        style.ok_mark(),
        style.bold(&format!("Removed {shown}."))
    );
    println!(
        "  {}",
        style.dim(&format!(
            "To add it back later, run `{}`. The issue and patch changes it signs meanwhile would then be copied into your namespace.",
            view::carry_command(
                service::unit_from_env(),
                &format!("add {nid}{}", name_arg(&carrier.name))
            )
        ))
    );
    if !carrier.was_followed_before {
        match unfollow_now(&nid) {
            Ok(line) => {
                config.pending.retain(|pending| *pending != unfollow);
                config::save(&dir, &config).context("writing your carriers")?;
                println!("  {}", style.dim(&line));
            }
            Err(why) => {
                state::record(
                    &dir,
                    Level::Info,
                    &format!("Queued the unfollow of node {nid}: {why}"),
                );
                println!(
                    "{} {}",
                    style.dot_mark(),
                    style.bold(
                        "Queued to run when the Radicle CLI's node starts, before rad carry pushes anything."
                    )
                );
                println!("  {}", style.dim(&format!("Unfollow {nid} ({why}).")));
            }
        }
    }
    print_after_push(style, after_push.as_deref());
    Ok(())
}

/// Unfollows `nid` through the running node, unless the user blocked it, since `rad unfollow`
/// deletes the row whatever it says, a block too. The error says why it could not run now.
fn unfollow_now(nid: &NodeId) -> Result<String, String> {
    let profile = try_profile().map_err(|err| format!("the profile does not load: {err}"))?;
    let policy = profile
        .policies()
        .and_then(|policies| policies.follow_policy(nid))
        .map_err(|err| format!("the follow policy cannot be read: {err}"))?
        .map(|found| found.policy);
    match policy {
        Some(Policy::Block) => Ok("It stays blocked, as you set.".to_owned()),
        None => Ok("The Radicle CLI's node does not follow it.".to_owned()),
        Some(Policy::Allow) => {
            let mut node =
                node::running(&profile).ok_or("the Radicle CLI's node is not running")?;
            node.unfollow(*nid).map_err(|err| err.to_string())?;
            Ok(format!(
                "Unfollowed {nid}, as rad carry followed it at `add`."
            ))
        }
    }
}

/// The node `report` names: a Node ID, or the name of a node added, paused or reported.
fn report_target(config: &config::Config, node: &str) -> Result<(NodeId, String), Failure> {
    let unit = service::unit_from_env();
    if let Ok(nid) = node.parse::<NodeId>() {
        let name = config
            .name_of(&nid)
            .map_or_else(|| format!("node {}", short(&nid)), str::to_owned);
        return Ok((nid, name));
    }
    let named: Vec<NodeId> = config
        .carriers
        .iter()
        .filter(|carrier| carrier.name == node)
        .map(|carrier| carrier.nid)
        .chain(
            config
                .paused
                .iter()
                .filter(|paused| paused.name.as_deref() == Some(node))
                .map(|paused| paused.nid),
        )
        .collect();
    match named.as_slice() {
        [nid] => Ok((*nid, node.to_owned())),
        [] => Err(Failure::Refused(
            Refusal::new(format!(
                "No node named {} is added, so give its Node ID",
                state::printable(node)
            ))
            .run(view::carry_command(unit, "report <NID>")),
        )),
        _ => Err(Failure::Refused(
            Refusal::new(format!(
                "More than one node is named {}, so give its Node ID",
                state::printable(node)
            ))
            .run(view::carry_command(unit, "list")),
        )),
    }
}

/// One line for each reason, after the repos it is true of, as one cause often stops many.
fn by_reason(failed: Vec<(RepoId, String)>) -> Vec<String> {
    let mut reasons: BTreeMap<String, Vec<String>> = BTreeMap::new();
    for (rid, reason) in failed {
        reasons.entry(reason).or_default().push(rid.to_string());
    }
    reasons
        .into_iter()
        .map(|(reason, rids)| format!("{}: {}", rids.join(", "), term::sentence(&reason)))
        .collect()
}

/// The repos where the user is a delegate that have no final report of `nid`, as after a
/// restored backup or in a repo made since. One that cannot be read is left out, as the start
/// sweep names it.
fn lacking_report(profile: &Profile, nid: &NodeId) -> Vec<RepoId> {
    let (delegate, _) = run::delegate_repos(profile).unwrap_or_default();
    delegate
        .into_iter()
        .filter(|rid| {
            run::read_repo_reports(profile, *rid).is_ok_and(|read| {
                !read
                    .reports
                    .iter()
                    .any(|report| report.is_final && report.node == *nid)
            })
        })
        .collect()
}

/// In how many repos of those that have the report of `reported` a seed has it, and in how
/// many none is known to, with who `node::takers` says that is. A repo among `lacking`, gone
/// from storage or no longer seeded counts in neither, as this node offers it to none, and one
/// that cannot be read as not known.
fn report_reach(
    profile: &Profile,
    config: &config::Config,
    reported: &config::Reported,
    lacking: &[String],
) -> (usize, usize, &'static str) {
    let (taken, untaken): (Vec<RepoId>, Vec<RepoId>) = reported
        .published
        .iter()
        .filter(|rid| !lacking.contains(rid))
        .filter_map(|rid| rid.parse::<RepoId>().ok())
        .filter(|rid| profile.storage.contains(rid).unwrap_or(true))
        .filter(|rid| !matches!(node::seeding(profile, rid), Ok(node::Seeding::NotSeeded)))
        .partition(|rid| {
            node::is_report_taken(profile, config, *rid, &reported.nid).unwrap_or(false)
        });
    let count = untaken.len();
    let takers = node::takers(profile, config, untaken);
    (taken.len(), count, takers)
}

/// Why each queued publish of a report waits though the node runs, asked now.
fn unpublished(profile: &Profile, config: &config::Config) -> Vec<(RepoId, String)> {
    let rids: BTreeSet<RepoId> = config
        .pending
        .iter()
        .filter(|pending| pending.act == config::Act::Publish)
        .filter_map(|pending| pending.rid.as_deref()?.parse().ok())
        .collect();
    rids.into_iter()
        .filter_map(|rid| {
            let refusal = node::refuse_report(profile, config, rid, None).err()?;
            Some((rid, refusal.to_string()))
        })
        .collect()
}

/// Whether a report that waits in a repo for `reason` needs nothing from the user. That a repo has
/// no other node is no worry only once the report `reached` another repo, else no node of the
/// user's has heard of it, as after a restore without `node.db` with the seed down.
fn is_quiet(reason: &str, reached: usize) -> bool {
    reason == node::NO_OTHER_NODE && reached > 0
}

/// Asks the user to type `name`, or takes `--confirm`. A report cannot be undone, so nothing
/// changes until the name matches exactly. A name that does not print as itself cannot be typed
/// from what is shown, so then it asks for the Node ID.
fn confirm_report(name: &str, nid: &NodeId, confirm: Option<&str>) -> Result<(), Failure> {
    let expected = if state::printable(name) == name {
        name.to_owned()
    } else {
        nid.to_human()
    };
    let shown = expected.as_str();
    let typed = match confirm {
        Some(typed) => typed.to_owned(),
        None if std::io::stdin().is_terminal() => {
            let style = Style::for_stderr_from_env();
            eprint!(
                "{} ",
                style.bold(&format!(
                    "Type {shown} to report it stolen. A report cannot be undone."
                ))
            );
            let _ = std::io::stderr().flush();
            let mut line = String::new();
            std::io::stdin()
                .read_line(&mut line)
                .context("reading the name you typed")?;
            line.trim_end_matches(['\n', '\r']).to_owned()
        }
        None => {
            return Err(refused(format!(
                "A report cannot be undone, so it needs the node's name typed. Run it at a terminal, or pass --confirm '{shown}'"
            )));
        }
    };
    if typed == expected {
        Ok(())
    } else {
        Err(refused(format!("That isn't {shown}. Nothing changed")))
    }
}

fn report(node: &str, confirm: Option<&str>) -> Result<ExitCode, Failure> {
    let dir = config::dir(&rad_home_from_env()?);
    let style = Style::for_stdout_from_env();
    let profile = try_profile();
    let config = config::load(&dir).context("reading your carriers")?;
    let (nid, name) = report_target(&config, node)?;
    // Of a node already reported, the repos its report is still to go to
    let mut lacking = None;
    if let Some(reported) = config.reported(&nid) {
        let repos = match &profile {
            Ok(profile) => lacking_report(profile, &nid),
            Err(_) => Vec::new(),
        };
        if repos.is_empty() {
            println!(
                "{} {} was already reported stolen.",
                style.dot_mark(),
                style.bold(&reported_who(reported))
            );
            let shown = state::printable(&reported.name);
            let queued: Vec<&config::Pending> = config
                .pending
                .iter()
                .filter(|pending| pending.nid == nid)
                .collect();
            let (mut quiet, mut untaken, mut takers) = (0, 0, "");
            if let Ok(profile) = &profile {
                let reach = report_reach(profile, &config, reported, &[]);
                (untaken, takers) = (reach.1, reach.2);
                quiet = unpublished(profile, &config)
                    .iter()
                    .filter(|(rid, reason)| {
                        let rid = Some(rid.to_string());
                        is_quiet(reason, reach.0) && queued.iter().any(|entry| entry.rid == rid)
                    })
                    .count();
            }
            if !queued.is_empty() {
                println!(
                    "  {}",
                    style.dim("Part of that report is still queued. `rad carry status` says what it waits for.")
                );
            }
            if untaken > 0 {
                println!("  {}", style.dim(&view::untaken_report(untaken, takers)));
            }
            let is_allowed = print_allowing(style, &nid, &shown);
            return Ok(if is_allowed || queued.len() > quiet || untaken > 0 {
                ExitCode::from(EXIT_NEEDS_USER)
            } else {
                ExitCode::SUCCESS
            });
        }
        lacking = Some(repos);
    }
    if let Ok(profile) = &profile
        && nid == *profile.id()
    {
        return Err(refused(
            "That is the Node ID of the Radicle CLI's node, which rad carry never reports",
        ));
    }
    if lacking.is_none() {
        confirm_report(&name, &nid, confirm)?;
    }

    let (_lock, after_push) = take_lock(&dir)?;
    let mut config = config::load(&dir).context("reading your carriers")?;
    let id = report::new_id().context("making the report's id")?;
    config.carriers.retain(|carrier| carrier.nid != nid);
    // Its own reports are void, so a node it paused counts again
    config
        .paused
        .retain(|paused| paused.nid != nid && paused.by != nid);
    config.pending.retain(|pending| pending.nid != nid);
    config.pending.push(config::Pending {
        act: config::Act::Block,
        nid,
        rid: None,
    });
    config.pending.push(config::Pending {
        act: config::Act::Publish,
        nid,
        rid: None,
    });
    // The same report again where it is already made, so every repo has the same commit
    let reported = match config.reported.iter_mut().find(|entry| entry.nid == nid) {
        Some(reported) => {
            let lacking = lacking.as_deref().unwrap_or_default();
            reported
                .published
                .retain(|rid| !lacking.iter().any(|lacks| lacks.to_string() == *rid));
            reported.clone()
        }
        None => {
            let reported = config::Reported {
                nid,
                name: name.clone(),
                at: state::now(),
                id,
                published: Vec::new(),
            };
            config.reported.push(reported.clone());
            reported
        }
    };
    config::save(&dir, &config).context("writing your carriers")?;
    if lacking.is_none() {
        state::record(
            &dir,
            Level::Info,
            &format!("Reported {} stolen", log_who(&name, &nid)),
        );
    }
    let shown = state::printable(&name);

    // The parts that need the profile and the node run now when they can, else stay queued
    let mut queued = Vec::new();
    let mut is_needing_user = false;
    // Set when the repos to publish the report in could not be listed
    let mut is_unlisted = false;
    // Set when the node ran, so what is still queued was tried and failed
    let mut is_node_running = false;
    let mut has_unpublished = false;
    // Set when a repo waits as `is_quiet` says, all such being one line of `queued`
    let mut has_alone = false;
    // Set when the report is not known to be out from a repo it is written in
    let mut is_untaken = false;
    let mut lines = Vec::new();
    match &profile {
        Err(err) => {
            state::record(
                &dir,
                Level::Info,
                &format!(
                    "Queued the block and the report of node {nid}: the profile does not load: {err}"
                ),
            );
            queued.push(format!("Block {nid}."));
            queued.push(
                "Publish the report in every repository where you are a delegate.".to_owned(),
            );
        }
        Ok(profile) => {
            // A repo that could not be told keeps the publish that names no repo queued, and
            // the service spreads it once every repo can be told
            let (mut delegate, unknown) = match run::delegate_repos(profile) {
                Ok(found) => found,
                Err(error) => (Vec::new(), vec![error.to_string()]),
            };
            if let Some(lacking) = &lacking {
                delegate.retain(|rid| lacking.contains(rid));
            }
            for reason in &unknown {
                state::record(
                    &dir,
                    Level::Error,
                    &format!("The report of node {nid} stays queued: {reason}"),
                );
                queued.push(format!(
                    "Publish the report wherever else you are a delegate, once rad carry can read every repository the Radicle CLI's node seeds ({reason})."
                ));
            }
            is_unlisted = !unknown.is_empty();
            match node::running(profile) {
                None => {
                    queued.push(format!("Block {nid}."));
                    if !delegate.is_empty() {
                        queued.push(format!(
                            "Publish the report in {} {}.",
                            delegate.len(),
                            plural(delegate.len(), "repository", "repositories")
                        ));
                    }
                }
                Some(mut running) => {
                    is_node_running = true;
                    match running.block(nid) {
                        Ok(_) => {
                            config.pending.retain(|pending| {
                                !(pending.nid == nid && pending.act == config::Act::Block)
                            });
                            lines.push(format!("Blocked {nid}."));
                        }
                        Err(err) => {
                            state::record(
                                &dir,
                                Level::Error,
                                &format!("Couldn't block node {nid}, so it stays queued: {err}"),
                            );
                            queued.push(format!("Block {nid} ({err})."));
                        }
                    }
                    let mut failed = Vec::new();
                    let mut refusals = node::Refusals::default();
                    if !delegate.is_empty() {
                        eprintln!("Asking your seeds whether they have newer work of yours.");
                    }
                    for rid in &delegate {
                        match report::publish_report(
                            profile,
                            &dir,
                            *rid,
                            &config,
                            &reported,
                            &mut refusals,
                        ) {
                            Ok(()) => {
                                if let Some(entry) =
                                    config.reported.iter_mut().find(|entry| entry.nid == nid)
                                {
                                    entry.published.push(rid.to_string());
                                }
                            }
                            Err(err) => {
                                let (level, line) = if err.is_wait {
                                    (
                                        Level::Info,
                                        format!(
                                            "{rid}: the report of node {nid} is not published yet, {err}"
                                        ),
                                    )
                                } else {
                                    (
                                        Level::Error,
                                        format!(
                                            "{rid}: couldn't publish the report of node {nid}, so it stays queued: {err}"
                                        ),
                                    )
                                };
                                state::record(&dir, level, &line);
                                failed.push((*rid, err.to_string()));
                            }
                        }
                    }
                    if !is_unlisted {
                        config.pending.retain(|pending| {
                            !(pending.nid == nid && pending.act == config::Act::Publish)
                        });
                    }
                    config
                        .pending
                        .extend(failed.iter().map(|(rid, _)| config::Pending {
                            act: config::Act::Publish,
                            nid,
                            rid: Some(rid.to_string()),
                        }));
                    let (reached, untaken, takers) =
                        config.reported(&nid).map_or((0, 0, ""), |reported| {
                            report_reach(profile, &config, reported, &[])
                        });
                    if reached > 0 {
                        lines.push(format!(
                            "Published the report in {reached} {}, so your other nodes that have {} will stop using {shown}.",
                            plural(reached, "repository", "repositories"),
                            plural(reached, "it", "them")
                        ));
                    }
                    if untaken > 0 {
                        lines.push(view::untaken_report(untaken, takers));
                    }
                    let is_alone = |(_, reason): &(RepoId, String)| is_quiet(reason, reached);
                    has_alone = failed.iter().any(is_alone);
                    has_unpublished = untaken > 0 || !failed.iter().all(is_alone);
                    is_untaken = untaken > 0;
                    queued.extend(
                        by_reason(failed)
                            .into_iter()
                            .map(|line| format!("Publish the report in {line}")),
                    );
                }
            }
            if !is_unlisted && delegate.is_empty() {
                config
                    .pending
                    .retain(|pending| !(pending.nid == nid && pending.act == config::Act::Publish));
                is_needing_user = true;
            }
            config::save(&dir, &config).context("writing your carriers")?;
        }
    }

    if is_unlisted {
        is_needing_user = true;
        println!(
            "{} {}",
            style.warn_mark(),
            style.bold(&format!("Reported {shown} stolen here. rad carry couldn't read which repositories to publish the report in, so it may not reach all your other nodes yet."))
        );
    } else if is_needing_user {
        println!(
            "{} {}",
            style.warn_mark(),
            style.bold(&format!("Reported {shown} stolen here. You are a delegate of no repository the Radicle CLI's node seeds, so the report reached no other node. Report {shown} on each of your other nodes too."))
        );
    } else if has_unpublished {
        println!(
            "{} {}",
            style.warn_mark(),
            style.bold(&format!("Reported {shown} stolen here, and rad carry will push nothing {shown} signed, before or after today. The report is not published everywhere yet, so your other nodes may still use {shown}."))
        );
    } else {
        println!(
            "{} {}",
            style.ok_mark(),
            style.bold(&format!(
                "Reported {shown} stolen. rad carry will push nothing {shown} signed, before or after today."
            ))
        );
    }
    for line in &lines {
        println!("  {}", style.dim(line));
    }
    is_needing_user |= is_untaken;
    if !queued.is_empty() {
        is_needing_user |= is_node_running && queued.len() > usize::from(has_alone);
        println!(
            "{} {}",
            style.dot_mark(),
            style.bold(if is_unlisted {
                "Queued:"
            } else {
                view::queued_head(is_node_running)
            })
        );
        for line in &queued {
            println!("  {}", style.dim(line));
        }
    }
    if let Ok(profile) = &profile {
        let signed = signed_by(profile, &nid);
        if !signed.is_empty() {
            is_needing_user = true;
            println!(
                "{} {}",
                style.warn_mark(),
                style.bold(&format!("Signed by {shown} and not merged:"))
            );
            for (repo, revisions) in &signed {
                for revision in revisions {
                    println!("    {}  {}", style.bold(repo), revision);
                }
            }
            println!(
                "  {}",
                style.dim("Don't merge these at this computer unless you recognize them.")
            );
        }
        let changed = signed_as_you(profile, &nid);
        if !changed.is_empty() {
            is_needing_user = true;
            println!(
                "{} {}",
                style.warn_mark(),
                style.bold(&format!(
                    "{shown} signed changes as you to these, which your namespace lacks:"
                ))
            );
            for (repo, objects) in &changed {
                for object in objects {
                    println!("    {}  {}", style.bold(repo), object);
                }
            }
            println!(
                "  {}",
                style.dim(&format!("A change to one of these from the Radicle CLI would publish them as yours. rad carry does not copy them, and `rad carry status` lists them. See {}", copy::KEPT_OUT_URL))
            );
        }
    }
    if print_allowing(style, &nid, &shown) {
        is_needing_user = true;
    }
    print_after_push(style, after_push.as_deref());
    Ok(if is_needing_user {
        ExitCode::from(EXIT_NEEDS_USER)
    } else {
        ExitCode::SUCCESS
    })
}

/// A private repository whose identity lets a node read it, with how many delegates must
/// accept a change to that identity, or one whose identity cannot be read.
#[derive(Debug, PartialEq, Eq)]
enum Allowing {
    Yes(RepoId, usize),
    Unread(RepoId, String),
}

/// The repos in `storage` whose identity lets `nid` read them while private, as a report blocks
/// the node and nothing else takes it off that list. Sorted by RID.
fn allowing(storage: &Path, nid: &NodeId) -> Result<Vec<Allowing>, Error> {
    let did = radicle::identity::Did::from(*nid);
    let mut rids = run::repos(storage)?;
    rids.sort();
    Ok(rids
        .into_iter()
        .filter_map(|rid| {
            let doc = radicle::storage::git::Repository::open(storage.join(rid.canonical()), rid)
                .map_err(|err| err.to_string())
                .and_then(|repo| carried::identity_doc(&repo).map_err(|err| err.to_string()));
            match doc {
                Ok(doc) => match doc.doc.visibility() {
                    radicle::identity::doc::Visibility::Private { allow }
                        if allow.contains(&did) =>
                    {
                        Some(Allowing::Yes(rid, doc.doc.threshold()))
                    }
                    _ => None,
                },
                Err(err) => Some(Allowing::Unread(rid, err)),
            }
        })
        .collect())
}

/// Prints each private repository whose identity still lets `nid` read it, with the command
/// that stops that, and whether there was any, so `report` exits needing the user. It reads
/// storage alone and loads no profile, since `report` runs where the key is not.
fn print_allowing(style: Style, nid: &NodeId, shown: &str) -> bool {
    let home = rad_home_from_env().ok();
    let dir = home.as_deref().map(config::dir);
    let unit = service::unit_from_env();
    let found = match &home {
        Some(home) if home.join("storage").is_dir() => {
            allowing(&home.join("storage"), nid).map_err(|err| err.to_string())
        }
        Some(_) => Ok(Vec::new()),
        None => Err("neither RAD_HOME nor HOME is set".to_owned()),
    };
    let found = match found {
        Ok(found) if found.is_empty() => return false,
        Ok(found) => found,
        Err(err) => {
            if let Some(dir) = &dir {
                state::record(
                    dir,
                    Level::Error,
                    &format!(
                        "Couldn't list the private repositories that let node {nid} read them: {err}"
                    ),
                );
            }
            println!(
                "{} {}",
                style.warn_mark(),
                style.bold(&format!(
                    "Couldn't list the private repositories whose identity lets {shown} read them ({}). Run {} again to list them once that is fixed.",
                    state::printable(&err),
                    view::carry_command(unit, &format!("report {nid}"))
                ))
            );
            return true;
        }
    };
    let (yes, unread): (Vec<_>, Vec<_>) = found
        .iter()
        .partition(|entry| matches!(entry, Allowing::Yes(..)));
    if !yes.is_empty() {
        println!(
            "{} {}",
            style.warn_mark(),
            style.bold(&format!(
                "These private repositories still let {shown} read them, because their identity allows it:"
            ))
        );
        for entry in &yes {
            if let Allowing::Yes(rid, _) = entry {
                println!("    {}", style.bold(&disallow_command(unit, *rid, nid)));
            }
        }
        // Said only where it applies, as a sole delegate's change takes effect alone
        let others = if yes
            .iter()
            .any(|entry| matches!(entry, Allowing::Yes(_, threshold) if *threshold > 1))
        {
            ", and where a repository needs more than one delegate, the others must accept the change too"
        } else {
            ""
        };
        println!(
            "  {}",
            style.dim(&format!(
                "Run each command to revoke its access to that repository. Only a delegate can{others}."
            ))
        );
    }
    if !unread.is_empty() {
        println!(
            "{} {}",
            style.warn_mark(),
            style.bold(&format!(
                "Couldn't read who may read these repositories, so they may still let {shown} read them:"
            ))
        );
        for entry in &unread {
            if let Allowing::Unread(rid, err) = entry {
                if let Some(dir) = &dir {
                    state::record(
                        dir,
                        Level::Error,
                        &format!("{rid}: couldn't read who may read it: {err}"),
                    );
                }
                println!(
                    "    {}  {}",
                    style.bold(&view::rad_command(
                        unit,
                        &format!("inspect {rid} --identity")
                    )),
                    style.dim(&format!("({})", state::printable(&err.to_string())))
                );
            }
        }
        println!(
            "  {}",
            style.dim(&format!(
                "Run each command and look for {} in what it lists as allowed.",
                radicle::identity::Did::from(*nid)
            ))
        );
    }
    true
}

/// The command that takes `nid` off the allow list of `rid` and announces it. Printed for the
/// user to run, never run here, since it changes who may read the repository.
fn disallow_command(unit: service::Unit, rid: RepoId, nid: &NodeId) -> String {
    format!(
        "{} && {}",
        view::rad_command(
            unit,
            &format!(
                "id update --repo {rid} --disallow {} --title \"Revoke the access of node {} to this repo\"",
                radicle::identity::Did::from(*nid),
                short(nid)
            )
        ),
        view::rad_command(unit, &format!("sync --announce {rid}"))
    )
}

/// The open revisions of the user's that `nid` stamped, by repo name.
fn signed_by(profile: &Profile, nid: &NodeId) -> Vec<(String, Vec<String>)> {
    let user = *profile.id();
    per_repo(profile, nid, |repo| {
        carried::open_revisions_on(repo, &user, nid).map_err(|err| err.to_string())
    })
}

/// The issues and patches where `nid`'s namespace has a change signed with your Radicle
/// CLI's private key that the user's namespace lacks, by repo name.
fn signed_as_you(profile: &Profile, nid: &NodeId) -> Vec<(String, Vec<String>)> {
    let user = *profile.id();
    per_repo(profile, nid, |repo| {
        copy::signed_in(repo, &user, nid)
            .map(|found| {
                found
                    .into_iter()
                    .map(|(kind, object, title)| {
                        let noun = match kind {
                            copy::Kind::Issue => "Issue",
                            copy::Kind::Patch => "Patch",
                        };
                        let short = &object.to_string()[..7];
                        match title {
                            Some(title) => {
                                format!("{noun} {short} \"{}\"", state::printable(&title))
                            }
                            None => format!("{noun} {short}"),
                        }
                    })
                    .collect()
            })
            .map_err(|err| err.to_string())
    })
}

/// What `list` finds in each repo, by repo name. A repo that cannot be read is logged and
/// listed with a line saying so, since the list then may miss what it has.
fn per_repo(
    profile: &Profile,
    nid: &NodeId,
    list: impl Fn(&radicle::storage::git::Repository) -> Result<Vec<String>, String>,
) -> Vec<(String, Vec<String>)> {
    let dir = config::dir(profile.home.path());
    let mut signed = Vec::new();
    let rids = match run::repos(profile.storage.path()) {
        Ok(rids) => rids,
        Err(err) => {
            state::record(&dir, Level::Error, &err.to_string());
            signed.push((
                "Your storage".to_owned(),
                vec![format!(
                    "Couldn't list it ({err}), so this list may be short"
                )],
            ));
            return signed;
        }
    };
    for rid in rids {
        let lines = profile
            .storage
            .repository(rid)
            .map_err(|err| err.to_string())
            .and_then(|repo| list(&repo));
        match lines {
            Ok(lines) if lines.is_empty() => {}
            Ok(lines) => signed.push((
                run::repo_name(profile, rid).unwrap_or_else(|| rid.to_string()),
                lines,
            )),
            // Shown as well as logged, so a short list does not read as complete
            Err(err) => {
                state::record(
                    &dir,
                    Level::Error,
                    &format!("{rid}: couldn't list what node {nid} signed: {err}"),
                );
                signed.push((
                    run::repo_name(profile, rid).unwrap_or_else(|| rid.to_string()),
                    vec!["Couldn't read it, so this list may be short".to_owned()],
                ));
            }
        }
    }
    signed
}

fn list() -> Result<(), Failure> {
    let config =
        config::load(&config::dir(&rad_home_from_env()?)).context("reading your carriers")?;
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
    let style = Style::for_stdout_from_env();
    for line in view::list(style, unit, &carriers, state::now()) {
        println!("{line}");
    }
    for paused in &config.paused {
        let name = paused
            .name
            .as_deref()
            .map_or_else(|| format!("node {}", short(&paused.nid)), state::printable);
        println!(
            "{}  {}  {}",
            style.bold(&name),
            style.dim("paused"),
            paused.nid
        );
    }
    for reported in &config.reported {
        println!(
            "{}  {}  {}",
            style.bold(&state::printable(&reported.name)),
            style.dim("reported stolen"),
            reported.nid
        );
    }
    Ok(())
}

/// Clears every row the status shows of a change a push published, printing each, so none
/// goes without the user reading it. Under the lock, so a push under way finishes first, though
/// its own row reaches the status file only after the lock is let go.
fn clear() -> Result<(), Failure> {
    let dir = config::dir(&rad_home_from_env()?);
    let (_lock, after_push) = take_lock(&dir)?;
    let style = Style::for_stdout_from_env();
    print_after_push(style, after_push.as_deref());
    let before = state::read_cleared(&dir);
    // Every such row the service still keeps, which also drops the ones it already let go
    let published: Vec<state::Problem> = state::read_status(&dir)
        .map(|status| status.problems)
        .unwrap_or_default()
        .into_iter()
        .filter(|problem| problem.message == state::PUBLISHED)
        .collect();
    let new: Vec<&state::Problem> = published
        .iter()
        .filter(|problem| !state::is_cleared(problem, &before))
        .collect();
    state::write_cleared(&dir, &published)
        .map_err(|err| Error::msg("writing the cleared list", err.to_string()))?;
    if new.is_empty() {
        println!("{} Nothing to clear.", style.ok_mark());
    }
    // Marked as something to read, since what it names stays published
    for problem in new {
        let repo = problem.said.repo_name.as_deref().unwrap_or(&problem.rid);
        println!(
            "{} Cleared in {} ({}): {}",
            style.warn_mark(),
            state::printable(repo),
            problem.rid,
            view::problem_text(problem, state::now())
        );
    }
    Ok(())
}

fn status() -> Result<ExitCode, Failure> {
    let dir = config::dir(&rad_home_from_env()?);
    let config = config::load(&dir).context("reading your carriers")?;
    let mut status = state::read_status(&dir);
    // A clear the service has not read yet shows at once
    if let Some(status) = &mut status {
        let cleared = state::read_cleared(&dir);
        status
            .problems
            .retain(|problem| !state::is_cleared(problem, &cleared));
    }
    let now = state::now();
    let unit = service::unit_from_env();
    let profile = try_profile();
    let service_state = view::service_of(status.as_ref(), now);
    // The service's own record carries its retry times, but it only reflects what the service
    // last judged. With none running, or one that judged nothing yet because its first sweep
    // is still reading, storage is read afresh with the service's judgement.
    let is_unjudged = status
        .as_ref()
        .is_some_and(|status| status.merges.is_empty() && status.sweep != state::Sweep::Done);
    let mut errors = Vec::new();
    let stored = match &profile {
        Ok(profile) if service_state != view::Service::Running || is_unjudged => {
            let last = status.clone().unwrap_or_default();
            run::stored_merges(profile, unit, &config, &last, &mut errors)
        }
        Ok(_) => Vec::new(),
        // Under the NixOS module the profile exists only inside the running service, so a
        // direct run with it down has none by design, and the service line says to start it
        Err(_) if service::is_system_unit_from_env() => Vec::new(),
        Err(err) => {
            errors.push(format!(
                "Your Radicle profile does not load, so storage was not read ({err})"
            ));
            Vec::new()
        }
    };
    let carriers: Vec<String> = config
        .carriers
        .iter()
        .map(|carrier| carrier.name.clone())
        .collect();
    let paused: Vec<view::PausedNode> = config
        .paused
        .iter()
        .map(|paused| view::PausedNode {
            name: paused
                .name
                .clone()
                .unwrap_or_else(|| format!("node {}", short(&paused.nid))),
            nid: paused.nid.to_string(),
            by: paused.by.to_string(),
            seen: paused.seen,
            is_unread: paused.is_unread,
        })
        .collect();
    let reported: Vec<view::ReportedNode> = config
        .reported
        .iter()
        .map(|reported| {
            let publishes: Vec<&config::Pending> = config
                .pending
                .iter()
                .filter(|pending| {
                    pending.nid == reported.nid && pending.act == config::Act::Publish
                })
                .collect();
            // A publish that names no repo stands for every one that lacks it
            let lacking: Vec<String> = match &profile {
                Ok(profile) if publishes.iter().all(|pending| pending.rid.is_some()) => {
                    lacking_report(profile, &reported.nid)
                        .iter()
                        .map(ToString::to_string)
                        .collect()
                }
                _ => Vec::new(),
            };
            let (reached, untaken, takers) = match &profile {
                Ok(profile) => report_reach(profile, &config, reported, &lacking),
                // Storage was not read, which has a line of its own
                Err(_) => (reported.published.len(), 0, ""),
            };
            view::ReportedNode {
                name: reported.name.clone(),
                nid: reported.nid.to_string(),
                reached,
                untaken,
                takers,
                lacking: lacking
                    .iter()
                    .filter(|rid| {
                        !publishes
                            .iter()
                            .any(|pending| pending.rid.as_ref() == Some(rid))
                    })
                    .count(),
                queued: if publishes.iter().any(|pending| pending.rid.is_none()) {
                    None
                } else {
                    Some(publishes.len())
                },
            }
        })
        .collect();
    let signed: Vec<(String, Vec<String>)> = match &profile {
        Ok(profile) => config
            .reported
            .iter()
            .flat_map(|reported| signed_by(profile, &reported.nid))
            .collect(),
        Err(_) => Vec::new(),
    };
    let is_node_running = profile
        .as_ref()
        .is_ok_and(|profile| node::running(profile).is_some());
    let unpublished = match &profile {
        Ok(profile) if is_node_running => unpublished(profile, &config),
        _ => Vec::new(),
    };
    let mut queued: Vec<String> = config
        .pending
        .iter()
        // Listed once, with its reason
        .filter(|pending| {
            pending.act != config::Act::Publish
                || !unpublished
                    .iter()
                    .any(|(rid, _)| pending.rid.as_deref() == Some(rid.to_string().as_str()))
        })
        .map(|pending| match (pending.act, &pending.rid) {
            (config::Act::Block, _) => format!("Block {}.", pending.nid),
            (config::Act::Unfollow, _) => format!("Unfollow {}.", pending.nid),
            (config::Act::Publish, Some(rid)) => {
                format!("Publish the report of {} in {rid}.", pending.nid)
            }
            // Beside a publish already made or queued, it waits on a repository it cannot read
            (config::Act::Publish, None)
                if config.pending.iter().any(|other| {
                    other.nid == pending.nid && other.act == config::Act::Publish && other.rid.is_some()
                }) || config
                    .reported(&pending.nid)
                    .is_some_and(|reported| !reported.published.is_empty()) =>
            {
                format!(
                    "Publish the report of {} in any other repository where you are a delegate, once rad carry can read every repository the Radicle CLI's node seeds.",
                    pending.nid
                )
            }
            (config::Act::Publish, None) => format!(
                "Publish the report of {} in every repository where you are a delegate.",
                pending.nid
            ),
        })
        .collect();
    let (alone, unpublished): (Vec<_>, Vec<_>) =
        unpublished.into_iter().partition(|(rid, reason)| {
            config
                .pending
                .iter()
                .filter(|pending| pending.rid.as_deref() == Some(rid.to_string().as_str()))
                .all(|pending| {
                    reported.iter().any(|entry| {
                        entry.nid == pending.nid.to_string() && is_quiet(reason, entry.reached)
                    })
                })
        });
    queued.extend(
        by_reason(alone)
            .iter()
            .map(|line| format!("Publish the report in {line}")),
    );
    let is_running = service_state == view::Service::Running;
    let (is_node_down, has_key, key_problem) = match &profile {
        Ok(profile) => (
            !is_node_running,
            service::is_key_reachable_from_env(profile),
            service::key_problem_from_env(profile),
        ),
        // Without a profile neither is known, so neither is claimed: no key line, and the node
        // reads as running, which is what the service's own record then speaks for
        Err(_) => (false, true, view::KeyProblem::Absent),
    };
    let standing = view::standing_blocks(
        unit,
        &view::Standings {
            paused: &paused,
            reported: &reported,
            signed: &signed,
            queued: &queued,
            unpublished: &by_reason(unpublished),
            is_node_running,
            notices: status.as_ref().map_or(&[], |status| &status.notices),
            alarms: status.as_ref().map_or(&[], |status| &status.alarms),
            sweep: status
                .as_ref()
                .filter(|_| is_running)
                .map(|status| &status.sweep),
            stalled: status
                .as_ref()
                // Asked of the node now where a profile allows, as the service's record of it
                // can be older than a stop
                .filter(|status| {
                    is_running && !is_node_down && (profile.is_ok() || status.is_node_running)
                })
                .and_then(|status| status.stalled.as_deref()),
            now,
        },
    );
    let report = view::status(
        Style::for_stdout_from_env(),
        &view::StatusInput {
            status: status.as_ref(),
            now,
            stored: &stored,
            carriers: &carriers,
            unit,
            is_node_down,
            has_key,
            key_problem,
            errors: &errors,
            standing: &standing,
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
/// manager's current environment, which may have an agent by then.
fn require_key_source(profile: &Profile) -> Result<(), Failure> {
    if let Err(error) = profile.signer()
        && env::var_os("SSH_AUTH_SOCK").is_none()
        && env::var_os("RAD_PASSPHRASE").is_none()
    {
        let unit = service::unit_from_env();
        let message = match view::key_fix(unit, service::key_problem_from_env(profile)) {
            view::KeyFix::Command(_) if unit == service::Unit::Manual => "rad carry cannot reach your Radicle CLI's private key. Run rad auth, then start rad carry again".to_owned(),
            view::KeyFix::Command(_) => "rad carry cannot reach your Radicle CLI's private key. If your shell has an ssh-agent, pass it to the service with systemctl --user import-environment SSH_AUTH_SOCK. Otherwise run rad auth".to_owned(),
            view::KeyFix::Instruction(step) => format!("rad carry cannot reach your Radicle CLI's private key. {step}"),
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
        let help = Cli::command().render_long_help().to_string();
        assert!(help.contains(&footer), "{help}");
        assert!(!Cli::command().render_help().to_string().contains(&footer));
        let mut page = Vec::new();
        render_man(Cli::command(), &mut page).expect("the page renders");
        assert!(String::from_utf8_lossy(&page).contains(&footer));
    }

    /// The headline and the exit code of `report`, and the `!` of `status`, rest on this. A tick
    /// for a report no node heard of leaves the user's other nodes using a stolen one.
    #[test]
    fn a_waiting_report_is_quiet_only_where_no_other_node_has_the_repo_and_it_reached_another() {
        assert!(is_quiet(node::NO_OTHER_NODE, 1));
        assert!(!is_quiet(node::NO_OTHER_NODE, 0));
        assert!(!is_quiet("no node that has this repository answered", 1));
    }

    /// A printed command is pasted into whatever shell the user runs, fish among them, which
    /// quotes differently, and a name may contain bidi controls that reorder what is shown.
    /// Only a name of plain characters is printed, and otherwise a placeholder the user fills
    /// in.
    #[test]
    fn a_name_is_put_in_a_command_to_paste_only_when_every_shell_reads_it_as_text() {
        assert_eq!(name_arg("Pixel 8 phone"), " --name='Pixel 8 phone'");
        assert_eq!(name_arg("me@work_1.b-c"), " --name='me@work_1.b-c'");
        for name in [
            "it's",
            "a\\b",
            "$(id)",
            "`id`",
            "a\u{202e}b",
            "Pïxel",
            "a;b",
            "",
        ] {
            assert_eq!(name_arg(name), " --name <name>", "{name}");
        }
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

    /// A report blocks a node, and a private repository whose identity lets it read the
    /// repository still serves it, so `report` names each such repository and the command that
    /// takes the node off its list.
    #[test]
    fn a_private_repository_that_allows_the_reported_node_is_listed_with_its_fix() {
        use radicle::identity::{Did, Doc, doc::Visibility, project::Project};
        use radicle::storage::{WriteRepository as _, WriteStorage as _};
        let key = |byte: u8| {
            radicle::crypto::SigningKey::from(ed25519_dalek::SigningKey::from_bytes(&[byte; 32]))
        };
        let user = key(7);
        let stolen = NodeId::from(radicle::crypto::PublicKey::from([8; 32]));
        let dir = tempfile::tempdir().expect("a temp dir");
        let storage = radicle::storage::git::Storage::open(
            dir.path(),
            radicle::git::UserInfo {
                alias: "x".parse().expect("an alias"),
                key: *radicle::crypto::Signer::public_key(&user),
            },
        )
        .expect("storage");
        let mut made = Vec::new();
        for (name, visibility) in [
            (
                "allowing",
                Visibility::Private {
                    allow: [Did::from(stolen)].into(),
                },
            ),
            (
                "other",
                Visibility::Private {
                    allow: [Did::from(radicle::crypto::PublicKey::from([9; 32]))].into(),
                },
            ),
            ("public", Visibility::Public),
        ] {
            let project = Project::new(
                name.parse().expect("a name"),
                String::new(),
                radicle::git::fmt::RefString::try_from("master").expect("a branch"),
            )
            .expect("a project");
            let doc = Doc::initial(
                project,
                (*radicle::crypto::Signer::public_key(&user)).into(),
                visibility,
            );
            let (_, bytes) = doc
                .encode(radicle::git::ObjectFormat::Sha1)
                .expect("the doc");
            let rid = RepoId::from(radicle::git::Oid::from(
                radicle::git::raw::Oid::hash_object(radicle::git::raw::ObjectType::Blob, &bytes)
                    .expect("a hash"),
            ));
            let repo = storage.create(rid).expect("a repo");
            let head = doc.init(&repo, &user).expect("an identity");
            repo.set_identity_head_to(head).expect("the identity head");
            made.push(rid);
        }
        assert_eq!(
            allowing(storage.path(), &stolen).expect("read"),
            vec![Allowing::Yes(made[0], 1)]
        );
        let command = disallow_command(service::Unit::AtLogin, made[0], &stolen);
        assert!(
            command.contains(&format!("--repo {} --disallow did:key:{stolen} ", made[0]))
                && command.ends_with(&format!(" && rad sync --announce {}", made[0])),
            "{command}"
        );
    }
}

//! What `rad carry status`, `list` and `log` print, built from data and never from the
//! environment, so every state of them can be set up in a test.

use crate::service::Unit;
use crate::state::{self, MergeStatus, Problem, Said, Status};
use crate::term::{self, Style};

/// The widest a repository's name gets in the column of rows, so one long name from a peer
/// cannot push every other row to the right.
const REPO_WIDTH: usize = 24;

/// A command with the words that explain it, printed as an indented line the user can copy.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Fix {
    pub command: &'static str,
    /// What to run to see why the service stopped, when it stopped and nothing says why.
    pub why_stopped: Option<&'static str>,
}

/// The one place that picks the command which brings the service back. Reinstalling is
/// advised only while no unit file exists, because a unit tied to the node stops with it and
/// installing again while the node is down would untie it.
pub fn service_fix(unit: Unit, is_node_down: bool) -> Fix {
    match (unit, is_node_down) {
        (Unit::Missing, _) => Fix {
            command: "rad carry service install",
            why_stopped: None,
        },
        (Unit::Manual, _) => Fix {
            command: "rad carry run",
            why_stopped: None,
        },
        (Unit::TiedToNode, true) => Fix {
            command: "systemctl --user start radicle-node",
            why_stopped: None,
        },
        (Unit::System, true) => Fix {
            command: "sudo systemctl start radicle-node",
            why_stopped: None,
        },
        (Unit::System, false) => Fix {
            command: "sudo systemctl restart rad-carry",
            why_stopped: Some("journalctl -u rad-carry"),
        },
        (Unit::TiedToNode | Unit::AtLogin, _) => Fix {
            command: "systemctl --user restart rad-carry",
            why_stopped: Some("journalctl --user -u rad-carry"),
        },
    }
}

/// The command that starts the node. A service tied to the node's unit stops with it, so only
/// that unit brings both back, and `rad node start` would run the node outside it.
pub fn node_fix(unit: Unit) -> &'static str {
    match unit {
        Unit::TiedToNode => "systemctl --user start radicle-node",
        Unit::System => "sudo systemctl start radicle-node",
        Unit::Missing | Unit::AtLogin | Unit::Manual => "rad node start",
    }
}

/// `rad carry <args>` as the user types it. Under the NixOS module it is `rad-carry-system`,
/// because your carriers live where only that command reaches.
pub fn carry_command(unit: Unit, args: &str) -> String {
    match unit {
        Unit::System => format!("sudo rad-carry-system {args}"),
        Unit::Missing | Unit::TiedToNode | Unit::AtLogin | Unit::Manual => {
            format!("rad carry {args}")
        }
    }
}

/// `rad <args>` as the user types it, which under the NixOS module is nixpkgs' `rad-system`,
/// because the node's profile is only reachable from inside its unit.
pub fn rad_command(unit: Unit, args: &str) -> String {
    match unit {
        Unit::System => format!("sudo rad-system {args}"),
        Unit::Missing | Unit::TiedToNode | Unit::AtLogin | Unit::Manual => format!("rad {args}"),
    }
}

/// What to do when rad carry cannot reach your Radicle CLI's private key. `rad auth` makes a key for a user's own
/// profile, but under the NixOS module the node takes its key from `services.radicle`.
pub fn key_fix(unit: Unit, problem: KeyProblem) -> KeyFix {
    match unit {
        Unit::System => KeyFix::Instruction(match problem {
            KeyProblem::Absent => {
                "Set services.radicle's privateKey and publicKey to the key pair of your Radicle CLI and rebuild"
            }
            KeyProblem::NeedsPassphrase => {
                "Your Radicle CLI's private key has a passphrase and no credential contains it. Store it as the systemd credential dev.radicle.node.passphrase, or the one services.radicle's privateKeyPassphrase names, then run sudo systemctl restart radicle-node"
            }
            KeyProblem::WrongPassphrase => {
                "The passphrase does not unlock your Radicle CLI's private key. Correct the credential dev.radicle.node.passphrase, or the one services.radicle's privateKeyPassphrase names, then run sudo systemctl restart radicle-node"
            }
        }),
        Unit::Missing | Unit::TiedToNode | Unit::AtLogin | Unit::Manual => {
            KeyFix::Command("rad auth")
        }
    }
}

/// Why rad carry cannot reach your Radicle CLI's private key, which decides what a hint tells the user to set.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum KeyProblem {
    /// There is no key, or it cannot be read.
    Absent,
    /// The key is protected by a passphrase and none reached this process.
    NeedsPassphrase,
    /// The key is protected by a passphrase and the one given does not unlock it.
    WrongPassphrase,
}

/// The fix for a missing key: a command to copy, or a step that is no command.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum KeyFix {
    Command(&'static str),
    Instruction(&'static str),
}

/// How the service stands, from the status file the service writes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Service {
    /// There is no status file.
    NeverRan,
    /// It stopped writing, last at this time in seconds since the epoch.
    Stopped {
        last_seen: u64,
    },
    Running,
}

/// Everything `status` prints from.
pub struct StatusInput<'a> {
    pub status: Option<&'a Status>,
    pub now: u64,
    /// What storage has, used when the service is not running and so not keeping `status`
    /// current.
    pub stored: &'a [MergeStatus],
    /// The names of the added carriers.
    pub carriers: &'a [String],
    pub unit: Unit,
    pub is_node_down: bool,
    /// Whether this shell can reach the key.
    pub has_key: bool,
    /// Why not, when it cannot.
    pub key_problem: KeyProblem,
    /// What reading storage could not read.
    pub errors: &'a [String],
    /// What paused and reported nodes, queued acts and reports of this node add, from
    /// `standing_blocks`.
    pub standing: &'a [Block],
}

/// The lines of `status`, and whether anything in them needs the user to act.
pub struct Report {
    pub lines: Vec<String>,
    pub needs_user: bool,
}

pub fn service_of(status: Option<&Status>, now: u64) -> Service {
    match status {
        None => Service::NeverRan,
        Some(status) if status.is_stale(now) => Service::Stopped {
            last_seen: status.updated,
        },
        Some(_) => Service::Running,
    }
}

/// One thing the report says, with the commands and notes under it.
#[derive(Debug, Clone)]
pub struct Block {
    mark: Mark,
    text: String,
    notes: Vec<String>,
    commands: Vec<String>,
}

/// Prints a verdict line with its notes and commands. A command already printed above is not
/// printed again, because two lines can call for one fix.
fn push_block(lines: &mut Vec<String>, style: Style, shown: &mut Vec<String>, block: Block) {
    lines.push(format!(
        "{} {}",
        mark_text(style, block.mark),
        style.bold(&block.text)
    ));
    for command in block.commands {
        if !shown.contains(&command) {
            lines.push(format!("    {}", style.command(&command)));
            shown.push(command);
        }
    }
    for note in block.notes {
        lines.push(format!("  {}", style.dim(&note)));
    }
}

/// The carriers' names as one phrase: `Pixel`, `Pixel and Laptop`, `3 carriers`.
fn names(carriers: &[String]) -> String {
    match carriers {
        [one] => state::printable(one),
        [first, second] => format!(
            "{} and {}",
            state::printable(first),
            state::printable(second)
        ),
        many => format!("{} carriers", many.len()),
    }
}

/// A merge's repository as the row shows it: its name, or a short form of its id.
fn repo_of(rid: &str, said: &Said) -> String {
    let name = said.repo_name.clone().unwrap_or_else(|| {
        let short: String = rid.chars().take(12).collect();
        format!("{short}…")
    });
    fit(&state::printable(&name), REPO_WIDTH)
}

/// `text` cut to `to` characters, ending in an ellipsis when it was longer.
fn fit(text: &str, to: usize) -> String {
    if term::width(text) <= to {
        return text.to_owned();
    }
    let kept: String = text.chars().take(to.saturating_sub(1)).collect();
    format!("{kept}…")
}

/// How a row's mark reads.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Mark {
    Neutral,
    Warn,
    Fail,
    Ok,
}

/// How serious a mark is, so the worst of a report's items can head it.
fn rank(mark: Mark) -> u8 {
    match mark {
        Mark::Fail => 2,
        Mark::Warn => 1,
        Mark::Neutral | Mark::Ok => 0,
    }
}

fn worse(a: Mark, b: Mark) -> Mark {
    if rank(b) > rank(a) { b } else { a }
}

/// The glyph a mark prints as. A verdict that is not a `!` or a `✗` is a `✓`.
fn mark_text(style: Style, mark: Mark) -> String {
    match mark {
        Mark::Neutral => style.dot_mark(),
        Mark::Warn => style.warn_mark(),
        Mark::Fail => style.fail_mark(),
        Mark::Ok => style.ok_mark(),
    }
}

struct Row {
    repo: String,
    mark: Mark,
    text: String,
    is_dim: bool,
    /// The lines under the text, such as the last error.
    notes: Vec<String>,
    fix: Option<String>,
}

/// The words of a row for a merge, or for a push that went wrong.
fn row_text(message: &str, said: &Said, state: &str, next_try: Option<u64>, now: u64) -> String {
    let detail = said.detail.as_deref().map(state::printable);
    let subject = said.subject.as_deref().map(state::printable);
    // A fix replaces the retry in the row, because the user has to act before one helps
    let next = match (said.fix.is_none(), next_try) {
        (true, Some(at)) => Some(format!(
            ", next try in {} min",
            at.saturating_sub(now).div_ceil(60).max(1)
        )),
        _ => None,
    };
    match (subject, detail) {
        (Some(subject), Some(detail)) => format!(
            "{subject}. {}",
            term::sentence(&format!(
                "{}{}",
                term::clause(&detail),
                next.unwrap_or_default()
            ))
        ),
        (None, Some(detail)) => term::sentence(&format!(
            "{}{}",
            term::clause(&detail),
            next.unwrap_or_default()
        )),
        (Some(subject), None) => match state {
            "pushed" => format!("{subject} pushed."),
            "up-to-date" => format!("{subject} is already up to date."),
            _ => format!("{subject}."),
        },
        (None, None) => state::printable(message),
    }
}

/// The words of a problem's row.
pub fn problem_text(problem: &state::Problem, now: u64) -> String {
    row_text(&problem.message, &problem.said, "", None, now)
}

/// Splits an error on its lines, each cut of control characters.
fn error_lines(label: &str, error: &str) -> Vec<String> {
    let mut lines = error.lines().map(state::printable);
    let first = lines.next().unwrap_or_default();
    let mut shown = vec![format!("{label}: {first}")];
    shown.extend(lines);
    shown
}

/// The merges to show, each with the label and text of its last error, which differs when it
/// comes from the service's record and not from this read.
fn merges_to_show<'a>(
    status: Option<&'a Status>,
    service: Service,
    stored: &'a [MergeStatus],
) -> Vec<(&'a MergeStatus, Option<(&'static str, &'a str)>)> {
    let own = |merge: &'a MergeStatus| {
        merge
            .last_error
            .as_deref()
            .map(|error| ("Last error", error))
    };
    match (status, service) {
        (None, _) => stored.iter().map(|merge| (merge, own(merge))).collect(),
        // The fresh judgement stands, but the last diagnosis the service recorded for the same
        // merge (a failed push, a failed fetch) is what the user needs to see
        (Some(status), Service::Stopped { .. }) => stored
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
                let error = own(merge)
                    .or(recorded.map(|error| ("Last error, when rad carry last ran", error)));
                (merge, error)
            })
            .collect(),
        // Before its first sweep judges anything the service lists no merge, so what storage
        // has shows meanwhile
        (Some(status), _) if status.merges.is_empty() && status.sweep != state::Sweep::Done => {
            stored.iter().map(|merge| (merge, own(merge))).collect()
        }
        (Some(status), _) => status
            .merges
            .iter()
            .map(|merge| (merge, own(merge)))
            .collect(),
    }
}

/// Whether `merge` only repeats a push that went wrong, which the Errors section shows.
/// A merge that waits for something else of its own still shows.
fn is_problem_of(problems: &[Problem], merge: &MergeStatus) -> bool {
    problems.iter().any(|problem| {
        problem.rid == merge.rid
            && merge.said.subject.is_some()
            && problem.said.subject == merge.said.subject
            && (matches!(merge.state.as_str(), "pushed" | "up-to-date")
                || merge.said.detail == problem.said.detail)
    })
}

/// Sorts rows into the sections of the report, each one deterministic.
struct Sections {
    waiting: Vec<(String, Row)>,
    wont_push: Vec<(String, Row)>,
    went_wrong: Vec<(String, Row)>,
    done: Vec<(String, Row)>,
}

fn sections(
    merges: &[(&MergeStatus, Option<(&str, &str)>)],
    problems: &[Problem],
    now: u64,
) -> Sections {
    let mut sections = Sections {
        waiting: Vec::new(),
        wont_push: Vec::new(),
        went_wrong: Vec::new(),
        done: Vec::new(),
    };
    for (merge, error) in merges {
        // A push that went wrong shows once, under the errors
        if is_problem_of(problems, merge) {
            continue;
        }
        let text = row_text(
            &merge.message,
            &merge.said,
            &merge.state,
            merge.next_try,
            now,
        );
        let mut row = Row {
            repo: repo_of(&merge.rid, &merge.said),
            mark: Mark::Neutral,
            text,
            is_dim: false,
            notes: error
                .map(|(label, error)| error_lines(label, error))
                .unwrap_or_default(),
            fix: merge.said.fix.clone(),
        };
        let key = format!("{}\t{}\t{}", row.repo, merge.rid, merge.patch);
        let list = match merge.state.as_str() {
            "waiting" => {
                // A failed last try needs a look, and so does what only the user can clear
                if merge.said.is_user_needed || error.is_some() {
                    row.mark = Mark::Warn;
                }
                &mut sections.waiting
            }
            // A refusal the user can clear is a `!`, and a final one only a dot
            "refused" => {
                if merge.said.is_user_needed {
                    row.mark = Mark::Warn;
                }
                &mut sections.wont_push
            }
            "pushed" => {
                row.mark = Mark::Ok;
                &mut sections.done
            }
            "up-to-date" => {
                row.mark = Mark::Ok;
                row.is_dim = true;
                &mut sections.done
            }
            _ => continue,
        };
        list.push((key, row));
    }
    for problem in problems {
        // A kept-out change waits for the user like a merge that waits, and a copy or work no
        // seed has yet waits for a seed, so none is an error
        let waits = match problem.message.as_str() {
            state::KEPT_OUT_CHANGE | state::COPY_WAITS | state::UNTAKEN => Some(Mark::Warn),
            _ => None,
        };
        let is_waiting = waits.is_some();
        let row = Row {
            repo: repo_of(&problem.rid, &problem.said),
            mark: waits.unwrap_or(Mark::Fail),
            text: problem_text(problem, now),
            is_dim: false,
            notes: vec![problem.rid.clone()],
            // Only what a push published says how to clear it, as a clean push clears the rest
            fix: (problem.message == state::PUBLISHED)
                .then(|| problem.said.fix.clone())
                .flatten(),
        };
        let key = format!("{}\t{}\t{}", row.repo, problem.rid, problem.message);
        if is_waiting {
            sections.waiting.push((key, row));
        } else {
            sections.went_wrong.push((key, row));
        }
    }
    for list in [
        &mut sections.waiting,
        &mut sections.wont_push,
        &mut sections.went_wrong,
        &mut sections.done,
    ] {
        list.sort_by(|a, b| a.0.cmp(&b.0));
    }
    sections
}

fn push_section(
    lines: &mut Vec<String>,
    style: Style,
    heading: &str,
    note: Option<&str>,
    rows: &[(String, Row)],
    width: usize,
) {
    if rows.is_empty() {
        return;
    }
    lines.push(String::new());
    lines.push(style.bold(heading));
    if let Some(note) = note {
        lines.push(format!("  {}", style.dim(note)));
    }
    for (_, row) in rows {
        let mark = mark_text(style, row.mark);
        let text = if row.is_dim {
            style.dim(&row.text)
        } else {
            row.text.clone()
        };
        let repo = style.bold(&term::pad(&row.repo, width));
        lines.push(format!("  {mark} {repo}  {text}"));
        for note in &row.notes {
            lines.push(format!("      {}{}", " ".repeat(width), style.dim(note)));
        }
        if let Some(fix) = &row.fix {
            lines.push(format!("      {}", style.command(fix)));
        }
    }
}

/// The block that says the node is stopped, and the command that starts it. With a service
/// tied to the node it also says what that means for the service.
fn node_block(input: &StatusInput<'_>, service: Service, is_one_block: bool, who: &str) -> Block {
    let text = match service {
        Service::Stopped { last_seen } if is_one_block => format!(
            "The Radicle CLI's node is stopped, so nothing is pushed. rad carry last ran {} and will start with it.",
            term::ago(last_seen, input.now)
        ),
        Service::NeverRan if is_one_block => "The Radicle CLI's node is stopped, so nothing is pushed. rad carry has not run yet and will start with it."
            .to_owned(),
        _ if is_one_block => {
            "The Radicle CLI's node is stopped, so nothing is pushed. rad carry will start with it.".to_owned()
        }
        Service::Running => format!(
            "The Radicle CLI's node is stopped, so nothing is pushed. rad carry is running{who} and waits for it."
        ),
        _ => "The Radicle CLI's node is stopped, so nothing is pushed.".to_owned(),
    };
    Block {
        mark: Mark::Fail,
        text,
        notes: Vec::new(),
        commands: vec![node_fix(input.unit).to_owned()],
    }
}

/// The block that says how the service stands, and what brings it back.
fn service_block(input: &StatusInput<'_>, service: Service, who: &str) -> Block {
    let fix = service_fix(input.unit, input.is_node_down);
    let notes = fix
        .why_stopped
        .map(|command| vec![format!("To see why, run `{command}`.")])
        .unwrap_or_default();
    match service {
        Service::Running => Block {
            mark: Mark::Ok,
            text: format!("rad carry is running{who}."),
            notes: Vec::new(),
            commands: Vec::new(),
        },
        Service::Stopped { last_seen } => Block {
            mark: Mark::Fail,
            text: format!(
                "rad carry is not running. It last ran {}.",
                term::ago(last_seen, input.now)
            ),
            notes,
            commands: vec![fix.command.to_owned()],
        },
        Service::NeverRan => Block {
            mark: Mark::Fail,
            text: "rad carry has not started yet.".to_owned(),
            notes,
            commands: vec![fix.command.to_owned()],
        },
    }
}

/// The report `rad carry status` prints. Every item it prints carries its own mark, and the
/// first line takes the worst of them, so nothing reads `✓` above a `!` or a `✗`. The exit
/// code comes from that one mark.
pub fn status(style: Style, input: &StatusInput<'_>) -> Report {
    let service = service_of(input.status, input.now);
    let fix = service_fix(input.unit, input.is_node_down);
    let merges = merges_to_show(input.status, service, input.stored);
    let problems: &[Problem] = input.status.map_or(&[], |status| &status.problems);
    let sections = sections(&merges, problems, input.now);
    let width = [
        &sections.waiting,
        &sections.wont_push,
        &sections.went_wrong,
        &sections.done,
    ]
    .iter()
    .flat_map(|rows| rows.iter().map(|(_, row)| term::width(&row.repo)))
    .max()
    .unwrap_or(0);

    let is_first_run =
        service == Service::NeverRan && matches!(input.unit, Unit::Missing | Unit::Manual);
    let has_carriers = !input.carriers.is_empty();
    // A service tied to a stopped node starts with it, so one block and one command say both.
    let is_one_block = input.is_node_down && matches!(input.unit, Unit::TiedToNode | Unit::System);
    let is_service_down = matches!(service, Service::Stopped { .. } | Service::NeverRan);
    let who = if has_carriers {
        format!(" for {}", names(input.carriers))
    } else {
        String::new()
    };

    // The blocks under the first line, then what the first line is
    let mut blocks = Vec::new();
    let head = if is_first_run {
        None
    } else if input.is_node_down {
        // The node comes first, because nothing is pushed and nothing can start before it runs
        if is_service_down && !is_one_block {
            blocks.push(service_block(input, service, &who));
        }
        Some(node_block(input, service, is_one_block, &who))
    } else {
        Some(service_block(input, service, &who))
    };
    // This shell's environment, not the service's, which may differ. A running service says
    // on each merge's line when it waits for the key. Under the NixOS module `rad-carry-system`
    // enters the service's namespaces but not its environment, so it never sees the
    // service's `RAD_PASSPHRASE` and would advise on a key the service may have. The service's
    // own journal line names the key problem there, and a running service says it on each
    // merge's line.
    if service != Service::Running && !input.has_key && input.unit != Unit::System {
        let (notes, commands) = match key_fix(input.unit, input.key_problem) {
            KeyFix::Command(command) if input.unit == Unit::Manual => {
                (Vec::new(), vec![command.to_owned()])
            }
            KeyFix::Command(command) => (
                vec!["The service's environment may differ from this shell's.".to_owned()],
                vec![command.to_owned()],
            ),
            KeyFix::Instruction(step) => (vec![format!("{step}.")], Vec::new()),
        };
        blocks.push(Block {
            mark: Mark::Warn,
            text: "Your Radicle CLI's private key is not reachable from this shell.".to_owned(),
            notes,
            commands,
        });
    }
    blocks.extend(input.standing.iter().cloned());
    if !has_carriers && !is_first_run {
        blocks.push(Block {
            mark: Mark::Warn,
            text: "No carrier node is added, so nothing is pushed.".to_owned(),
            notes: Vec::new(),
            commands: vec![carry_command(input.unit, "add <NID> --name <name>")],
        });
    }
    let rows = [
        &sections.waiting,
        &sections.wont_push,
        &sections.went_wrong,
        &sections.done,
    ]
    .into_iter()
    .flat_map(|rows| rows.iter().map(|(_, row)| row.mark));
    let marks: Vec<Mark> = blocks
        .iter()
        .map(|block| block.mark)
        .chain(input.errors.iter().map(|_| Mark::Warn))
        .chain(rows)
        .collect();
    let below = marks.iter().filter(|mark| rank(**mark) > 0).count();
    let worst_below = marks.iter().fold(Mark::Ok, |all, mark| worse(all, *mark));
    let head_mark = if is_first_run {
        Mark::Fail
    } else {
        head.as_ref().map_or(Mark::Ok, |block| block.mark)
    };
    let verdict = worse(head_mark, worst_below);

    let mut shown = Vec::new();
    let mut lines = Vec::new();
    if is_first_run {
        lines.push(format!(
            "{} {}",
            mark_text(style, Mark::Fail),
            style.bold("rad carry is not set up yet.")
        ));
        let mut step = 0;
        if input.is_node_down {
            step += 1;
            let command = node_fix(input.unit);
            lines.push(format!(
                "  {} Start the Radicle CLI's node, so rad carry has a node to push through.",
                style.dim(&format!("{step}."))
            ));
            lines.push(format!("       {}", style.command(command)));
            shown.push(command.to_owned());
        }
        if !has_carriers {
            step += 1;
            lines.push(format!(
                "  {} Add your carrier node. The carrier shows its Node ID.",
                style.dim(&format!("{step}."))
            ));
            lines.push(format!(
                "       {}",
                style.command(&carry_command(input.unit, "add <NID> --name <name>"))
            ));
        }
        step += 1;
        lines.push(format!(
            "  {} {}",
            style.dim(&format!("{step}.")),
            if input.unit == Unit::Manual {
                "Start rad carry, and leave it running so it can push while you are away."
            } else {
                "Run rad carry as a service, so it can push while you are away."
            }
        ));
        lines.push(format!("       {}", style.command(fix.command)));
        shown.push(fix.command.to_owned());
    } else if let Some(mut block) = head {
        // A first line better than its own fact says how much below it needs the user
        block.mark = verdict;
        if rank(verdict) > rank(head_mark) {
            let count = if below == 1 {
                "1 below needs you.".to_owned()
            } else {
                format!("{below} below need you.")
            };
            block.text = format!("{} {count}", block.text);
        } else if blocks.is_empty()
            && input.errors.is_empty()
            && marks.is_empty()
            && service == Service::Running
        {
            block.text = format!("{} Nothing waits.", block.text);
        }
        push_block(&mut lines, style, &mut shown, block);
    }
    for block in blocks {
        push_block(&mut lines, style, &mut shown, block);
    }
    for error in input.errors {
        lines.push(format!(
            "{} {}",
            mark_text(style, Mark::Warn),
            state::printable(error)
        ));
    }
    push_section(&mut lines, style, "Waiting", None, &sections.waiting, width);
    push_section(
        &mut lines,
        style,
        "Won't be pushed",
        None,
        &sections.wont_push,
        width,
    );
    push_section(
        &mut lines,
        style,
        "Errors",
        Some(
            "A push that went wrong stays until the next clean push in that repository, and one that published a change no live node of yours chose stays until you clear it.",
        ),
        &sections.went_wrong,
        width,
    );
    push_section(&mut lines, style, "Done", None, &sections.done, width);
    Report {
        lines,
        needs_user: rank(verdict) > 0,
    }
}

/// A paused node, as `status` names it.
pub struct PausedNode {
    pub name: String,
    pub nid: String,
    /// The node whose report paused it.
    pub by: String,
    /// When this node read the report.
    pub seen: u64,
    pub is_unread: bool,
}

/// A reported node, as `status` names it.
pub struct ReportedNode {
    pub name: String,
    pub nid: String,
    /// How many repos a seed has its report from.
    pub reached: usize,
    /// How many repos have its report on this computer only, as far as is known.
    pub untaken: usize,
    /// Who is not known to have it from those, as `node::takers` says.
    pub takers: &'static str,
    /// How many repos where you are a delegate have no report of it, with no publish queued.
    pub lacking: usize,
    /// How many repos its publish is still queued for, or `None` for every repo where you are a
    /// delegate, not yet listed.
    pub queued: Option<usize>,
}

/// What `status` says beyond the merges: pauses, reports, what reported nodes signed, queued
/// acts, takeover notices, reports naming this node, and the start sweep.
pub struct Standings<'a> {
    pub paused: &'a [PausedNode],
    pub reported: &'a [ReportedNode],
    /// `<repo>  <revision line>` for each open revision a reported node signed.
    pub signed: &'a [(String, Vec<String>)],
    pub queued: &'a [String],
    /// Each reason a report is not published yet though the node runs, with its repos.
    pub unpublished: &'a [String],
    pub is_node_running: bool,
    pub notices: &'a [state::Notice],
    pub alarms: &'a [state::Alarm],
    /// The repos the start sweep could not read, `None` while it reads, empty once done.
    pub sweep: Option<&'a state::Sweep>,
    /// Why the sweep cannot read though the node answers.
    pub stalled: Option<&'a str>,
    pub now: u64,
}

/// What stands over the acts `rm` and `report` queued. With the node running they were tried and
/// failed, so a start of the node is not what they wait on.
pub fn queued_head(is_node_running: bool) -> &'static str {
    if is_node_running {
        "Queued. rad carry tries again every minute while it and the Radicle CLI's node run."
    } else {
        "Queued to run when the Radicle CLI's node starts."
    }
}

/// What `status` says of a repo with work that `takers` are not known to have. `nid` is your node's.
pub fn untaken_detail(takers: &str, nid: &str) -> String {
    format!(
        "Your latest work here is written on this computer, and {takers} is known to have it yet. The Radicle CLI's node offers it to your seeds whenever it is connected to them. If you are no delegate here, a seed that has this repository with scope followed takes it only after `rad follow {nid}` there"
    )
}

/// What `report` and `status` say of a report written in `count` repos that `takers` are not known
/// to have from there.
pub fn untaken_report(count: usize, takers: &str) -> String {
    format!(
        "The report is written on this computer in {count} {}, and {takers} is known to have it from there yet, so your other nodes may still use the node it names. The Radicle CLI's node offers it to your seeds whenever it is connected to them.",
        plural(count, "repository", "repositories")
    )
}

/// The blocks `status` shows for `standings`.
pub fn standing_blocks(unit: Unit, standings: &Standings<'_>) -> Vec<Block> {
    let mut blocks = Vec::new();
    match standings.sweep {
        Some(state::Sweep::Unread {
            rids,
            seeds,
            unpublished,
        }) => blocks.push(Block {
            mark: Mark::Fail,
            text: "Couldn't read the reports in every repository, so nothing is pushed yet."
                .to_owned(),
            notes: rids
                .iter()
                .map(|rid| match seeds.get(rid) {
                    Some(seeds) if !seeds.is_empty() => {
                        format!(
                            "{rid}: not read from your preferred {} {}",
                            if seeds.len() == 1 { "seed" } else { "seeds" },
                            seeds.join(", ")
                        )
                    }
                    _ if unpublished.contains(rid) => format!(
                        "{rid}: no other node is known to have it, so nothing is pushed in any repository yet. If it's only on this computer, run `{}`. It stays on disk but no longer shows in `rad ls`. If you want to share it, pushes start once another node has fetched it.",
                        rad_command(unit, &format!("unseed {rid}"))
                    ),
                    _ => rid.clone(),
                })
                .chain([format!(
                    "`{}` says why each could not be read and how to fix it.",
                    carry_command(unit, "log")
                )])
                .collect(),
            // The fix differs by reason (a fetch, a seed to name, a broken repo to move), and
            // only the log has the reason
            commands: Vec::new(),
        }),
        Some(state::Sweep::Reading) => blocks.push(match standings.stalled {
            Some(why) => Block {
                mark: Mark::Fail,
                text: format!("Couldn't read the reports yet, so nothing is pushed: {why}."),
                notes: vec![format!("`{}` says more.", carry_command(unit, "log"))],
                commands: Vec::new(),
            },
            None => Block {
                mark: Mark::Neutral,
                text: "Nothing is pushed until the reports in every repository are read."
                    .to_owned(),
                notes: Vec::new(),
                commands: Vec::new(),
            },
        }),
        Some(state::Sweep::Done) | None => {}
    }
    for paused in standings.paused {
        let name = state::printable(&paused.name);
        let mut notes = vec![format!(
            "Node {} asked for the pause, read {}. Nothing {name} signed is pushed while {name} is paused. If {name} was taken, report it. If {name} is safe, add it again.",
            paused.by,
            term::ago(paused.seen, standings.now)
        )];
        if paused.is_unread {
            notes.push(format!(
                "What node {} published to pause {name} is in a newer format. Update rad carry to read the rest of it.",
                paused.by
            ));
        }
        blocks.push(Block {
            mark: Mark::Fail,
            text: format!("Paused {name}."),
            notes,
            commands: vec![
                carry_command(unit, &format!("report {}", paused.nid)),
                carry_command(unit, &format!("add {}", paused.nid)),
            ],
        });
    }
    for reported in standings.reported {
        let name = state::printable(&reported.name);
        let (mark, reach) = match (&reported.queued, reported.reached) {
            (None, 0) if reported.untaken == 0 => (
                Mark::Neutral,
                "Its report is queued for every repository where you are a delegate, until the Radicle CLI's node runs and rad carry can read every repository seeded there. `rad carry log` says which it waits on.".to_owned(),
            ),
            // What is written here so far has a note of its own
            (None, 0) => (
                Mark::Warn,
                "Its report is queued for every other repository where you are a delegate, until the Radicle CLI's node runs and rad carry can read every repository seeded there. `rad carry log` says which it waits on.".to_owned(),
            ),
            // Some went out and the rest wait on a repository rad carry cannot read
            (None, reached) => (
                Mark::Warn,
                format!(
                    "Its report reached {reached} {} and is queued for every other where you are a delegate, until the Radicle CLI's node runs and rad carry can read every repository seeded there. `rad carry log` says which it waits on.",
                    plural(reached, "repository", "repositories")
                ),
            ),
            (Some(0), 0) => (
                Mark::Warn,
                format!("Its report is not known to be out yet. Report {name} on each of your other nodes too."),
            ),
            (Some(0), reached) => (
                Mark::Ok,
                format!(
                    "Its report reached {reached} {}.",
                    plural(reached, "repository", "repositories")
                ),
            ),
            // Which ones, and why, stands under what is queued
            (Some(queued), reached) => (
                Mark::Neutral,
                format!(
                    "Its report reached {reached} {} and is queued for {queued} more.",
                    plural(reached, "repository", "repositories")
                ),
            ),
        };
        let mut block = Block {
            mark,
            text: format!("Reported {name} stolen. rad carry pushes nothing {name} signed."),
            notes: vec![reach],
            commands: Vec::new(),
        };
        if reported.untaken > 0 {
            block.mark = worse(block.mark, Mark::Warn);
            block
                .notes
                .push(untaken_report(reported.untaken, reported.takers));
        }
        if reported.lacking > 0 {
            block.notes.push(format!(
                "Its report is missing from {} {}, so your other nodes may still use it there. Report the node again to publish it.",
                reported.lacking,
                plural(reported.lacking, "repository", "repositories")
            ));
            block
                .commands
                .push(carry_command(unit, &format!("report {}", reported.nid)));
        }
        blocks.push(block);
    }
    if !standings.signed.is_empty() {
        let mut notes: Vec<String> = standings
            .signed
            .iter()
            .flat_map(|(name, lines)| {
                lines
                    .iter()
                    .map(move |line| format!("{name}: {}", state::printable(line)))
            })
            .collect();
        notes.push("Don't merge these at this computer unless you recognize them.".to_owned());
        blocks.push(Block {
            mark: Mark::Warn,
            text: "Signed by reported nodes and not merged:".to_owned(),
            notes,
            commands: Vec::new(),
        });
    }
    for notice in standings.notices {
        let act = match notice.act.as_deref() {
            Some("writer") => "become your writing node",
            Some("new-key") => "replace your identity with a new one",
            _ => "take over",
        };
        blocks.push(Block {
            mark: Mark::Fail,
            text: format!(
                "Node {} published a notice that it will {act} a day after the notice. If you did not ask for this, report that node.",
                notice.by
            ),
            notes: Vec::new(),
            commands: vec![carry_command(unit, &format!("report {}", notice.by))],
        });
    }
    for alarm in standings.alarms {
        blocks.push(Block {
            mark: Mark::Fail,
            text: "A node tried to pause the Radicle CLI's node, which rad carry ignores. Report the node that tried."
                .to_owned(),
            notes: Vec::new(),
            commands: vec![carry_command(unit, &format!("report {}", alarm.by))],
        });
    }
    if !standings.unpublished.is_empty() {
        blocks.push(Block {
            mark: Mark::Warn,
            text: "Couldn't publish a report everywhere yet, so your other nodes may still use the node it names."
                .to_owned(),
            notes: standings.unpublished.to_vec(),
            commands: Vec::new(),
        });
    }
    if !standings.queued.is_empty() {
        blocks.push(Block {
            mark: Mark::Neutral,
            text: queued_head(standings.is_node_running).to_owned(),
            notes: standings.queued.to_vec(),
            commands: Vec::new(),
        });
    }
    blocks
}

fn plural<'a>(count: usize, one: &'a str, many: &'a str) -> &'a str {
    if count == 1 { one } else { many }
}

/// One added carrier, as `list` shows it.
pub struct AddedCarrier<'a> {
    pub name: &'a str,
    pub nid: String,
    pub added: u64,
}

/// The lines of `list`. The node ID comes last and alone, so a script can take the last field.
pub fn list(style: Style, unit: Unit, carriers: &[AddedCarrier<'_>], now: u64) -> Vec<String> {
    if carriers.is_empty() {
        return vec![
            "No carrier nodes added yet. To add one, run:".to_owned(),
            format!(
                "    {}",
                style.command(&carry_command(unit, "add <NID> --name <name>"))
            ),
        ];
    }
    let names: Vec<String> = carriers
        .iter()
        .map(|carrier| fit(&state::printable(carrier.name), 32))
        .collect();
    let ages: Vec<String> = carriers
        .iter()
        .map(|carrier| format!("added {}", term::ago(carrier.added, now)))
        .collect();
    let name_width = names
        .iter()
        .map(|name| term::width(name))
        .max()
        .unwrap_or(0);
    let age_width = ages.iter().map(|age| term::width(age)).max().unwrap_or(0);
    carriers
        .iter()
        .zip(names.iter().zip(&ages))
        .map(|(carrier, (name, age))| {
            let gap = " ".repeat(name_width.saturating_sub(term::width(name)));
            let age_gap = " ".repeat(age_width.saturating_sub(term::width(age)));
            format!(
                "{}{gap}  {}{age_gap}  {}",
                style.bold(name),
                style.dim(age),
                carrier.nid
            )
        })
        .collect()
}

/// A log line as `log` shows it. The file keeps `2026-12-10 15:34 UTC info Pushed ...`, and
/// the display swaps the level word for a mark. A line it cannot read prints as it is.
pub fn log_line(style: Style, line: &str) -> String {
    let parsed = line
        .split_once(" UTC ")
        .and_then(|(time, rest)| Some((time, rest.split_once(' ')?)))
        .filter(|(_, (tag, _))| matches!(*tag, "info" | "error"));
    let Some((time, (tag, message))) = parsed else {
        return state::printable(line);
    };
    let message = state::printable(message);
    let (mark, text) = if tag == "error" {
        (style.fail_mark(), message)
    } else if message.starts_with("Pushed ") {
        (style.ok_mark(), message)
    } else {
        (" ".to_owned(), message)
    };
    format!(
        "{} {mark} {text}",
        style.dim(&state::printable(&format!("{time} UTC")))
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn merge(state: &str, said: Said) -> MergeStatus {
        MergeStatus {
            rid: "rad:z2XsFhTLvCYSEywzvRiUq8wWeggwJ".to_owned(),
            patch: "p".to_owned(),
            carrier: "n".to_owned(),
            entry: Some("e1".to_owned()),
            state: state.to_owned(),
            message: "R1 of x in rad:z from y (node z): old words".to_owned(),
            next_try: None,
            last_error: None,
            said,
        }
    }

    fn said(subject: &str, detail: &str) -> Said {
        Said {
            repo_name: Some("heartwood".to_owned()),
            subject: Some(subject.to_owned()),
            detail: Some(detail.to_owned()),
            fix: None,
            is_user_needed: false,
        }
    }

    fn input<'a>(
        status: Option<&'a Status>,
        stored: &'a [MergeStatus],
        carriers: &'a [String],
    ) -> StatusInput<'a> {
        StatusInput {
            status,
            now: 10_000,
            stored,
            carriers,
            unit: Unit::AtLogin,
            is_node_down: false,
            has_key: true,
            key_problem: KeyProblem::Absent,
            errors: &[],
            standing: &[],
        }
    }

    fn running(merges: Vec<MergeStatus>, problems: Vec<Problem>) -> Status {
        Status {
            updated: 10_000,
            is_node_running: true,
            problems,
            merges,
            ..Status::default()
        }
    }

    #[test]
    fn a_detail_ending_in_a_full_stop_gets_no_second_one_before_the_next_try() {
        let mut waiting = merge(
            "waiting",
            said(
                "R1 \"x\" from Pixel",
                "Your Radicle CLI's private key cannot sign yet. Run rad auth.",
            ),
        );
        waiting.next_try = Some(10_000 + 60);
        let status = running(vec![waiting], Vec::new());
        let carriers = ["Pixel".to_owned()];
        let report = status_of(&input(Some(&status), &[], &carriers));
        let text = report.lines.join("\n");
        assert!(!text.contains(".,"), "{text}");
        assert!(
            text.contains(
                "Your Radicle CLI's private key cannot sign yet. Run rad auth, next try in 1 min."
            ),
            "{text}"
        );
    }

    #[test]
    fn a_green_verdict_never_sits_over_a_marked_item_and_the_exit_follows_the_mark() {
        let carriers = ["Pixel".to_owned()];
        let subject = "R1 \"x\" from Pixel";
        let waiting = |flag: bool, error: Option<&str>| {
            let mut one = merge("waiting", said(subject, "Waiting"));
            one.said.is_user_needed = flag;
            one.last_error = error.map(str::to_owned);
            one
        };
        let refused = |flag: bool| {
            let mut one = merge("refused", said(subject, "Refused"));
            one.said.is_user_needed = flag;
            one
        };
        let problem = |said: Said| Problem {
            rid: "rad:z2XsFhTLvCYSEywzvRiUq8wWeggwJ".to_owned(),
            message: "m".to_owned(),
            said,
        };
        // (merges, problems, node down, carriers added, the verdict mark it must get)
        let table = [
            (vec![], vec![], false, true, "✓"),
            (vec![waiting(false, None)], vec![], false, true, "✓"),
            (vec![refused(false)], vec![], false, true, "✓"),
            (vec![waiting(true, None)], vec![], false, true, "!"),
            (
                vec![waiting(false, Some("fetch failed"))],
                vec![],
                false,
                true,
                "!",
            ),
            (vec![refused(true)], vec![], false, true, "!"),
            (vec![], vec![], true, true, "✗"),
            (vec![], vec![], false, false, "!"),
            (
                vec![],
                vec![problem(said(subject, "Moved"))],
                false,
                true,
                "✗",
            ),
        ];
        for (merges, problems, is_node_down, is_added, mark) in table {
            let status = running(merges, problems);
            let added: &[String] = if is_added { &carriers } else { &[] };
            let mut asked = input(Some(&status), &[], added);
            asked.is_node_down = is_node_down;
            let report = status_of(&asked);
            let text = report.lines.join("\n");
            assert!(report.lines[0].starts_with(mark), "{text}");
            let has_marked_item = report.lines[1..].iter().any(|line| {
                let line = line.trim_start();
                line.starts_with("! ") || line.starts_with("✗ ")
            });
            assert!(mark != "✓" || !has_marked_item, "{text}");
            assert_eq!(report.needs_user, mark != "✓", "{text}");
        }
    }

    fn status_of(input: &StatusInput<'_>) -> Report {
        status(Style::PLAIN, input)
    }

    #[test]
    fn the_command_that_brings_the_service_back_never_reinstalls_a_unit_tied_to_a_stopped_node() {
        assert_eq!(
            service_fix(Unit::Missing, true).command,
            "rad carry service install"
        );
        assert_eq!(
            service_fix(Unit::Missing, false).command,
            "rad carry service install"
        );
        assert_eq!(
            service_fix(Unit::TiedToNode, true).command,
            "systemctl --user start radicle-node"
        );
        let restart = service_fix(Unit::TiedToNode, false);
        assert_eq!(restart.command, "systemctl --user restart rad-carry");
        assert!(
            restart
                .why_stopped
                .is_some_and(|command| command.starts_with("journalctl"))
        );
        assert_eq!(
            service_fix(Unit::AtLogin, true).command,
            "systemctl --user restart rad-carry"
        );
    }

    #[test]
    fn under_the_nixos_module_every_hint_names_a_nixos_command_and_none_a_user_setup_one() {
        let mut down = input(None, &[], &[]);
        down.unit = Unit::System;
        down.is_node_down = true;
        down.has_key = false;
        let report = status_of(&down);
        let text = report.lines.join("\n");
        assert!(report.needs_user, "{text}");
        assert!(
            text.starts_with("✗ The Radicle CLI's node is stopped"),
            "{text}"
        );
        assert_eq!(
            text.matches("sudo systemctl start radicle-node").count(),
            1,
            "{text}"
        );
        // This shell never sees the service's RAD_PASSPHRASE, so it gives no key advice
        assert!(!text.contains("not reachable"), "{text}");
        assert!(!text.contains("privateKey"), "{text}");
        assert!(text.contains("sudo rad-carry-system add <NID> --name <name>"));
        for user_setup in [
            "systemctl --user",
            "rad auth",
            "rad node start",
            "service install",
            "rad carry add",
        ] {
            assert!(!text.contains(user_setup), "{user_setup} in {text}");
        }
        down.is_node_down = false;
        let text = status_of(&down).lines.join("\n");
        assert!(text.contains("sudo systemctl restart rad-carry"), "{text}");
        assert!(text.contains("journalctl -u rad-carry"), "{text}");
        assert!(!text.contains("--user"), "{text}");
    }

    #[test]
    fn a_stopped_service_names_the_fix_for_how_it_is_installed() {
        let status = Status {
            updated: 1_000,
            ..running(Vec::new(), Vec::new())
        };
        let carriers = ["Pixel".to_owned()];
        let mut stopped = input(Some(&status), &[], &carriers);
        stopped.now = 1_000 + 4 * state::HEARTBEAT.as_secs();
        let report = status_of(&stopped);
        let text = report.lines.join("\n");
        assert!(report.needs_user);
        assert!(
            text.starts_with("✗ rad carry is not running. It last ran"),
            "{text}"
        );
        assert!(text.contains("systemctl --user restart rad-carry"));
        assert!(text.contains("journalctl --user -u rad-carry"));
        assert!(!text.contains("service install"));
        // Tied to a node that is down, only starting the node's unit brings it back
        stopped.unit = Unit::TiedToNode;
        stopped.is_node_down = true;
        let text = status_of(&stopped).lines.join("\n");
        assert!(!text.contains("service install"));
        assert!(!text.contains("restart rad-carry"));
        assert_eq!(
            text.matches("systemctl --user start radicle-node").count(),
            1,
            "{text}"
        );
        assert!(!text.contains("rad carry is not running"), "{text}");
        assert!(
            text.starts_with(
                "✗ The Radicle CLI's node is stopped, so nothing is pushed. rad carry last ran"
            ),
            "{text}"
        );
        // With no unit at all, installing is the fix
        stopped.unit = Unit::Missing;
        stopped.is_node_down = false;
        let text = status_of(&stopped).lines.join("\n");
        assert!(text.contains("rad carry service install"), "{text}");
    }

    #[test]
    fn a_service_that_never_ran_with_no_unit_gets_the_setup_steps_it_still_lacks() {
        let mut first = input(None, &[], &[]);
        first.unit = Unit::Missing;
        let text = status_of(&first).lines.join("\n");
        assert!(text.contains("rad carry is not set up yet."));
        assert!(text.contains("1. Add your carrier node."));
        assert!(text.contains("2. Run rad carry as a service"));
        let carriers = ["Pixel".to_owned()];
        let mut added = input(None, &[], &carriers);
        added.unit = Unit::Missing;
        let text = status_of(&added).lines.join("\n");
        assert!(text.contains("1. Run rad carry as a service"), "{text}");
        assert!(!text.contains("Add your carrier node"));
    }

    #[test]
    fn where_there_is_no_systemd_the_hint_is_to_run_it_and_never_a_unit_command() {
        let carriers = ["Pixel".to_owned()];
        let never_ran = input(None, &[], &carriers);
        let last = running(Vec::new(), Vec::new());
        let mut stopped = input(Some(&last), &[], &carriers);
        stopped.now = last.updated + 4 * state::HEARTBEAT.as_secs();
        for mut shown in [never_ran, stopped] {
            for is_node_down in [false, true] {
                shown.unit = Unit::Manual;
                shown.is_node_down = is_node_down;
                shown.has_key = false;
                let text = status_of(&shown).lines.join("\n");
                assert!(text.contains("rad carry run"), "{text}");
                for absent in ["systemctl", "journalctl", "service"] {
                    assert!(!text.contains(absent), "{absent}: {text}");
                }
            }
        }
    }

    #[test]
    fn a_stopped_service_shows_what_storage_has_with_the_last_error_it_recorded() {
        let mut recorded = merge("waiting", said("R1 \"x\" from Pixel", "Not fetched yet"));
        recorded.last_error = Some("push refused".to_owned());
        let status = Status {
            updated: 1_000,
            ..running(vec![recorded], Vec::new())
        };
        let stored = [merge(
            "waiting",
            said(
                "R1 \"x\" from Pixel",
                "Ready to push once rad carry has read every report and fetched",
            ),
        )];
        let carriers = ["Pixel".to_owned()];
        let mut stopped = input(Some(&status), &stored, &carriers);
        stopped.now = 1_000 + 4 * state::HEARTBEAT.as_secs();
        let text = status_of(&stopped).lines.join("\n");
        assert!(text.contains("Ready to push once rad carry has read every report and fetched."));
        assert!(!text.contains("Not fetched yet"));
        assert!(text.contains("Last error, when rad carry last ran: push refused"));
    }

    #[test]
    fn a_peer_written_title_prints_without_its_control_characters() {
        let hostile = merge(
            "waiting",
            said("R1 \"a\u{1b}[2Jb\" from Pixel", "Not fetched yet\u{7}"),
        );
        let status = running(vec![hostile], Vec::new());
        let carriers = ["Pixel".to_owned()];
        let text = status_of(&input(Some(&status), &[], &carriers))
            .lines
            .join("\n");
        assert!(!text.contains('\u{1b}'));
        assert!(!text.contains('\u{7}'));
        assert!(text.contains("\\u{1b}[2J"));
    }

    #[test]
    fn a_push_that_went_wrong_shows_once_and_keeps_the_service_verdict_red() {
        let subject = "R1 \"x\" from Pixel";
        let problem_said = said(
            subject,
            "Main moved without a signature and the node stopped, so it was left as is",
        );
        let problem = Problem {
            rid: "rad:z2XsFhTLvCYSEywzvRiUq8wWeggwJ".to_owned(),
            message: "log words".to_owned(),
            said: problem_said.clone(),
        };
        let mut pushed = merge("pushed", problem_said);
        pushed.said.detail = None;
        pushed.said.subject = Some(subject.to_owned());
        let status = running(vec![pushed], vec![problem]);
        let carriers = ["Pixel".to_owned()];
        let report = status_of(&input(Some(&status), &[], &carriers));
        let text = report.lines.join("\n");
        assert!(report.needs_user);
        assert!(
            text.starts_with("✗ rad carry is running for Pixel."),
            "{text}"
        );
        assert_eq!(text.matches("R1 \"x\" from Pixel").count(), 1, "{text}");
        assert!(!text.contains("Done"));
        // A merge of the same subject that waits for something else still shows beside it
        let mut key_wait = merge(
            "waiting",
            said(subject, "Your Radicle CLI's private key cannot sign yet"),
        );
        key_wait.said.fix = Some("rad auth".to_owned());
        key_wait.said.is_user_needed = true;
        let status = running(
            vec![key_wait],
            vec![Problem {
                rid: "rad:z2XsFhTLvCYSEywzvRiUq8wWeggwJ".to_owned(),
                message: "log words".to_owned(),
                said: said(subject, "Main moved without a signature"),
            }],
        );
        let text = status_of(&input(Some(&status), &[], &carriers))
            .lines
            .join("\n");
        assert_eq!(text.matches("R1 \"x\" from Pixel").count(), 2, "{text}");
        assert!(text.contains("rad auth"), "{text}");
        assert!(
            text.starts_with("✗ rad carry is running for Pixel. 2 below need you."),
            "{text}"
        );
    }

    #[test]
    fn a_healthy_service_prints_one_line() {
        let status = running(Vec::new(), Vec::new());
        let carriers = ["Pixel".to_owned()];
        let report = status_of(&input(Some(&status), &[], &carriers));
        assert_eq!(
            report.lines,
            vec!["✓ rad carry is running for Pixel. Nothing waits."]
        );
        assert!(!report.needs_user);
    }

    #[test]
    fn list_puts_the_node_id_last_and_log_swaps_the_level_word_for_a_mark() {
        let rows = list(
            Style::PLAIN,
            Unit::AtLogin,
            &[
                AddedCarrier {
                    name: "Pixel",
                    nid: "z6Mka".to_owned(),
                    added: 0,
                },
                AddedCarrier {
                    name: "Phone",
                    nid: "z6Mkb".to_owned(),
                    added: 0,
                },
            ],
            3 * 86_400,
        );
        assert_eq!(rows[0], "Pixel  added 3 days ago  z6Mka");
        assert_eq!(rows[1], "Phone  added 3 days ago  z6Mkb");
        assert_eq!(
            log_line(Style::PLAIN, "2026-12-10 15:34 UTC info Pushed R1 of x"),
            "2026-12-10 15:34 UTC ✓ Pushed R1 of x"
        );
        assert_eq!(
            log_line(Style::PLAIN, "2026-12-10 15:36 UTC error boom"),
            "2026-12-10 15:36 UTC ✗ boom"
        );
        assert_eq!(
            log_line(Style::PLAIN, "no time\u{1b}[2J"),
            "no time\\u{1b}[2J"
        );
    }
    /// A repo no other node has keeps every push waiting for good, so status names it and the
    /// command, while a repo unread for another reason gets no command that would not help it.
    #[test]
    fn a_repo_no_other_node_has_is_named_with_the_command_that_ends_the_wait() {
        let (alone, other) = (
            "rad:z2XsFhTLvCYSEywzvRiUq8wWeggwJ",
            "rad:z3gqcJUoA1n9HaHKufZs5FCSGazv5",
        );
        let sweep = state::Sweep::Unread {
            rids: vec![alone.to_owned(), other.to_owned()],
            seeds: Default::default(),
            unpublished: vec![alone.to_owned()],
        };
        let blocks = standing_blocks(
            Unit::AtLogin,
            &Standings {
                paused: &[],
                reported: &[],
                signed: &[],
                queued: &[],
                unpublished: &[],
                is_node_running: true,
                notices: &[],
                alarms: &[],
                sweep: Some(&sweep),
                stalled: None,
                now: 0,
            },
        );
        assert_eq!(blocks[0].mark, Mark::Fail);
        assert!(
            blocks[0].notes[0].starts_with(alone)
                && blocks[0].notes[0].contains(&format!("`rad unseed {alone}`")),
            "{:?}",
            blocks[0].notes
        );
        assert_eq!(blocks[0].notes[1], other);
    }
}

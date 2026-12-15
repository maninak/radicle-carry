//! The service loop: a pass over storage at start, then node events and retries (CM-14).

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::mpsc::{self, RecvTimeoutError};
use std::thread;
use std::time::{Duration, Instant};

use radicle::Profile;
use radicle::cob::patch::PatchId;
use radicle::git::Oid;
use radicle::identity::RepoId;
use radicle::node::{Event, Handle as _, Node, NodeId};
use radicle::storage::{ReadRepository as _, ReadStorage as _};

use crate::carried::{self, Carried};
use crate::config::{self, Carrier};
use crate::error::Error;
use crate::node::{self, Fetched, Seeding};
use crate::push::{self, AfterPush};
use crate::rule::{self, Fetch, Listing, Refusal, Verdict, Wait};
use crate::service::{self, Unit};
use crate::state::{self, Level, MergeStatus, Problem, Said};
use crate::view;

/// The waits before each retry of a merge that cannot be pushed yet, the last repeating.
const BACKOFF: [Duration; 6] = [
    Duration::from_secs(30),
    Duration::from_secs(60),
    Duration::from_secs(120),
    Duration::from_secs(240),
    Duration::from_secs(480),
    Duration::from_secs(900),
];

/// How long the listener waits for an event before it checks the socket is still there.
const LISTEN_TIMEOUT: Duration = Duration::from_secs(60);

enum Message {
    Connected,
    Disconnected,
    Event(Event),
}

/// What woke a pass over a repo.
#[derive(Debug, Clone)]
enum Wake {
    /// The start pass, or a reconnect to the node.
    Start,
    /// A fetch changed these refs.
    Changed(BTreeSet<String>),
    /// A retry fell due.
    Timer,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
struct Key {
    rid: RepoId,
    patch: PatchId,
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum State {
    Waiting,
    Pushed,
    UpToDate,
    Refused,
    /// The patch is merged, so the merge needs no word in the log or the status.
    Done,
}

impl State {
    /// The word the status file keeps.
    fn name(&self) -> &'static str {
        match self {
            State::Waiting => "waiting",
            State::Pushed => "pushed",
            State::UpToDate => "up-to-date",
            State::Refused => "refused",
            State::Done => "done",
        }
    }
}

struct Tracked {
    carried: Carried,
    state: State,
    message: String,
    said: Said,
    /// The next retry, by its step in `BACKOFF`, for a merge that waits.
    retry: Option<(usize, Instant)>,
    last_error: Option<String>,
}

/// The status of a merge only a node that is not added carries: the node, the log's line and the
/// status's own words.
type NotAddedMerge = (NodeId, String, Said);

struct Service {
    profile: Profile,
    dir: PathBuf,
    /// How this service runs, which decides the commands its messages name.
    unit: Unit,
    is_node_running: bool,
    tracked: BTreeMap<Key, Tracked>,
    /// The status line of each merge only a node that is not added carries, never pushed (CM-12).
    not_added: BTreeMap<Key, NotAddedMerge>,
    not_added_memo: HashMap<RepoId, carried::NotAddedMemo>,
    /// Pushes that went wrong, kept until a later push in that repo is clean, and across
    /// restarts through the status file.
    problems: Vec<Problem>,
}

/// Runs the service until the node's event thread stops.
pub fn run(profile: Profile) -> Result<(), Error> {
    let dir = config::dir(profile.home.path());
    let (sender, receiver) = mpsc::channel();
    let socket = profile.home.socket_from_env();
    thread::spawn(move || listen(&socket, &sender));
    let problems = state::read_status(&dir)
        .map(|status| status.problems)
        .unwrap_or_default();
    let mut service = Service {
        profile,
        dir,
        unit: service::unit_from_env(),
        is_node_running: false,
        tracked: BTreeMap::new(),
        not_added: BTreeMap::new(),
        not_added_memo: HashMap::new(),
        problems,
    };
    state::log(&service.dir, Level::Info, "rad carry started");
    // Said once at start and as an error, so a key the service cannot use (a wrong passphrase
    // most of all, which the start check lets through) shows in the journal before a merge
    // arrives. It changes nothing else: each merge still waits for the key on its own.
    if let Err(error) = service.profile.signer() {
        state::log(
            &service.dir,
            Level::Error,
            &no_key_line(
                view::key_fix(
                    service.unit,
                    service::key_problem_from_env(&service.profile),
                ),
                &error.to_string(),
            ),
        );
    }
    // The start pass runs whether or not the node answers, so a merge that arrived while rad
    // carry was down shows as waiting, and the running check alone stops its write
    service.pass_all();
    service.write_status();
    loop {
        // The heartbeat bounds the wait, so the status file's age tells `rad carry status`
        // whether the service still runs
        let timeout = service.next_due().map_or(state::HEARTBEAT, |due| {
            due.saturating_duration_since(Instant::now())
                .min(state::HEARTBEAT)
        });
        match receiver.recv_timeout(timeout) {
            Ok(Message::Connected) => service.pass_all(),
            Ok(Message::Disconnected) => {
                service.is_node_running = false;
                state::log(&service.dir, Level::Error, &node::not_running(service.unit));
            }
            Ok(Message::Event(Event::RefsFetched { rid, updated, .. })) => {
                let changed: BTreeSet<String> = updated
                    .iter()
                    .filter(|update| !update.is_skipped())
                    .map(|update| update.name().to_string())
                    .collect();
                // A fetch that changed nothing still emits the event, and wakes nothing
                if !changed.is_empty() {
                    service.pass_repo(rid, &Wake::Changed(changed));
                }
            }
            Ok(Message::Event(_)) => continue,
            Err(RecvTimeoutError::Timeout) => {
                let due: BTreeSet<RepoId> = service
                    .tracked
                    .iter()
                    .filter(|(_, tracked)| {
                        tracked.retry.is_some_and(|(_, due)| due <= Instant::now())
                    })
                    .map(|(key, _)| key.rid)
                    .collect();
                for rid in due {
                    service.pass_repo(rid, &Wake::Timer);
                }
            }
            Err(RecvTimeoutError::Disconnected) => {
                return Err(Error::msg(
                    "listening to the node",
                    "the event thread stopped",
                ));
            }
        }
        service.write_status();
    }
}

/// What start logs when the key cannot sign, with the fix a waiting merge names later.
fn no_key_line(fix: view::KeyFix, error: &str) -> String {
    let step = match fix {
        view::KeyFix::Command(command) => format!("Run {command}"),
        view::KeyFix::Instruction(step) => step.to_owned(),
    };
    format!("The key cannot sign yet, so nothing is pushed. {step}. ({error})")
}

/// Forwards the node's events, and says when the node comes and goes.
fn listen(socket: &Path, sender: &mpsc::Sender<Message>) {
    let mut connected = false;
    loop {
        let node = Node::new(socket);
        if let Ok(events) = node.subscribe(LISTEN_TIMEOUT) {
            if !connected && sender.send(Message::Connected).is_err() {
                return;
            }
            connected = true;
            for event in events {
                match event {
                    Ok(event) => {
                        if sender.send(Message::Event(event)).is_err() {
                            return;
                        }
                    }
                    // A quiet node, or an event kind this build does not know
                    Err(
                        radicle::node::Error::TimedOut | radicle::node::Error::InvalidJson { .. },
                    ) => {}
                    Err(radicle::node::Error::Io(err))
                        if matches!(
                            err.kind(),
                            std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
                        ) => {}
                    Err(_) => break,
                }
            }
        }
        // The stream ended: the node stopped, or will answer a fresh subscribe
        if !node.is_running() {
            if connected && sender.send(Message::Disconnected).is_err() {
                return;
            }
            connected = false;
        }
        thread::sleep(Duration::from_secs(5));
    }
}

/// The repos in storage, by their directory names.
fn repos(storage: &Path) -> Vec<RepoId> {
    let Ok(entries) = fs::read_dir(storage) else {
        return Vec::new();
    };
    entries
        .filter_map(|entry| {
            let name = entry.ok()?.file_name();
            format!("rad:{}", name.to_str()?).parse().ok()
        })
        .collect()
}

impl Service {
    fn next_due(&self) -> Option<Instant> {
        self.tracked
            .values()
            .filter_map(|tracked| tracked.retry.map(|(_, due)| due))
            .min()
    }

    /// The added carriers and the removed ones. A config that fails to read adds none.
    fn carriers(&self) -> (Vec<Carrier>, Vec<NodeId>) {
        match config::load(&self.dir) {
            Ok(config) => (config.carriers, config.removed),
            Err(err) => {
                state::log(&self.dir, Level::Error, &err.to_string());
                (Vec::new(), Vec::new())
            }
        }
    }

    fn pass_all(&mut self) {
        for rid in repos(self.profile.storage.path()) {
            self.pass_repo(rid, &Wake::Start);
        }
    }

    /// Judges again every added carrier's merges in `rid`.
    fn pass_repo(&mut self, rid: RepoId, wake: &Wake) {
        self.is_node_running = node::running(&self.profile).is_some();
        let (carriers, removed) = self.carriers();
        let added: BTreeSet<NodeId> = carriers.iter().map(|carrier| carrier.nid).collect();
        self.tracked
            .retain(|key, tracked| key.rid != rid || added.contains(&tracked.carried.carrier));
        let memo = self.not_added_memo.entry(rid).or_default();
        let mut errors = Vec::new();
        let found = discover(&self.profile, rid, &carriers, &removed, memo, &mut errors);
        for error in errors {
            state::log(&self.dir, Level::Error, &error);
        }
        let Some(Discovered {
            found,
            held_back,
            not_added,
            default_branch,
        }) = found
        else {
            return;
        };
        let lines: BTreeMap<Key, NotAddedMerge> = not_added
            .into_iter()
            .filter(|carried| !found.contains_key(&carried.patch))
            .filter_map(|carried| {
                let (line, said) = not_added_line(&self.profile, self.unit, rid, &carried)?;
                let key = Key {
                    rid,
                    patch: carried.patch,
                };
                Some((key, (carried.carrier, line, said)))
            })
            .collect();
        self.not_added.retain(|key, (_, line, _)| {
            key.rid != rid || lines.get(key).is_some_and(|(_, new, _)| new == line)
        });
        for (key, not_added) in lines {
            if !self.not_added.contains_key(&key) {
                state::log(&self.dir, Level::Info, &not_added.1);
                self.not_added.insert(key, not_added);
            }
        }
        let repo_name = repo_name(&self.profile, rid);
        for (patch, (carried, carrier)) in held_back {
            if found.contains_key(&patch) {
                continue;
            }
            self.record(
                Key { rid, patch },
                carried,
                held_back_outcome(&carrier, patch, rid, repo_name.clone()),
                0,
            );
        }
        for (carried, carrier) in found.into_values() {
            let key = Key {
                rid,
                patch: carried.patch,
            };
            let reset = match wake {
                Wake::Changed(changed) => changed.iter().any(|name| {
                    name.ends_with(&format!("/refs/cobs/xyz.radicle.patch/{}", carried.patch))
                        || Some(name) == default_branch.as_ref()
                        || added
                            .iter()
                            .any(|nid| name.starts_with(&format!("refs/namespaces/{nid}/")))
                }),
                Wake::Start | Wake::Timer => false,
            };
            self.judge(key, carried, &carrier, reset);
        }
    }

    /// Judges one carried merge and pushes it when the rule says so. A merge waiting on its
    /// backoff fetches nothing until the retry falls due or an event resets it (CM-14).
    fn judge(&mut self, key: Key, carried: Carried, carrier: &Carrier, reset: bool) {
        // A newer Merge of the same patch replaces the tracked one and starts it afresh
        let known = self
            .tracked
            .get(&key)
            .filter(|tracked| tracked.carried == carried);
        let is_due = match known.and_then(|tracked| tracked.retry) {
            Some((_, due)) => reset || due <= Instant::now(),
            None => true,
        };
        let step = known
            .and_then(|tracked| tracked.retry)
            .map_or(0, |(step, _)| if reset { 0 } else { step + 1 });

        // Judged from storage even while the node is stopped, so a pushed or refused merge
        // reads as such. Only the fetch and the write need the node, and they ask it.
        let Some(outcome) = self.attempt(&key, &carried, carrier, is_due) else {
            // A due merge that no longer evaluates, or whose repo is no longer seeded, is
            // dropped, because a retry left in the past would fire on every turn of the loop
            if is_due {
                self.tracked.remove(&key);
            }
            return;
        };
        self.record(key, carried, outcome, step);
    }

    /// Keeps `outcome` as the merge's state and logs it when its message changed.
    fn record(&mut self, key: Key, carried: Carried, outcome: Outcome, step: usize) {
        let retry = match outcome.retry {
            Retry::Backoff => {
                let step = step.min(BACKOFF.len() - 1);
                Some((step, Instant::now() + BACKOFF[step]))
            }
            Retry::No => None,
        };
        let changed = self
            .tracked
            .get(&key)
            .is_none_or(|tracked| tracked.message != outcome.message);
        if changed && outcome.state != State::Done {
            state::log(&self.dir, outcome.level, &outcome.message);
        }
        let rid = key.rid.to_string();
        let problems = self.problems.len();
        match outcome.mark {
            Mark::Clean => self.problems.retain(|problem| problem.rid != rid),
            Mark::Problem => {
                let problem = Problem {
                    rid,
                    message: outcome.message.clone(),
                    said: outcome.said.clone(),
                };
                if !self.problems.contains(&problem) {
                    self.problems.push(problem);
                }
            }
            Mark::None => {}
        }
        let problems_changed = self.problems.len() != problems;
        self.tracked.insert(
            key,
            Tracked {
                carried,
                state: outcome.state,
                message: outcome.message,
                said: outcome.said,
                retry,
                last_error: outcome.error,
            },
        );
        // Written at once, not at the end of the pass, because a stop in between (systemctl
        // stop) would lose a problem the log already named
        if problems_changed {
            self.write_status();
        }
    }

    /// The outcome of one try, `None` when the merge waits on its backoff and is not due.
    fn attempt(
        &self,
        key: &Key,
        carried: &Carried,
        carrier: &Carrier,
        is_due: bool,
    ) -> Option<Outcome> {
        let rid = key.rid;
        let who = who(carrier);
        let (scope, name) = match judge_local(&self.profile, self.unit, rid, carried, &who) {
            Local::Drop => return None,
            Local::Settled(outcome) => return Some(outcome),
            Local::Open { scope, name, .. } => (scope, name),
        };
        if let Some(wait) = rule::judge_before_fetch(Listing::Added, scope) {
            if !is_due {
                return None;
            }
            return Some(Outcome::wait(
                format!("{name}: {}", wait_message(&name, wait, rid)),
                wait_said(&name, wait, rid, &carried.carrier),
                None,
                Retry::Backoff,
            ));
        }
        if !is_due {
            return None;
        }
        let Some(mut node) = node::running(&self.profile) else {
            return Some(Outcome::node_stopped(&name));
        };
        // A fetch that reached no node leaves the storage view as it was, so the rule's
        // `no-fetch` wait decides, and the reason it failed goes with it
        let (fetch, fetch_error) = match node::fetch(&mut node, &self.profile, rid) {
            Ok(Fetched::Reached) => (Fetch::Reached(Vec::new()), None),
            Ok(Fetched::NoNode { asked, last_error }) => (
                Fetch::NoNode,
                Some(last_error.unwrap_or_else(|| format!("{asked} connected seeds"))),
            ),
            Err(err) => return Some(Outcome::error(Some(&name), &err, Retry::Backoff)),
        };
        // The fetch may have brought a newer revision, so the rule runs on a fresh read
        let (facts, about) = match read_facts(&self.profile, rid, carried) {
            Ok(Some(read)) => read,
            Ok(None) => return None,
            Err(err) => return Some(Outcome::error(Some(&name), &err, Retry::Backoff)),
        };
        let name = self::name(&about, self.unit, rid, &who);
        let verdict = verdict(&self.profile, rid, |objects| {
            rule::judge_carried(Listing::Added, scope, fetch, facts, objects)
        });
        match verdict {
            Ok(Verdict::Push) => Some(self.push(rid, carried, &name)),
            Ok(Verdict::Wait(wait)) => Some(wait_outcome(
                wait,
                &name,
                rid,
                &carried.carrier,
                about.canonical_error.as_deref(),
                fetch_error,
            )),
            Ok(verdict) => Some(Outcome::settled(&verdict, &name, rid, &carried.carrier)),
            Err(err) => Some(Outcome::error(Some(&name), &err, Retry::Backoff)),
        }
    }

    fn push(&self, rid: RepoId, carried: &Carried, name: &Name) -> Outcome {
        if let Err(error) = self.profile.signer() {
            let (line, said) =
                match view::key_fix(self.unit, service::key_problem_from_env(&self.profile)) {
                    view::KeyFix::Command(command) => (
                        format!("{name}: waiting for the key. Run {command}."),
                        said(name, "Waiting for the key", Some(command)),
                    ),
                    view::KeyFix::Instruction(step) => (
                        format!("{name}: waiting for the key. {step}."),
                        Said {
                            is_user_needed: true,
                            ..said(name, &format!("Waiting for the key. {step}"), None)
                        },
                    ),
                };
            return Outcome::wait(line, said, Some(error.to_string()), Retry::Backoff);
        }
        // The node is asked again right before the write, as the fetch may have taken a while
        if node::running(&self.profile).is_none() {
            return Outcome::node_stopped(name);
        }
        // The scope too, as `rad seed --scope followed` may have run during the fetch
        match node::seeding(&self.profile, &rid) {
            Ok(Seeding::Seeded(rule::Scope::All)) => {}
            Ok(Seeding::Seeded(rule::Scope::Followed)) => {
                return Outcome::wait(
                    format!("{name}: {}", wait_message(name, Wait::ScopeFollowed, rid)),
                    wait_said(name, Wait::ScopeFollowed, rid, &carried.carrier),
                    None,
                    Retry::Backoff,
                );
            }
            Ok(Seeding::NotSeeded) => {
                return Outcome::wait(
                    format!("{name}: {rid} is no longer seeded"),
                    said(name, "Your node no longer seeds this repository", None),
                    None,
                    Retry::No,
                );
            }
            Err(err) => return Outcome::error(Some(name), &err, Retry::Backoff),
        }
        // Logged before the push, so a stop part way through still leaves a record of it
        state::log(&self.dir, Level::Info, &pushing_message(name));
        let pushed = match push::push(&self.profile, &self.dir, rid, carried) {
            Ok(pushed) => pushed,
            Err(err) => return Outcome::error(Some(name), &err, Retry::Backoff),
        };
        let branch = &name.branch;
        match pushed {
            AfterPush::Pushed => Outcome::pushed(name),
            AfterPush::PushedWithoutMerge => Outcome {
                state: State::Pushed,
                level: Level::Error,
                message: format!(
                    "{name}: the {branch} branch moved to the revision's head but no Merge by this node's key was written"
                ),
                said: said(
                    name,
                    &format!(
                        "The {branch} branch moved to the revision's head, but no Merge by this node's key was written"
                    ),
                    None,
                ),
                error: None,
                retry: Retry::No,
                mark: Mark::Problem,
            },
            AfterPush::NotMoved { push_error } => Outcome {
                state: State::Waiting,
                level: Level::Error,
                message: format!("{name}: the push did not move the {branch} branch"),
                said: said(
                    name,
                    &format!("The push did not move the {branch} branch"),
                    None,
                ),
                error: push_error,
                retry: Retry::Backoff,
                mark: Mark::None,
            },
            AfterPush::Restored { push_error } => Outcome {
                state: State::Waiting,
                level: Level::Error,
                message: format!(
                    "{name}: the {branch} branch moved unsigned, so it was put back to its signed value"
                ),
                said: said(
                    name,
                    &format!(
                        "The {branch} branch moved without a signature, so it was put back to its signed value"
                    ),
                    None,
                ),
                error: push_error,
                retry: Retry::Backoff,
                mark: Mark::None,
            },
            AfterPush::LeftUnsigned { reason } => Outcome {
                state: State::Waiting,
                level: Level::Error,
                message: format!(
                    "{name}: the {branch} branch moved unsigned and {reason}, left as is"
                ),
                said: said(
                    name,
                    &format!(
                        "The {branch} branch moved without a signature and {reason}, so it was left as is"
                    ),
                    None,
                ),
                error: None,
                retry: Retry::No,
                mark: Mark::Problem,
            },
            AfterPush::MovedElsewhere { to } => Outcome {
                state: State::Waiting,
                level: Level::Error,
                message: format!(
                    "{name}: the push moved the {branch} branch to {to}, not to the merge's commit"
                ),
                said: said(
                    name,
                    &format!(
                        "The push moved the {branch} branch to {to}, not to the merge's commit"
                    ),
                    None,
                ),
                error: None,
                retry: Retry::No,
                mark: Mark::Problem,
            },
        }
    }

    fn write_status(&self) {
        let not_added = self
            .not_added
            .iter()
            .map(|(key, (carrier, line, said))| MergeStatus {
                rid: key.rid.to_string(),
                patch: key.patch.to_string(),
                carrier: carrier.to_string(),
                // A not-added merge records no error, so status has none to match to its Merge
                entry: None,
                state: "waiting".to_owned(),
                message: line.clone(),
                next_try: None,
                last_error: None,
                said: said.clone(),
            });
        let merges = self
            .tracked
            .iter()
            .filter(|(_, tracked)| tracked.state != State::Done)
            .map(|(key, tracked)| MergeStatus {
                rid: key.rid.to_string(),
                patch: key.patch.to_string(),
                carrier: tracked.carried.carrier.to_string(),
                entry: Some(tracked.carried.entry.to_string()),
                state: tracked.state.name().to_owned(),
                message: tracked.message.clone(),
                next_try: tracked.retry.map(|(_, due)| {
                    state::now() + due.saturating_duration_since(Instant::now()).as_secs()
                }),
                last_error: tracked.last_error.clone(),
                said: tracked.said.clone(),
            })
            .chain(not_added)
            .collect();
        state::write_status(
            &self.dir,
            &state::Status {
                updated: state::now(),
                is_node_running: self.is_node_running,
                problems: self.problems.clone(),
                merges,
            },
        );
    }
}

/// What storage holds for one repo's carried merges.
struct Discovered {
    /// One merge per patch, the newest across the added carriers.
    found: BTreeMap<PatchId, (Carried, Carrier)>,
    held_back: BTreeMap<PatchId, (Carried, Carrier)>,
    not_added: Vec<Carried>,
    default_branch: Option<String>,
}

/// Reads `rid`'s carried merges from storage, the one reading the service's pass and `rad carry
/// status` share. A read that fails is pushed to `errors` and the rest goes on. `None` when the
/// repo cannot be opened.
fn discover(
    profile: &Profile,
    rid: RepoId,
    carriers: &[Carrier],
    removed: &[NodeId],
    memo: &mut carried::NotAddedMemo,
    errors: &mut Vec<String>,
) -> Option<Discovered> {
    let user = *profile.id();
    let repo = profile.storage.repository(rid).ok()?;
    // One merge per patch, the newest across the added carriers. Two carriers often hold the
    // same Merge, as each COB change takes every tip it saw as a parent, and judging it
    // once per carrier would restart its backoff on every pass.
    let mut found: BTreeMap<PatchId, (Carried, Carrier)> = BTreeMap::new();
    let mut held_back: BTreeMap<PatchId, (Carried, Carrier)> = BTreeMap::new();
    let mut stops = HashMap::new();
    for carrier in carriers {
        let read = carried::find(&repo, &carrier.nid, &user, removed, &mut stops);
        let read = match read {
            Ok(read) => read,
            Err(err) => {
                errors.push(format!("{rid}: {err}"));
                continue;
            }
        };
        for merge in read.held_back {
            held_back
                .entry(merge.patch)
                .or_insert_with(|| (merge, carrier.clone()));
        }
        for merge in read.merges {
            let is_newest = match found.get(&merge.patch) {
                Some((known, _)) => match carried::is_newer(&repo, &merge, known) {
                    Ok(is_newer) => is_newer,
                    Err(err) => {
                        errors.push(format!("{rid}: {err}"));
                        false
                    }
                },
                None => true,
            };
            if is_newest {
                found.insert(merge.patch, (merge, carrier.clone()));
            }
        }
    }
    let known: BTreeSet<NodeId> = carriers
        .iter()
        .map(|carrier| carrier.nid)
        .chain(removed.iter().copied())
        .collect();
    let not_added = match carried::find_not_added(&repo, &user, &known, removed, memo) {
        Ok(not_added) => not_added,
        Err(err) => {
            errors.push(format!("{rid}: {err}"));
            Vec::new()
        }
    };
    let default_branch = repo
        .default_branch()
        .map(|branch| format!("refs/namespaces/{user}/{branch}"))
        .ok();
    Some(Discovered {
        found,
        held_back,
        not_added,
        default_branch,
    })
}

/// The outcome of a rule wait, as the line and level the log gives it.
fn wait_outcome(
    wait: Wait,
    name: &Name,
    rid: RepoId,
    carrier: &NodeId,
    canonical_error: Option<&str>,
    fetch_error: Option<String>,
) -> Outcome {
    let mut said = wait_said(name, wait, rid, carrier);
    let message = match (canonical_error, wait) {
        // The read failure is the reason, so it goes into the line itself
        (Some(error), Wait::NoBase) => {
            said.detail = said.detail.map(|detail| format!("{detail} ({error})"));
            format!("{name}: {} ({error})", wait_message(name, wait, rid))
        }
        _ => format!("{name}: {}", wait_message(name, wait, rid)),
    };
    let level = match wait {
        Wait::NoBase => Level::Error,
        _ => Level::Info,
    };
    Outcome {
        level,
        ..Outcome::wait(message, said, fetch_error, Retry::Backoff)
    }
}

fn held_back_outcome(
    carrier: &Carrier,
    patch: PatchId,
    rid: RepoId,
    repo_name: Option<String>,
) -> Outcome {
    Outcome {
        state: State::Refused,
        level: Level::Error,
        message: held_back_message(carrier, patch, rid),
        said: Said {
            repo_name,
            subject: None,
            detail: Some(format!(
                "A merge of patch {} from {} is held back, because a removed carrier's history holds it. If you made this merge, sign it again on an added carrier to push it",
                &patch.to_string()[..8],
                who(carrier).short
            )),
            fix: None,
            is_user_needed: false,
        },
        error: None,
        retry: Retry::No,
        mark: Mark::None,
    }
}

fn held_back_message(carrier: &Carrier, patch: PatchId, rid: RepoId) -> String {
    format!(
        "{}: a Merge of patch {} in {rid} is held back, because a removed carrier's history holds it. If you signed it on an added carrier, sign it again there to push it.",
        who(carrier).log,
        &patch.to_string()[..8],
    )
}

/// What storage alone says of one merge from an added carrier, before any fetch.
enum Local {
    /// Not worth a word, as the repo is not seeded or the merge no longer evaluates.
    Drop,
    /// Settled, or failed to read.
    Settled(Outcome),
    /// Could still be pushed, once a fetch and the scope allow.
    Open {
        scope: rule::Scope,
        name: Name,
        verdict: Verdict<Oid>,
        /// Why the canonical head could not be read, for the `no-base` wait's line.
        canonical_error: Option<String>,
    },
}

/// The first half of a try, which reads storage only: no fetch, no write.
fn judge_local(profile: &Profile, unit: Unit, rid: RepoId, carried: &Carried, who: &Who) -> Local {
    let scope = match node::seeding(profile, &rid) {
        Ok(Seeding::Seeded(scope)) => scope,
        Ok(Seeding::NotSeeded) => return Local::Drop,
        Err(err) => return Local::Settled(Outcome::error(None, &err, Retry::Backoff)),
    };
    let (facts, about) = match read_facts(profile, rid, carried) {
        Ok(Some(read)) => read,
        Ok(None) => return Local::Drop,
        Err(err) => return Local::Settled(Outcome::error(None, &err, Retry::Backoff)),
    };
    let name = name(&about, unit, rid, who);
    // Judging on the local view first spares a fetch for a merge that cannot be pushed anyway,
    // and lets a merged one read as done. A stale view under scope followed lacks only
    // newer facts, so what it settles holds, and what it would push waits on the scope.
    // A missing base waits on the fetch too, as it may bring the canonical head
    match verdict(profile, rid, |objects| rule::judge(&facts, objects)) {
        Ok(verdict @ (Verdict::Push | Verdict::Wait(Wait::MissingCommit | Wait::NoBase))) => {
            Local::Open {
                scope,
                name,
                verdict,
                canonical_error: about.canonical_error,
            }
        }
        Ok(Verdict::UpToDate) => Local::Settled(up_to_date(profile, rid, &name, &carried.carrier)),
        Ok(verdict) => Local::Settled(Outcome::settled(&verdict, &name, rid, &carried.carrier)),
        Err(err) => Local::Settled(Outcome::error(Some(&name), &err, Retry::Backoff)),
    }
}

/// The status of every merge storage holds, as `rad carry status` shows them while the service
/// is down. It judges with `judge_local` as the service does, so no second rule decides, and
/// reads your carriers as they are now.
pub fn stored_merges(profile: &Profile, unit: Unit, errors: &mut Vec<String>) -> Vec<MergeStatus> {
    let dir = config::dir(profile.home.path());
    let (carriers, removed) = match config::load(&dir) {
        Ok(config) => (config.carriers, config.removed),
        Err(err) => {
            errors.push(err.to_string());
            (Vec::new(), Vec::new())
        }
    };
    let mut merges = Vec::new();
    for rid in repos(profile.storage.path()) {
        let mut memo = carried::NotAddedMemo::default();
        let Some(found) = discover(profile, rid, &carriers, &removed, &mut memo, errors) else {
            continue;
        };
        let status = |carried: &Carried, outcome: &Outcome| MergeStatus {
            rid: rid.to_string(),
            patch: carried.patch.to_string(),
            carrier: carried.carrier.to_string(),
            entry: Some(carried.entry.to_string()),
            state: outcome.state.name().to_owned(),
            message: outcome.message.clone(),
            next_try: None,
            last_error: outcome.error.clone(),
            said: outcome.said.clone(),
        };
        for (patch, (carried, carrier)) in &found.held_back {
            if found.found.contains_key(patch) {
                continue;
            }
            let outcome = held_back_outcome(carrier, *patch, rid, repo_name(profile, rid));
            merges.push(status(carried, &outcome));
        }
        for (carried, carrier) in found.found.values() {
            let who = who(carrier);
            let outcome = match judge_local(profile, unit, rid, carried, &who) {
                Local::Drop => continue,
                Local::Settled(outcome) => outcome,
                Local::Open {
                    scope,
                    name,
                    verdict,
                    canonical_error,
                } => match (rule::judge_before_fetch(Listing::Added, scope), verdict) {
                    (Some(wait), _) => Outcome::wait(
                        format!("{name}: {}", wait_message(&name, wait, rid)),
                        wait_said(&name, wait, rid, &carried.carrier),
                        None,
                        Retry::Backoff,
                    ),
                    (None, Verdict::Wait(wait)) => wait_outcome(
                        wait,
                        &name,
                        rid,
                        &carried.carrier,
                        canonical_error.as_deref(),
                        None,
                    ),
                    // Storage alone says it could be pushed. The service still fetches first, and
                    // that may find a newer revision or no node to fetch from.
                    (None, _) => Outcome::wait(
                        format!("{name}: ready to push once rad carry runs and fetches"),
                        said(&name, "Ready to push once rad carry runs and fetches", None),
                        None,
                        Retry::Backoff,
                    ),
                },
            };
            if outcome.state != State::Done {
                merges.push(status(carried, &outcome));
            }
        }
        for carried in &found.not_added {
            if found.found.contains_key(&carried.patch) {
                continue;
            }
            if let Some((line, said)) = not_added_line(profile, unit, rid, carried) {
                let outcome = Outcome::wait(line, said, None, Retry::No);
                merges.push(status(carried, &outcome));
            }
        }
    }
    merges
}

/// The log line and the status's words for a merge only a node that is not added carries, `None` when
/// it would not be pushed from an added one either. It reads storage only: no fetch, no write.
fn not_added_line(
    profile: &Profile,
    unit: Unit,
    rid: RepoId,
    carried: &Carried,
) -> Option<(String, Said)> {
    let nid = carried.carrier.to_string();
    let tail = &nid[nid.len().saturating_sub(8)..];
    let who = Who {
        log: format!("a node that was not added (node {tail})"),
        short: "a node you have not added".to_owned(),
    };
    // A failed read has no name for the merge, so it says only what failed
    let failed = |err: &dyn std::fmt::Display| {
        Some((
            format!("{rid}: {err}"),
            Said {
                repo_name: repo_name(profile, rid),
                detail: Some(state::printable(&err.to_string())),
                ..Said::default()
            },
        ))
    };
    let scope = match node::seeding(profile, &rid) {
        Ok(Seeding::Seeded(scope)) => scope,
        Ok(Seeding::NotSeeded) => return None,
        Err(err) => return failed(&err),
    };
    let (facts, about) = match read_facts(profile, rid, carried) {
        Ok(Some(read)) => read,
        Ok(None) => return None,
        Err(err) => return failed(&err),
    };
    match verdict(profile, rid, |objects| rule::judge(&facts, objects)) {
        Ok(Verdict::Push | Verdict::Wait(Wait::MissingCommit | Wait::NoBase)) => {}
        Ok(_) => return None,
        Err(err) => return failed(&err),
    }
    let wait = rule::judge_before_fetch(Listing::NotAdded, scope)?;
    let name = name(&about, unit, rid, &who);
    Some((
        format!("{name}: {}", wait_message(&name, wait, rid)),
        wait_said(&name, wait, rid, &carried.carrier),
    ))
}

fn read_facts(
    profile: &Profile,
    rid: RepoId,
    carried: &Carried,
) -> Result<Option<carried::Judged>, Error> {
    let repo = profile
        .storage
        .repository(rid)
        .map_err(|err| Error::msg("opening the repo", err.to_string()))?;
    carried::facts(&repo, carried)
}

fn verdict(
    profile: &Profile,
    rid: RepoId,
    judge: impl FnOnce(&carried::Objects) -> Result<Verdict<Oid>, Error>,
) -> Result<Verdict<Oid>, Error> {
    let repo = profile
        .storage
        .repository(rid)
        .map_err(|err| Error::msg("opening the repo", err.to_string()))?;
    judge(&carried::Objects(&repo))
}

/// The default branch holds the commit. That is settled only if the user's signed refs say so
/// too, because a push stopped half way, or a restore the node's stop prevented, leaves the
/// branch moved unsigned, and the next Radicle write would sign it with nobody choosing it.
fn up_to_date(profile: &Profile, rid: RepoId, name: &Name, carrier: &NodeId) -> Outcome {
    let is_signed = profile
        .storage
        .repository(rid)
        .map_err(|err| Error::msg("opening the repo", err.to_string()))
        .and_then(|repo| push::is_branch_signed(&repo, profile.id()));
    let branch = &name.branch;
    match is_signed {
        Ok(true) => Outcome::settled(&Verdict::UpToDate, name, rid, carrier),
        Ok(false) => Outcome {
            state: State::Waiting,
            level: Level::Error,
            message: format!(
                "{name}: the {branch} branch holds it, but your signed refs do not, so it was never announced. The next Radicle write on this node signs the branch as it is."
            ),
            said: said(
                name,
                &format!(
                    "The {branch} branch holds it, but your signed refs do not, so it was never announced. The next Radicle write on this node signs the branch as it is"
                ),
                None,
            ),
            error: None,
            retry: Retry::No,
            mark: Mark::None,
        },
        Err(err) => Outcome::error(Some(name), &err, Retry::Backoff),
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Retry {
    Backoff,
    No,
}

/// What a push leaves in the status beyond its own merge's line.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Mark {
    None,
    /// A clean push, which clears the repo's problems.
    Clean,
    /// A push that went wrong, which stays until a clean one in the same repo.
    Problem,
}

struct Outcome {
    state: State,
    level: Level,
    /// The line the log keeps.
    message: String,
    /// The words `rad carry status` uses.
    said: Said,
    error: Option<String>,
    retry: Retry,
    mark: Mark,
}

impl Outcome {
    fn wait(message: String, said: Said, error: Option<String>, retry: Retry) -> Self {
        Self {
            state: State::Waiting,
            level: Level::Info,
            message,
            said,
            error,
            retry,
            mark: Mark::None,
        }
    }

    /// The push went through and the patch is merged.
    fn pushed(name: &Name) -> Self {
        Self {
            state: State::Pushed,
            level: Level::Info,
            message: pushed_message(name),
            said: subject_only(name),
            error: None,
            retry: Retry::No,
            mark: Mark::Clean,
        }
    }

    /// No retry, because the node coming back starts a pass over every repo.
    fn node_stopped(name: &Name) -> Self {
        Self {
            state: State::Waiting,
            level: Level::Error,
            message: format!("{name}: {}", node::not_running(name.unit)),
            said: said(name, "Waiting for your node, which is stopped", None),
            error: None,
            retry: Retry::No,
            mark: Mark::None,
        }
    }

    /// A try that failed. The error is the row's note, so the row says only that it failed.
    fn error(name: Option<&Name>, err: &Error, retry: Retry) -> Self {
        Self {
            state: State::Waiting,
            level: Level::Error,
            message: err.to_string(),
            said: Said {
                repo_name: name.and_then(|name| name.repo.clone()),
                subject: name.map(|name| name.row.clone()),
                detail: Some("The last try failed".to_owned()),
                ..Said::default()
            },
            error: Some(err.to_string()),
            retry,
            mark: Mark::None,
        }
    }

    fn settled(verdict: &Verdict<Oid>, name: &Name, rid: RepoId, carrier: &NodeId) -> Self {
        let (state, message, said) = match verdict {
            Verdict::UpToDate => (
                State::UpToDate,
                format!("{name}: already up to date"),
                subject_only(name),
            ),
            Verdict::Refuse(Refusal::Merged) => {
                (State::Done, format!("{name}: merged"), subject_only(name))
            }
            Verdict::Refuse(refusal) => (
                State::Refused,
                format!(
                    "{name}: won't be pushed ({}), {}",
                    refusal.name(),
                    refusal_message(refusal, &name.branch)
                ),
                Said {
                    // Only the user can change what the key may do
                    is_user_needed: matches!(refusal, Refusal::NotAllowed),
                    ..said(name, &refusal_detail(refusal, &name.branch), None)
                },
            ),
            Verdict::Push => (
                State::Waiting,
                format!("{name}: can be pushed"),
                said(name, "Ready to push", None),
            ),
            Verdict::Wait(wait) => (
                State::Waiting,
                format!("{name}: {}", wait.name()),
                wait_said(name, *wait, rid, carrier),
            ),
        };
        Self {
            state,
            level: Level::Info,
            message,
            said,
            error: None,
            retry: Retry::No,
            mark: Mark::None,
        }
    }
}

/// How a carrier reads: in full for the log, by its name alone for the status.
struct Who {
    log: String,
    short: String,
}

/// The carrier's `rad carry add` name and its NID's last 8 characters.
fn who(carrier: &Carrier) -> Who {
    let nid = carrier.nid.to_string();
    let tail = &nid[nid.len().saturating_sub(8)..];
    let name = state::printable(&carrier.name);
    Who {
        log: format!("{name} (node {tail})"),
        short: name,
    }
}

/// A carried merge as the log and the status each name it.
struct Name {
    unit: Unit,
    log: String,
    /// `R1 "title" from Pixel`, for the status.
    row: String,
    repo: Option<String>,
    /// The repo's default branch, as its identity names it.
    branch: String,
}

impl std::fmt::Display for Name {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(&self.log)
    }
}

fn name(about: &carried::About, unit: Unit, rid: RepoId, who: &Who) -> Name {
    let revision = about.revision.map_or_else(
        || "a redacted revision".to_owned(),
        |number| format!("R{number}"),
    );
    let title = state::printable(&about.title);
    Name {
        unit,
        log: format!("{revision} of \"{title}\" in {rid} from {}", who.log),
        row: format!("{revision} \"{title}\" from {}", who.short),
        repo: about.repo.as_deref().map(state::printable),
        branch: state::printable(&about.branch),
    }
}

/// The repository's name, as its identity says, `None` when it cannot be read.
fn repo_name(profile: &Profile, rid: RepoId) -> Option<String> {
    let repo = profile.storage.repository(rid).ok()?;
    let doc = repo.identity_doc().ok()?.doc;
    let project = doc.project().ok()?;
    Some(state::printable(project.name()))
}

/// What the status says of `name`, with a command to fix it when there is one.
fn said(name: &Name, detail: &str, fix: Option<&str>) -> Said {
    Said {
        repo_name: name.repo.clone(),
        subject: Some(name.row.clone()),
        detail: Some(detail.to_owned()),
        fix: fix.map(str::to_owned),
        is_user_needed: fix.is_some(),
    }
}

/// What the status says of a merge that has no more to say than its own name, which its state
/// completes (`pushed`, `is already up to date`).
fn subject_only(name: &Name) -> Said {
    Said {
        repo_name: name.repo.clone(),
        subject: Some(name.row.clone()),
        detail: None,
        fix: None,
        is_user_needed: false,
    }
}

/// The status's words for a rule wait. `carrier` is the node the merge came from.
fn wait_said(name: &Name, wait: Wait, rid: RepoId, carrier: &NodeId) -> Said {
    match wait {
        Wait::ScopeFollowed => said(
            name,
            "Your node seeds this repository with scope followed, so it may not see the patch author's newest revision",
            Some(&view::rad_command(
                name.unit,
                &format!("seed {rid} --scope all"),
            )),
        ),
        Wait::NoFetch => said(name, "Waiting for a fetch", None),
        Wait::MissingCommit => said(name, "Waiting for the commit to arrive", None),
        Wait::NoBase => said(
            name,
            "Waiting, as you have no default branch in this repository and its canonical head cannot be computed, so there is nothing to fast-forward",
            None,
        ),
        // The user cannot know from here whether the node is theirs, so no action is due
        Wait::NotAdded => Said {
            is_user_needed: false,
            ..said(
                name,
                &format!(
                    "It pushes only merges from a carrier you added. If node {carrier} is your carrier, add it"
                ),
                Some(&view::carry_command(name.unit, "add <NID> --name <name>")),
            )
        },
    }
}

/// The log line written before the push, so a stop part way through still leaves a record.
fn pushing_message(name: &Name) -> String {
    format!("Pushing {name}")
}

fn pushed_message(name: &Name) -> String {
    format!("Pushed {name}")
}

fn wait_message(name: &Name, wait: Wait, rid: RepoId) -> String {
    match wait {
        Wait::ScopeFollowed => format!(
            "This node seeds {rid} with scope followed, so it may not see the patch author's newest revision. Run `{}` to let rad carry push merges here.",
            view::rad_command(name.unit, &format!("seed {rid} --scope all"))
        ),
        Wait::NoFetch => "waiting for a fetch".to_owned(),
        Wait::MissingCommit => "waiting for the commit to arrive".to_owned(),
        Wait::NoBase => format!(
            "waiting, as you have no default branch in {rid} and its canonical head cannot be computed, so there is nothing to fast-forward"
        ),
        Wait::NotAdded => {
            format!(
                "it pushes only merges from a carrier added with `{}`",
                view::carry_command(name.unit, "add <NID>")
            )
        }
    }
}

/// What the status says of a refusal. The newer revision shows as the short commit id.
fn refusal_detail(refusal: &Refusal<Oid>, branch: &str) -> String {
    match refusal {
        Refusal::NewerRevision(newer) => {
            format!(
                "a newer revision, {}, came after it",
                &newer.to_string()[..7]
            )
        }
        other => refusal_message(other, branch),
    }
}

fn refusal_message(refusal: &Refusal<Oid>, branch: &str) -> String {
    match refusal {
        Refusal::NotUser => "another key signed it".to_owned(),
        Refusal::Archived => "the patch is archived".to_owned(),
        Refusal::Merged => "the patch is already merged".to_owned(),
        Refusal::NotDefaultTarget => "the patch targets another branch".to_owned(),
        Refusal::Redacted => "its revision was redacted".to_owned(),
        Refusal::NewerRevision(newer) => format!("a newer revision {newer} came after it"),
        Refusal::NotHead => "it names a commit other than the revision's head".to_owned(),
        Refusal::NotAllowed => "this key is not allowed to move the default branch".to_owned(),
        Refusal::NotFastForward => format!("the {branch} branch moved past the patch's base"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::term::Style;

    #[test]
    fn the_start_line_for_a_key_that_cannot_sign_carries_its_fix_and_cause() {
        let wrong = view::key_fix(Unit::System, view::KeyProblem::WrongPassphrase);
        let line = no_key_line(wrong, "unlock failed");
        assert!(line.contains("does not unlock your key"), "{line}");
        assert!(line.ends_with("(unlock failed)"), "{line}");
        let line = no_key_line(
            view::key_fix(Unit::AtLogin, view::KeyProblem::Absent),
            "none",
        );
        assert!(line.contains("Run rad auth."), "{line}");
    }

    #[test]
    fn under_the_nixos_module_a_wait_names_the_nixos_commands() {
        let rid: RepoId = "rad:z2XsFhTLvCYSEywzvRiUq8wWeggwJ"
            .parse()
            .expect("a valid repository id");
        let name = Name {
            unit: Unit::System,
            log: "log".to_owned(),
            row: "row".to_owned(),
            repo: None,
            branch: "main".to_owned(),
        };
        let seed = wait_message(&name, Wait::ScopeFollowed, rid);
        assert!(seed.contains("`sudo rad-system seed "), "{seed}");
        let not_added = wait_message(&name, Wait::NotAdded, rid);
        assert!(
            not_added.contains("`sudo rad-carry-system add <NID>`"),
            "{not_added}"
        );
        assert!(node::not_running(Unit::System).contains("sudo systemctl start radicle-node"));
    }

    /// Prints the README's two examples in colour, each after a `$ rad carry ...` prompt line
    /// and a `=== name` marker line (and a `=== end` after the last), for `docs/make-examples.sh`,
    /// which runs it with `--ignored --nocapture` and splits the output. The words come from the
    /// same functions the service builds its log lines and status rows with, so a wording change
    /// there changes the example and `just examples-check` fails until it is redrawn.
    #[test]
    #[ignore = "prints the README examples for docs/make-examples.sh"]
    fn print_the_readme_examples_in_colour() {
        let style = Style::COLOUR;
        let rid: RepoId = "rad:z2XsFhTLvCYSEywzvRiUq8wWeggwJ"
            .parse()
            .expect("a valid repository id");
        let carrier = Carrier {
            nid: NodeId::from(radicle::crypto::PublicKey::from([7; 32])),
            name: "chrome-phone".to_owned(),
            added: 0,
            was_followed_before: false,
        };
        let who = who(&carrier);
        let named = |revision: usize, title: &str| {
            let about = carried::About {
                title: title.to_owned(),
                repo: Some("field-notes".to_owned()),
                revision: Some(revision),
                canonical_error: None,
                branch: "main".to_owned(),
            };
            name(&about, Unit::AtLogin, rid, &who)
        };
        let waiting_name = named(1, "Add a --json flag to rad ls");
        let pushed_name = named(2, "Retry the fetch on timeout");
        let refused_name = named(3, "Bump the fetch timeout");
        let waiting = wait_outcome(
            Wait::MissingCommit,
            &waiting_name,
            rid,
            &carrier.nid,
            None,
            None,
        );
        let pushed = Outcome::pushed(&pushed_name);
        let refused = Outcome::settled(
            &Verdict::Refuse(Refusal::NotFastForward),
            &refused_name,
            rid,
            &carrier.nid,
        );

        let row = |patch: &str, outcome: &Outcome, next_try: Option<u64>| MergeStatus {
            rid: rid.to_string(),
            patch: patch.to_owned(),
            carrier: carrier.nid.to_string(),
            entry: Some("e1".to_owned()),
            state: outcome.state.name().to_owned(),
            message: outcome.message.clone(),
            next_try,
            last_error: outcome.error.clone(),
            said: outcome.said.clone(),
        };
        let now = 1_796_980_200;
        let running = state::Status {
            updated: now,
            is_node_running: true,
            problems: Vec::new(),
            merges: vec![
                row("p1", &waiting, Some(now + 120)),
                row("p3", &refused, None),
                row("p2", &pushed, None),
            ],
        };
        let carriers = [carrier.name.clone()];
        let report = view::status(
            style,
            &view::StatusInput {
                status: Some(&running),
                now,
                stored: &[],
                carriers: &carriers,
                unit: Unit::AtLogin,
                is_node_down: false,
                has_key: true,
                key_problem: view::KeyProblem::Absent,
                errors: &[],
            },
        );
        println!("=== status");
        println!("$ rad carry status");
        for line in &report.lines {
            println!("{line}");
        }

        // What the service writes, in the order it writes it, two minutes apart
        let file = [
            (0, waiting.level, waiting.message.clone()),
            (120, Level::Info, pushing_message(&pushed_name)),
            (121, pushed.level, pushed.message.clone()),
            (240, refused.level, refused.message.clone()),
        ];
        println!("=== log");
        println!("$ rad carry log");
        for (after, level, message) in &file {
            let line = state::log_line_at(now - 5 * 60 + after, *level, message);
            println!("{}", view::log_line(style, &line));
        }
        println!("=== end");
    }
}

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
use crate::land::{self, Landing};
use crate::node::{self, Fetched, Seeding};
use crate::rule::{self, Fetch, Listing, Refusal, Verdict, Wait};
use crate::state::{self, Level, MergeStatus, Problem};

/// The waits before each retry of a merge that cannot land yet, the last repeating.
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
    Landed,
    Held,
    Refused,
    /// The patch is merged, so the merge needs no word in the log or the status.
    Done,
}

impl State {
    /// The word the status file keeps.
    fn name(&self) -> &'static str {
        match self {
            State::Waiting => "waiting",
            State::Landed => "landed",
            State::Held => "held",
            State::Refused => "refused",
            State::Done => "done",
        }
    }
}

struct Tracked {
    carried: Carried,
    state: State,
    message: String,
    /// The next retry, by its step in `BACKOFF`, for a merge that waits.
    retry: Option<(usize, Instant)>,
    last_error: Option<String>,
}

struct Service {
    profile: Profile,
    dir: PathBuf,
    is_node_running: bool,
    tracked: BTreeMap<Key, Tracked>,
    /// The status line of each merge only an unlisted node carries, never landed (CM-12).
    unlisted: BTreeMap<Key, (NodeId, String)>,
    unlisted_memo: HashMap<RepoId, carried::UnlistedMemo>,
    /// Landings that went wrong, kept until a later landing in that repo is clean, and across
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
        is_node_running: false,
        tracked: BTreeMap::new(),
        unlisted: BTreeMap::new(),
        unlisted_memo: HashMap::new(),
        problems,
    };
    state::log(&service.dir, Level::Info, "rad carry started");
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
                state::log(&service.dir, Level::Error, node::NOT_RUNNING);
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

    /// The listed carriers and the forgotten ones. A config that fails to read lists none.
    fn carriers(&self) -> (Vec<Carrier>, Vec<NodeId>) {
        match config::load(&self.dir) {
            Ok(config) => (config.carriers, config.forgotten),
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

    /// Judges again every listed carrier's merges in `rid`.
    fn pass_repo(&mut self, rid: RepoId, wake: &Wake) {
        self.is_node_running = node::running(&self.profile).is_some();
        let (carriers, forgotten) = self.carriers();
        let listed: BTreeSet<NodeId> = carriers.iter().map(|carrier| carrier.nid).collect();
        self.tracked
            .retain(|key, tracked| key.rid != rid || listed.contains(&tracked.carried.carrier));
        let memo = self.unlisted_memo.entry(rid).or_default();
        let mut errors = Vec::new();
        let found = discover(&self.profile, rid, &carriers, &forgotten, memo, &mut errors);
        for error in errors {
            state::log(&self.dir, Level::Error, &error);
        }
        let Some(Discovered {
            found,
            held_back,
            unlisted,
            default_branch,
        }) = found
        else {
            return;
        };
        let lines: BTreeMap<Key, (NodeId, String)> = unlisted
            .into_iter()
            .filter(|carried| !found.contains_key(&carried.patch))
            .filter_map(|carried| {
                let line = unlisted_line(&self.profile, rid, &carried)?;
                let key = Key {
                    rid,
                    patch: carried.patch,
                };
                Some((key, (carried.carrier, line)))
            })
            .collect();
        self.unlisted.retain(|key, (_, line)| {
            key.rid != rid || lines.get(key).is_some_and(|(_, new)| new == line)
        });
        for (key, (carrier, line)) in lines {
            if !self.unlisted.contains_key(&key) {
                state::log(&self.dir, Level::Info, &line);
                self.unlisted.insert(key, (carrier, line));
            }
        }
        for (patch, (carried, carrier)) in held_back {
            if found.contains_key(&patch) {
                continue;
            }
            self.record(
                Key { rid, patch },
                carried,
                held_back_outcome(&carrier, patch, rid),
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
                        || listed
                            .iter()
                            .any(|nid| name.starts_with(&format!("refs/namespaces/{nid}/")))
                }),
                Wake::Start | Wake::Timer => false,
            };
            self.judge(key, carried, &carrier, reset);
        }
    }

    /// Judges one carried merge and lands it when the rule says so. A merge waiting on its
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

        // Judged from storage even while the node is stopped, so a landed or refused merge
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
        match outcome.landing {
            Mark::Clean => self.problems.retain(|problem| problem.rid != rid),
            Mark::Problem => {
                let problem = Problem {
                    rid,
                    message: outcome.message.clone(),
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
        let from = from(carrier);
        let (scope, name) = match judge_local(&self.profile, rid, carried, &from) {
            Local::Drop => return None,
            Local::Settled(outcome) => return Some(outcome),
            Local::Open { scope, name, .. } => (scope, name),
        };
        if let Some(wait) = rule::judge_before_fetch(Listing::Listed, scope) {
            if !is_due {
                return None;
            }
            return Some(Outcome::wait(
                format!("{name}: {}", wait_message(wait, rid)),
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
            Err(err) => return Some(Outcome::error(&err, Retry::Backoff)),
        };
        // The fetch may have brought a newer revision, so the rule runs on a fresh read
        let (facts, about) = match read_facts(&self.profile, rid, carried) {
            Ok(Some(read)) => read,
            Ok(None) => return None,
            Err(err) => return Some(Outcome::error(&err, Retry::Backoff)),
        };
        let name = self::name(&about, rid, &from);
        let verdict = verdict(&self.profile, rid, |objects| {
            rule::judge_carried(Listing::Listed, scope, fetch, facts, objects)
        });
        match verdict {
            Ok(Verdict::Land) => Some(self.land(rid, carried, &name)),
            Ok(Verdict::Wait(wait)) => Some(wait_outcome(
                wait,
                &name,
                rid,
                about.canonical_error.as_deref(),
                fetch_error,
            )),
            Ok(verdict) => Some(Outcome::settled(&verdict, &name)),
            Err(err) => Some(Outcome::error(&err, Retry::Backoff)),
        }
    }

    fn land(&self, rid: RepoId, carried: &Carried, name: &str) -> Outcome {
        if let Err(error) = self.profile.signer() {
            return Outcome::wait(
                format!("{name}: waiting for the key. Run rad auth."),
                Some(error.to_string()),
                Retry::Backoff,
            );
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
                    format!("{name}: {}", wait_message(Wait::ScopeFollowed, rid)),
                    None,
                    Retry::Backoff,
                );
            }
            Ok(Seeding::NotSeeded) => {
                return Outcome::wait(
                    format!("{name}: {rid} is no longer seeded"),
                    None,
                    Retry::No,
                );
            }
            Err(err) => return Outcome::error(&err, Retry::Backoff),
        }
        // Logged before the push, so a stop part way through still leaves a record of it
        state::log(&self.dir, Level::Info, &format!("Pushing {name}"));
        let landing = match land::land(&self.profile, &self.dir, rid, carried) {
            Ok(landing) => landing,
            Err(err) => return Outcome::error(&err, Retry::Backoff),
        };
        match landing {
            Landing::Landed => Outcome {
                state: State::Landed,
                level: Level::Info,
                message: format!("Landed {name}"),
                error: None,
                retry: Retry::No,
                landing: Mark::Clean,
            },
            Landing::LandedWithoutMerge => Outcome {
                state: State::Landed,
                level: Level::Error,
                message: format!(
                    "{name}: main moved to the revision's head but no Merge by this node's key was written"
                ),
                error: None,
                retry: Retry::No,
                landing: Mark::Problem,
            },
            Landing::NotMoved { push_error } => Outcome {
                state: State::Waiting,
                level: Level::Error,
                message: format!("{name}: the push did not move main"),
                error: push_error,
                retry: Retry::Backoff,
                landing: Mark::None,
            },
            Landing::Restored { push_error } => Outcome {
                state: State::Waiting,
                level: Level::Error,
                message: format!(
                    "{name}: main moved unsigned, so it was put back to its signed value"
                ),
                error: push_error,
                retry: Retry::Backoff,
                landing: Mark::None,
            },
            Landing::LeftUnsigned { reason } => Outcome {
                state: State::Waiting,
                level: Level::Error,
                message: format!("{name}: main moved unsigned and {reason}, left as is"),
                error: None,
                retry: Retry::No,
                landing: Mark::Problem,
            },
            Landing::MovedElsewhere { to } => Outcome {
                state: State::Waiting,
                level: Level::Error,
                message: format!("{name}: the push moved main to {to}, not to the merge's commit"),
                error: None,
                retry: Retry::No,
                landing: Mark::None,
            },
        }
    }

    fn write_status(&self) {
        let unlisted = self
            .unlisted
            .iter()
            .map(|(key, (carrier, line))| MergeStatus {
                rid: key.rid.to_string(),
                patch: key.patch.to_string(),
                carrier: carrier.to_string(),
                // An unlisted merge records no error, so status has none to match to its Merge
                entry: None,
                state: "waiting".to_owned(),
                message: line.clone(),
                next_try: None,
                last_error: None,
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
            })
            .chain(unlisted)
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
    /// One merge per patch, the newest across the listed carriers.
    found: BTreeMap<PatchId, (Carried, Carrier)>,
    held_back: BTreeMap<PatchId, (Carried, Carrier)>,
    unlisted: Vec<Carried>,
    default_branch: Option<String>,
}

/// Reads `rid`'s carried merges from storage, the one reading the service's pass and `rad carry
/// status` share. A read that fails is pushed to `errors` and the rest goes on. `None` when the
/// repo cannot be opened.
fn discover(
    profile: &Profile,
    rid: RepoId,
    carriers: &[Carrier],
    forgotten: &[NodeId],
    memo: &mut carried::UnlistedMemo,
    errors: &mut Vec<String>,
) -> Option<Discovered> {
    let user = *profile.id();
    let repo = profile.storage.repository(rid).ok()?;
    // One merge per patch, the newest across the listed carriers. Two carriers often hold the
    // same Merge, as each COB change takes every tip it saw as a parent, and judging it
    // once per carrier would restart its backoff on every pass.
    let mut found: BTreeMap<PatchId, (Carried, Carrier)> = BTreeMap::new();
    let mut held_back: BTreeMap<PatchId, (Carried, Carrier)> = BTreeMap::new();
    let mut stops = HashMap::new();
    for carrier in carriers {
        let read = carried::find(&repo, &carrier.nid, &user, forgotten, &mut stops);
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
        .chain(forgotten.iter().copied())
        .collect();
    let unlisted = match carried::find_unlisted(&repo, &user, &known, forgotten, memo) {
        Ok(unlisted) => unlisted,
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
        unlisted,
        default_branch,
    })
}

/// The outcome of a rule wait, as the line and level the log gives it.
fn wait_outcome(
    wait: Wait,
    name: &str,
    rid: RepoId,
    canonical_error: Option<&str>,
    fetch_error: Option<String>,
) -> Outcome {
    let message = match (canonical_error, wait) {
        // The read failure is the reason, so it goes into the line itself
        (Some(error), Wait::NoBase) => {
            format!("{name}: {} ({error})", wait_message(wait, rid))
        }
        _ => format!("{name}: {}", wait_message(wait, rid)),
    };
    let level = match wait {
        Wait::NoBase => Level::Error,
        _ => Level::Info,
    };
    Outcome {
        level,
        ..Outcome::wait(message, fetch_error, Retry::Backoff)
    }
}

fn held_back_outcome(carrier: &Carrier, patch: PatchId, rid: RepoId) -> Outcome {
    Outcome {
        state: State::Refused,
        level: Level::Error,
        message: held_back_message(carrier, patch, rid),
        error: None,
        retry: Retry::No,
        landing: Mark::None,
    }
}

fn held_back_message(carrier: &Carrier, patch: PatchId, rid: RepoId) -> String {
    format!(
        "{}: a Merge of patch {} in {rid} is held back, because a forgotten carrier's history holds it. If you signed it on a listed carrier, sign it again there to land it.",
        from(carrier),
        &patch.to_string()[..8],
    )
}

/// What storage alone says of one merge from a listed carrier, before any fetch.
enum Local {
    /// Not worth a word, as the repo is not seeded or the merge no longer evaluates.
    Drop,
    /// Settled, or failed to read.
    Settled(Outcome),
    /// Could still land, once a fetch and the scope allow.
    Open {
        scope: rule::Scope,
        name: String,
        verdict: Verdict<Oid>,
        /// Why the canonical head could not be read, for the `no-base` wait's line.
        canonical_error: Option<String>,
    },
}

/// The first half of a try, which reads storage only: no fetch, no write.
fn judge_local(profile: &Profile, rid: RepoId, carried: &Carried, from: &str) -> Local {
    let scope = match node::seeding(profile, &rid) {
        Ok(Seeding::Seeded(scope)) => scope,
        Ok(Seeding::NotSeeded) => return Local::Drop,
        Err(err) => return Local::Settled(Outcome::error(&err, Retry::Backoff)),
    };
    let (facts, about) = match read_facts(profile, rid, carried) {
        Ok(Some(read)) => read,
        Ok(None) => return Local::Drop,
        Err(err) => return Local::Settled(Outcome::error(&err, Retry::Backoff)),
    };
    let name = name(&about, rid, from);
    // Judging on the local view first spares a fetch for a merge that cannot land anyway,
    // and lets a merged one read as done. A stale view under scope followed lacks only
    // newer facts, so what it settles holds, and what it would land waits on the scope.
    // A missing base waits on the fetch too, as it may bring the canonical head
    match verdict(profile, rid, |objects| rule::judge(&facts, objects)) {
        Ok(verdict @ (Verdict::Land | Verdict::Wait(Wait::MissingCommit | Wait::NoBase))) => {
            Local::Open {
                scope,
                name,
                verdict,
                canonical_error: about.canonical_error,
            }
        }
        Ok(Verdict::Held) => Local::Settled(held(profile, rid, &name)),
        Ok(verdict) => Local::Settled(Outcome::settled(&verdict, &name)),
        Err(err) => Local::Settled(Outcome::error(&err, Retry::Backoff)),
    }
}

/// The status of every merge storage holds, as `rad carry status` shows them while the service
/// is down. It judges with `judge_local` as the service does, so no second rule decides, and
/// reads the carrier list as it is now.
pub fn stored_merges(profile: &Profile, errors: &mut Vec<String>) -> Vec<MergeStatus> {
    let dir = config::dir(profile.home.path());
    let (carriers, forgotten) = match config::load(&dir) {
        Ok(config) => (config.carriers, config.forgotten),
        Err(err) => {
            errors.push(err.to_string());
            (Vec::new(), Vec::new())
        }
    };
    let mut merges = Vec::new();
    for rid in repos(profile.storage.path()) {
        let mut memo = carried::UnlistedMemo::default();
        let Some(found) = discover(profile, rid, &carriers, &forgotten, &mut memo, errors) else {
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
        };
        for (patch, (carried, carrier)) in &found.held_back {
            if found.found.contains_key(patch) {
                continue;
            }
            let outcome = held_back_outcome(carrier, *patch, rid);
            merges.push(status(carried, &outcome));
        }
        for (carried, carrier) in found.found.values() {
            let from = from(carrier);
            let outcome = match judge_local(profile, rid, carried, &from) {
                Local::Drop => continue,
                Local::Settled(outcome) => outcome,
                Local::Open {
                    scope,
                    name,
                    verdict,
                    canonical_error,
                } => match (rule::judge_before_fetch(Listing::Listed, scope), verdict) {
                    (Some(wait), _) => Outcome::wait(
                        format!("{name}: {}", wait_message(wait, rid)),
                        None,
                        Retry::Backoff,
                    ),
                    (None, Verdict::Wait(wait)) => {
                        wait_outcome(wait, &name, rid, canonical_error.as_deref(), None)
                    }
                    // Storage alone says it could land. The service still fetches first, and
                    // that may find a newer revision or no node to fetch from.
                    (None, _) => Outcome::wait(
                        format!("{name}: ready to land once rad carry runs and fetches"),
                        None,
                        Retry::Backoff,
                    ),
                },
            };
            if outcome.state != State::Done {
                merges.push(status(carried, &outcome));
            }
        }
        for carried in &found.unlisted {
            if found.found.contains_key(&carried.patch) {
                continue;
            }
            if let Some(line) = unlisted_line(profile, rid, carried) {
                let outcome = Outcome::wait(line, None, Retry::No);
                merges.push(status(carried, &outcome));
            }
        }
    }
    merges
}

/// The status line of a merge only an unlisted node carries, `None` when it would not land
/// from a listed one either. It reads storage only: no fetch, no write.
fn unlisted_line(profile: &Profile, rid: RepoId, carried: &Carried) -> Option<String> {
    let nid = carried.carrier.to_string();
    let from = format!(
        "an unlisted node (node {})",
        &nid[nid.len().saturating_sub(8)..]
    );
    let scope = match node::seeding(profile, &rid) {
        Ok(Seeding::Seeded(scope)) => scope,
        Ok(Seeding::NotSeeded) => return None,
        Err(err) => return Some(format!("{rid}: {err}")),
    };
    let (facts, about) = match read_facts(profile, rid, carried) {
        Ok(Some(read)) => read,
        Ok(None) => return None,
        Err(err) => return Some(format!("{rid}: {err}")),
    };
    match verdict(profile, rid, |objects| rule::judge(&facts, objects)) {
        Ok(Verdict::Land | Verdict::Wait(Wait::MissingCommit | Wait::NoBase)) => {}
        Ok(_) => return None,
        Err(err) => return Some(format!("{rid}: {err}")),
    }
    let wait = rule::judge_before_fetch(Listing::Unlisted, scope)?;
    Some(format!(
        "{}: {}",
        name(&about, rid, &from),
        wait_message(wait, rid)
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

/// Main holds the commit. That is settled only if the user's signed refs say so too,
/// because a push stopped half way, or a restore the node's stop prevented, leaves main
/// moved unsigned, and the next Radicle write would sign it with nobody choosing it.
fn held(profile: &Profile, rid: RepoId, name: &str) -> Outcome {
    let is_signed = profile
        .storage
        .repository(rid)
        .map_err(|err| Error::msg("opening the repo", err.to_string()))
        .and_then(|repo| land::is_branch_signed(&repo, profile.id()));
    match is_signed {
        Ok(true) => Outcome::settled(&Verdict::Held, name),
        Ok(false) => Outcome {
            state: State::Waiting,
            level: Level::Error,
            message: format!(
                "{name}: main holds it, but your signed refs do not, so it was never announced. The next Radicle write on this node signs main as it is."
            ),
            error: None,
            retry: Retry::No,
            landing: Mark::None,
        },
        Err(err) => Outcome::error(&err, Retry::Backoff),
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Retry {
    Backoff,
    No,
}

/// What a landing leaves in the status beyond its own merge's line.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Mark {
    None,
    /// A clean landing, which clears the repo's problems.
    Clean,
    /// A landing that went wrong, which stays until a clean one in the same repo.
    Problem,
}

struct Outcome {
    state: State,
    level: Level,
    message: String,
    error: Option<String>,
    retry: Retry,
    landing: Mark,
}

impl Outcome {
    fn wait(message: String, error: Option<String>, retry: Retry) -> Self {
        Self {
            state: State::Waiting,
            level: Level::Info,
            message,
            error,
            retry,
            landing: Mark::None,
        }
    }

    /// No retry, because the node coming back starts a pass over every repo.
    fn node_stopped(name: &str) -> Self {
        Self {
            state: State::Waiting,
            level: Level::Error,
            message: format!("{name}: {}", node::NOT_RUNNING),
            error: None,
            retry: Retry::No,
            landing: Mark::None,
        }
    }

    fn error(err: &Error, retry: Retry) -> Self {
        Self {
            state: State::Waiting,
            level: Level::Error,
            message: err.to_string(),
            error: Some(err.to_string()),
            retry,
            landing: Mark::None,
        }
    }

    fn settled(verdict: &Verdict<Oid>, name: &str) -> Self {
        let (state, message) = match verdict {
            Verdict::Held => (State::Held, format!("{name}: main already holds it")),
            Verdict::Refuse(Refusal::Merged) => (State::Done, format!("{name}: merged")),
            Verdict::Refuse(refusal) => (
                State::Refused,
                format!(
                    "{name}: won't land ({}), {}",
                    refusal.name(),
                    refusal_message(refusal)
                ),
            ),
            Verdict::Land => (State::Waiting, format!("{name}: can land")),
            Verdict::Wait(wait) => (State::Waiting, format!("{name}: {}", wait.name())),
        };
        Self {
            state,
            level: Level::Info,
            message,
            error: None,
            retry: Retry::No,
            landing: Mark::None,
        }
    }
}

/// How a carrier reads in the log: its `rad carry add` name and its NID's last 8 characters.
fn from(carrier: &Carrier) -> String {
    let nid = carrier.nid.to_string();
    let tail = &nid[nid.len().saturating_sub(8)..];
    format!("{} (node {tail})", carrier.name)
}

fn name(about: &carried::About, rid: RepoId, from: &str) -> String {
    let revision = about.revision.map_or_else(
        || "a withdrawn revision".to_owned(),
        |number| format!("R{number}"),
    );
    format!(
        "{revision} of {} in {rid} from {from}",
        state::printable(&about.title)
    )
}

fn wait_message(wait: Wait, rid: RepoId) -> String {
    match wait {
        Wait::ScopeFollowed => format!(
            "This node seeds {rid} with scope followed, so it may not see the patch author's newest revision. Run `rad seed {rid} --scope all` to let rad carry land merges here."
        ),
        Wait::NoFetch => "waiting for a fetch".to_owned(),
        Wait::MissingCommit => "waiting for the commit to arrive".to_owned(),
        Wait::NoBase => format!(
            "waiting, as you have no default branch in {rid} and its canonical head cannot be computed, so there is nothing to fast-forward"
        ),
        Wait::UnlistedCarrier => {
            "it lands only from a carrier listed with `rad carry add <NID>`".to_owned()
        }
    }
}

fn refusal_message(refusal: &Refusal<Oid>) -> String {
    match refusal {
        Refusal::NotUser => "another key signed it".to_owned(),
        Refusal::Archived => "the patch is archived".to_owned(),
        Refusal::Merged => "the patch is already merged".to_owned(),
        Refusal::NotDefaultTarget => "the patch targets another branch".to_owned(),
        Refusal::Withdrawn => "its revision was withdrawn".to_owned(),
        Refusal::NewerRevision(newer) => format!("a newer revision {newer} came after it"),
        Refusal::NotHead => "it names a commit other than the revision's head".to_owned(),
        Refusal::NotAllowed => "this key is not allowed to move the default branch".to_owned(),
        Refusal::NotFastForward => "main moved past the patch's base".to_owned(),
    }
}

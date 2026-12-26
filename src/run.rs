//! The service loop: a pass over storage at start, then node events and retries.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc::{self, RecvTimeoutError};
use std::thread;
use std::time::{Duration, Instant};

use radicle::Profile;
use radicle::cob::patch::PatchId;
use radicle::crypto::ssh::Keystore;
use radicle::git::Oid;
use radicle::identity::RepoId;
use radicle::identity::doc::GetPayload as _;
use radicle::node::{Event, Handle as _, Node, NodeId};
use radicle::storage::ReadStorage as _;

use crate::carried::{self, Carried};
use crate::config::{self, Act, Answered, Config, Paused};
use crate::copy;
use crate::error::{Context as _, Error};
use crate::node::{self, Fetched, Seeding};
use crate::push::{self, AfterPush};
use crate::report;
use crate::rule::{self, Fetch, Refusal, Standing, Verdict, Wait};
use crate::service::{self, Unit};
use crate::state::{self, DAY, Level, MergeStatus, Problem, Said, Sweep};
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

/// How long the listener waits before it subscribes again.
const LISTEN_PAUSE: Duration = Duration::from_secs(5);

/// A stream shorter than this doubles the listener's pause, up to the longest backoff step.
const LISTEN_SHORT: Duration = Duration::from_secs(30);

enum Message {
    /// A subscribe to the node's events succeeded, after this many earlier streams ended.
    Connected(u64),
    /// The event stream ended, whether or not the node still runs.
    StreamEnded {
        is_node_running: bool,
    },
    /// A subscribe failed while the node answered, which no event will say.
    SubscribeFailed(String),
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
    /// The start sweep finished in this pass, which every merge waited on.
    Swept,
    /// `add`, `rm` or `report` changed the config, which may decide a merge that waits.
    Config,
}

/// One merge the service tracks: what a Merge asks, in a patch of a repo. Changes asking the same
/// are one merge, so a replayed change is not a second.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
struct Key {
    rid: RepoId,
    patch: PatchId,
    intent: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum State {
    Waiting,
    Pushed,
    UpToDate,
    Refused,
    /// The delegates merged the patch at another commit. It shows as refused, but needs
    /// nothing from the user, so the copy step does not mark the patch as kept out.
    MergedElsewhere,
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
            State::Refused | State::MergedElsewhere => "refused",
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
    /// When rule 7 lets it go, by this node's own clock, for a merge that waits only on that
    /// rule.
    due: Option<u64>,
    last_error: Option<String>,
}

/// A user Merge as discovery found it, with what the other Merges of its patch say of it.
#[derive(Debug, Clone)]
struct Found {
    carried: Carried,
    /// The nodes stamping the user's Merges of the same revision, for rule 7.
    merge_nodes: Vec<NodeId>,
    /// The revisions the user's other Merges of the patch name. A Merge refused for a newer
    /// revision that one of them names needs no line, as that Merge speaks for the patch.
    merged_revisions: BTreeSet<Oid>,
}

struct Service {
    profile: Profile,
    dir: PathBuf,
    /// How this service runs, which decides the commands its messages name.
    unit: Unit,
    is_node_running: bool,
    /// Whether rad carry has a live subscription to the node's events. A sweep counts as done
    /// only while it does, because a report that arrives with no subscription is not seen.
    is_subscribed: bool,
    /// Why the sweep cannot read yet though the node answers, shown by `status`.
    stalled: Option<String>,
    /// The config as last seen, so a change judges every merge again.
    config_seen: Option<Vec<u8>>,
    /// When the heartbeat is next due: status written, queued acts tried.
    tick: Instant,
    tracked: BTreeMap<Key, Tracked>,
    /// Pushes that went wrong, kept until a later push in that repo is clean, and across
    /// restarts through the status file.
    problems: Vec<Problem>,
    /// When each merge began to wait for a second node, by `waiting_key`, kept across
    /// restarts.
    waits: state::Waits,
    /// The authors rule 7 no longer makes wait, by `carried::author_key`, kept across
    /// restarts. Only a push of code that waited adds one, so nothing a stranger publishes can
    /// grow it.
    known_authors: BTreeSet<String>,
    /// The start sweep. Nothing is pushed until it is `Done`.
    sweep: Sweep,
    /// The next try of a sweep that could not fetch every repo.
    sweep_retry: Option<(usize, Instant)>,
    /// Whether a carrier was added when the sweep that is done started.
    swept_with: Carriers,
    alarms: Vec<state::Alarm>,
    notices: Vec<state::Notice>,
    /// Lines logged once, for what each pass reads again.
    logged: BTreeSet<String>,
    /// Repos whose last copy failed, with its error, which `status` shows. Tried again at each
    /// heartbeat, as nothing else may wake them.
    copy_failed: BTreeMap<RepoId, String>,
    /// Repos whose copies wait for a seed's answer, with what `status` says. Tried again as the
    /// failed ones are.
    copy_waits: BTreeMap<RepoId, String>,
    /// Issue and patch tips the copy step read and found no change of yours, which it skips.
    not_yours: std::collections::HashSet<Oid>,
    /// Tips the copy step kept out as they redact or edit your work their node did not make,
    /// or repeat a change of yours, and objects it kept out as they have diverged, by repo, as
    /// its last read of that repo found them. `status` shows each as a problem. Tried again at
    /// each heartbeat, as a change of yours from the Radicle CLI that clears one wakes nothing.
    copy_kept_out: BTreeMap<RepoId, Vec<copy::KeptOut>>,
    /// The head of your signed refs after rad carry's last push or copy in each repo where it
    /// is not known to be out yet, which `status` shows. Kept across restarts through the status
    /// file, `None` while the head could not be read since.
    untaken: BTreeMap<RepoId, Option<Oid>>,
    /// Seeds turning away every fetch of a repo, so one counts once it has for long enough.
    refusals: node::Refusals,
}

/// Runs the service until the node's event thread stops.
pub fn run(profile: Profile) -> Result<(), Error> {
    let dir = config::dir(profile.home.path());
    let (sender, receiver) = mpsc::channel();
    let socket = profile.home.socket_from_env();
    let ended = Arc::new(AtomicU64::new(0));
    let counter = Arc::clone(&ended);
    thread::spawn(move || listen(&socket, &sender, &counter));
    let last = state::read_status(&dir).unwrap_or_else(|| {
        if dir.join("status.json").exists() {
            state::log(
                &dir,
                Level::Error,
                "Cannot read carry/status.json, so each merge that waits for a second node starts its day again, and each author's next merge waits too",
            );
        }
        state::Status::default()
    });
    let cleared = state::read_cleared(&dir);
    let untaken: Vec<RepoId> = last
        .problems
        .iter()
        .filter(|problem| problem.message == state::UNTAKEN)
        .filter_map(|problem| problem.rid.parse().ok())
        .collect();
    let mut service = Service {
        profile,
        dir,
        unit: service::unit_from_env(),
        is_node_running: false,
        is_subscribed: false,
        stalled: None,
        config_seen: None,
        tick: Instant::now() + state::HEARTBEAT,
        tracked: BTreeMap::new(),
        // What the copy step says is read again by it, never kept from a run before
        problems: last
            .problems
            .into_iter()
            .filter(|problem| {
                ![
                    state::KEPT_OUT_CHANGE,
                    state::COPY_FAILED,
                    state::COPY_WAITS,
                    state::UNTAKEN,
                ]
                .contains(&problem.message.as_str())
            })
            .filter(|problem| !state::is_cleared(problem, &cleared))
            .collect(),
        waits: last.waits,
        known_authors: last.known_authors,
        sweep: Sweep::Reading,
        sweep_retry: None,
        swept_with: Carriers::Some,
        alarms: Vec::new(),
        notices: Vec::new(),
        logged: BTreeSet::new(),
        copy_failed: BTreeMap::new(),
        copy_waits: BTreeMap::new(),
        not_yours: std::collections::HashSet::new(),
        refusals: node::Refusals::new(ended),
        copy_kept_out: BTreeMap::new(),
        untaken: BTreeMap::new(),
    };
    state::log(&service.dir, Level::Info, "rad carry started");
    service.read_heads(untaken);
    if let Err(error) = crate::probe::clear_leftover(&service.dir) {
        state::log(&service.dir, Level::Error, &error.to_string());
    }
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
    service.warn_of_no_seed();
    // With the node running, the first subscribe sweeps and judges every merge. With it down,
    // a pass over storage shows a merge that arrived while rad carry was off as waiting, and
    // it neither fetches nor pushes, since both ask the node first.
    service.is_node_running = node::running(&service.profile).is_some();
    if !service.is_node_running {
        match repos(service.profile.storage.path()) {
            Ok(rids) => {
                for rid in rids {
                    service.pass_repo(rid, &Wake::Start);
                }
            }
            Err(err) => state::log(&service.dir, Level::Error, &err.to_string()),
        }
    }
    service.config_seen = config::bytes(&service.dir);
    service.write_status();
    loop {
        // The heartbeat bounds the wait, so the status file's age tells `rad carry status`
        // whether the service still runs
        let timeout = service
            .next_due()
            .map_or(service.tick, |due| due.min(service.tick))
            .saturating_duration_since(Instant::now());
        // Most node events concern no merge, and come often on a node with peers
        let mut is_idle_event = false;
        service.refusals.begin_pass();
        let woken = receiver.recv_timeout(timeout);
        // Before anything is written, as the home may have been replaced since the last look
        service.check_home()?;
        match woken {
            Ok(Message::Connected(ended)) => {
                service.profile = match reloaded(&service.profile, load_profile()) {
                    Ok(profile) => profile,
                    Err(why) => return Err(service.stopped(&why)),
                };
                service.warn_of_no_seed();
                // Events before this subscribe were not seen, so a report may have
                // arrived unread, and nothing is pushed until every repo is read again
                service.stalled = None;
                service.sweep = Sweep::Reading;
                service.sweep_retry = None;
                service.read_heads(service.untaken.keys().copied().collect());
                service.is_subscribed = true;
                service.refusals.forget_shown(ended);
                service.pass_all();
            }
            Ok(Message::StreamEnded { is_node_running }) => {
                // Nothing is pushed until the next subscribe has read every repo again, also
                // when the node is already back, as after a quick restart
                service.is_subscribed = false;
                // The next subscribe reads the config again, and says anew that it names no seed
                service.logged.remove(NO_SEED);
                // A stall belongs to the stream that ended, and the next subscribe says anew
                service.stalled = None;
                service.sweep = Sweep::Reading;
                service.sweep_retry = None;
                if is_node_running {
                    state::log(
                        &service.dir,
                        Level::Info,
                        "The event stream of the Radicle CLI's node ended while that node runs, so rad carry subscribes again and reads every repository before pushing",
                    );
                } else {
                    service.is_node_running = false;
                    state::log(&service.dir, Level::Error, &node::not_running(service.unit));
                }
                service.write_status();
            }
            Ok(Message::SubscribeFailed(error)) => {
                // Said once per stall, as a retry every few seconds repeats it
                if service.stalled.is_none() {
                    state::log(
                        &service.dir,
                        Level::Error,
                        &format!(
                            "Couldn't subscribe to the events of the Radicle CLI's node, so nothing is pushed until it can ({error})"
                        ),
                    );
                }
                service.stalled = Some(format!(
                    "couldn't subscribe to the events of the Radicle CLI's node: {error}"
                ));
                service.write_status();
            }
            Ok(Message::Event(Event::RefsFetched { rid, updated, .. })) => {
                let changed: BTreeSet<String> = updated
                    .iter()
                    .filter(|update| !update.is_skipped())
                    .map(|update| update.name().to_string())
                    .collect();
                // A fetch that changed nothing still emits the event, and wakes nothing
                if changed.is_empty() {
                    is_idle_event = true;
                } else {
                    service.pass_repo(rid, &Wake::Changed(changed));
                }
            }
            Ok(Message::Event(Event::RefsSynced { rid, .. }))
                if service.untaken.contains_key(&rid) =>
            {
                service.drop_taken();
            }
            Ok(Message::Event(_)) => is_idle_event = true,
            Err(RecvTimeoutError::Timeout) => {}
            Err(RecvTimeoutError::Disconnected) => {
                return Err(Error::msg(
                    "listening to the node",
                    "the event thread stopped",
                ));
            }
        }
        // Timers run whatever woke the loop, as a busy node's events would otherwise keep
        // the timeout from ever firing
        service.check_home()?;
        let has_acted = service.run_due();
        if !is_idle_event || has_acted {
            service.write_status();
        }
    }
}

const NO_SEED: &str = "Your config names no seed, so rad carry can't check for newer work of yours before a push or a copy. Add a seed you use to preferredSeeds, then restart the node.";

const OTHER_HOME: &str = "your Radicle home is not the one rad carry started with. If no service runs rad carry, start it again";

/// Whether the home of `keystore` now has a different key than that of `user`, so what is
/// there is not for this run to write. A key file that is missing or cannot be read does not
/// say so.
fn has_other_key(keystore: &Keystore, user: &NodeId) -> bool {
    matches!(keystore.public_key(), Ok(Some(key)) if key != *user)
}

/// Writes `status`, unless the home of `keystore` was replaced by one with a different key. A pass
/// can outlast the home it began in, and the run loop looks only between passes.
fn write_status_of(keystore: &Keystore, user: &NodeId, dir: &Path, status: &state::Status) {
    if !has_other_key(keystore, user) {
        state::write_status(dir, status);
    }
}

/// The profile, tried for two seconds, as a save under way can leave config.json half written.
fn load_profile() -> Result<Profile, radicle::profile::Error> {
    for _ in 0..4 {
        if let Ok(profile) = Profile::load() {
            return Ok(profile);
        }
        thread::sleep(Duration::from_millis(500));
    }
    Profile::load()
}

/// The profile as the node that just came up has it, whose config.json may name other seeds than at
/// the last subscribe. The event thread, the status and the log stay with the home rad carry
/// started with, so rad carry stops for another home, or a different key in it.
fn reloaded(
    current: &Profile,
    loaded: Result<Profile, radicle::profile::Error>,
) -> Result<Profile, String> {
    let profile = loaded.map_err(|err| {
        format!("your Radicle profile does not load ({err}). If no service runs rad carry, start it again once it loads")
    })?;
    if profile.id() != current.id() || profile.home.path() != current.home.path() {
        return Err(OTHER_HOME.to_owned());
    }
    Ok(profile)
}

/// What start logs when the key cannot sign, with the fix a waiting merge names later.
fn no_key_line(fix: view::KeyFix, error: &str) -> String {
    let step = match fix {
        view::KeyFix::Command(command) => format!("Run {command}"),
        view::KeyFix::Instruction(step) => step.to_owned(),
    };
    format!(
        "Your Radicle CLI's private key cannot sign yet, so nothing is pushed. {step}. ({error})"
    )
}

/// Forwards the node's events, and says when the node comes and goes. Every subscribe says
/// Connected, the first and each after a stream ended, because events in the gap are lost
/// whether or not the node stopped in it. `ended` counts the streams that ended, at once, as the
/// messages wait while a pass runs.
fn listen(socket: &Path, sender: &mpsc::Sender<Message>, ended: &AtomicU64) {
    let mut is_streaming = false;
    // A node that takes a subscribe and ends the stream at once would otherwise set off a sweep,
    // which fetches every repo, every few seconds
    let mut pause = LISTEN_PAUSE;
    let mut since = Instant::now();
    loop {
        let node = Node::new(socket);
        let subscribed = node.subscribe(LISTEN_TIMEOUT);
        if let Err(error) = &subscribed
            && node.is_running()
            && sender
                .send(Message::SubscribeFailed(error.to_string()))
                .is_err()
        {
            return;
        }
        if let Ok(events) = subscribed {
            if sender
                .send(Message::Connected(ended.load(Ordering::SeqCst)))
                .is_err()
            {
                return;
            }
            is_streaming = true;
            since = Instant::now();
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
        // The stream ended: the node stopped, or will answer a fresh subscribe. A failed
        // subscribe after an ended stream says nothing again.
        if is_streaming {
            ended.fetch_add(1, Ordering::SeqCst);
            let message = Message::StreamEnded {
                is_node_running: node.is_running(),
            };
            if sender.send(message).is_err() {
                return;
            }
            is_streaming = false;
            pause = if since.elapsed() < LISTEN_SHORT {
                (pause * 2).min(BACKOFF[BACKOFF.len() - 1])
            } else {
                LISTEN_PAUSE
            };
        }
        thread::sleep(pause);
    }
}

/// The repo a queued act names, `None` for one that names none.
fn pending_repo(pending: &config::Pending) -> Option<RepoId> {
    pending.rid.as_deref()?.parse().ok()
}

/// Every repo in `due`, those a seed was slow with last, see `Refusals::slow_at`. One order for
/// publishes, copies and merges, as a seed that lets one time out is not asked again in that pass.
fn in_order(due: &[&BTreeSet<RepoId>], refusals: &node::Refusals) -> Vec<RepoId> {
    let rids: BTreeSet<RepoId> = due.iter().copied().flatten().copied().collect();
    let mut rids: Vec<RepoId> = rids.into_iter().collect();
    rids.sort_by_key(|rid| refusals.slow_at(*rid));
    rids
}

/// The repos in storage, by their directory names. Storage that cannot be listed is an error,
/// since a repo left out would have its reports go unread. A name that is no RID is no
/// repo, and is skipped.
pub fn repos(storage: &Path) -> Result<Vec<RepoId>, Error> {
    let context = || {
        format!(
            "listing the repositories in {}. Make sure rad carry's user can read that directory",
            storage.display()
        )
    };
    let mut rids = Vec::new();
    for entry in fs::read_dir(storage).context(context())? {
        let name = entry.context(context())?.file_name();
        if let Some(rid) = name
            .to_str()
            .and_then(|name| format!("rad:{name}").parse().ok())
        {
            rids.push(rid);
        }
    }
    Ok(rids)
}

impl Service {
    /// Runs what is due: a sweep retry, the heartbeat's queued acts, merge retries, and a pass
    /// over every merge when the config changed. Whether it did anything, so status shows what
    /// the timers did without waiting on the heartbeat.
    fn run_due(&mut self) -> bool {
        let now = Instant::now();
        let is_tick = now >= self.tick;
        let has_cleared = self.drop_cleared();
        let is_sweep_due = self.sweep_retry.is_some_and(|(_, due)| due <= now);
        let mut publishes = BTreeSet::new();
        let mut copies = BTreeSet::new();
        if is_tick {
            self.run_pending(|rid| rid.is_none());
            if let Some(config) = self.config() {
                publishes.extend(config.pending.iter().filter_map(pending_repo));
            }
            // A repo with something kept out too, as your own change from the Radicle CLI that
            // clears it only
            // announces your refs, which wakes nothing
            copies.extend(
                self.copy_failed
                    .keys()
                    .chain(self.copy_waits.keys())
                    .chain(self.copy_kept_out.keys())
                    .copied(),
            );
        }
        // A sweep judges every merge
        let merges: BTreeSet<RepoId> = self
            .tracked
            .iter()
            .filter(|(_, tracked)| {
                // Nothing else wakes a merge when its day is over. Read on the heartbeat from
                // the wall clock, because an `Instant` stands still while the computer sleeps
                tracked.retry.is_some_and(|(_, due)| due <= now)
                    || (is_tick
                        && tracked
                            .due
                            .is_some_and(|due| is_wake_due(due, state::now())))
            })
            .map(|(key, _)| key.rid)
            .filter(|_| !is_sweep_due)
            .collect();
        let mut has_acted = is_tick || has_cleared || is_sweep_due || !merges.is_empty();
        for rid in in_order(&[&publishes, &copies, &merges], &self.refusals) {
            if publishes.contains(&rid) {
                self.run_pending(|named| named == Some(rid));
            }
            if merges.contains(&rid) {
                self.pass_repo(rid, &Wake::Timer);
            } else if copies.contains(&rid) {
                self.copy_repo(rid);
            }
            self.write_status();
        }
        if is_tick {
            self.drop_taken();
        }
        if is_sweep_due {
            self.pass_all();
        }
        // `add`, `rm` and `report` tell a running service nothing but the file, and a merge that
        // waits on them may be on a 15 min backoff, so a change judges every merge again. A
        // write of the service's own costs one extra pass.
        let seen = config::bytes(&self.dir);
        if seen != self.config_seen {
            self.config_seen = seen;
            if let Some(config) = self.config() {
                self.sweep_again_for(&config);
            }
            match repos(self.profile.storage.path()) {
                Ok(rids) => self.pass_each(rids, &Wake::Config),
                Err(err) => self.log_once(Level::Error, err.to_string()),
            }
            has_acted = true;
        }
        // After the work, which a silent seed can make longer than a heartbeat
        if is_tick {
            self.tick = Instant::now() + state::HEARTBEAT;
        }
        has_acted
    }

    /// Keeps the head of your signed refs in `rid` after a push or a copy, until a seed has it. One
    /// that failed part way may have signed, so only a head still at `before` says it did not.
    fn note_written(&mut self, rid: RepoId, before: Option<Oid>) {
        match own_head(&self.profile, rid) {
            Ok(head) if head == before => {}
            Ok(Some(head)) => {
                self.untaken.insert(rid, Some(head));
                self.drop_taken();
            }
            Ok(None) => {}
            Err(err) => {
                self.untaken.insert(rid, None);
                self.log_once(Level::Error, format!("{rid}: {err}"));
            }
        }
    }

    /// Reads the head of your signed refs in each of `rids`, repos with work not known to be out yet,
    /// again after a start of rad carry or of the node. It stands for the head of then, which is at
    /// most as new. One that cannot be read keeps the head it had, if any, and its row in
    /// `status`.
    fn read_heads(&mut self, rids: Vec<RepoId>) {
        for rid in rids {
            match own_head(&self.profile, rid) {
                Ok(Some(head)) => {
                    self.untaken.insert(rid, Some(head));
                }
                Ok(None) => {
                    self.untaken.remove(&rid);
                }
                Err(err) => {
                    self.untaken.entry(rid).or_insert(None);
                    self.log_once(
                        Level::Error,
                        format!(
                            "{rid}: couldn't tell whether your last change there is out: {err}"
                        ),
                    );
                }
            }
        }
    }

    /// Forgets each head in `untaken` that a seed has by now, or whose repo is no longer stored or
    /// seeded, as this node then offers it to none. One that cannot be told stays.
    fn drop_taken(&mut self) {
        if self.untaken.is_empty() {
            return;
        }
        let Some(config) = self.config() else {
            return;
        };
        for (rid, head) in self.untaken.clone() {
            let is_stored = self.profile.storage.contains(&rid).unwrap_or(true);
            let seeding = node::seeding(&self.profile, &rid);
            if !is_stored || matches!(seeding, Ok(Seeding::NotSeeded)) {
                self.untaken.remove(&rid);
                continue;
            }
            if head.is_none() {
                self.read_heads(vec![rid]);
            }
            let Some(Some(head)) = self.untaken.get(&rid).copied() else {
                continue;
            };
            match node::is_taken(&self.profile, &config, rid, head) {
                Ok(true) => {
                    self.untaken.remove(&rid);
                }
                Ok(false) => {}
                Err(err) => self.log_once(Level::Error, format!("{rid}: {err}")),
            }
        }
    }

    /// Drops the problems `rad carry status --clear` cleared. Whether any went.
    fn drop_cleared(&mut self) -> bool {
        let cleared = state::read_cleared(&self.dir);
        let before = self.problems.len();
        self.problems
            .retain(|problem| !state::is_cleared(problem, &cleared));
        self.problems.len() != before
    }

    fn next_due(&self) -> Option<Instant> {
        self.tracked
            .values()
            .filter_map(|tracked| tracked.retry.map(|(_, due)| due))
            .chain(self.sweep_retry.map(|(_, due)| due))
            .min()
    }

    /// Logs `line` the first time a run reads it, for what every pass reads again.
    fn log_once(&mut self, level: Level, line: String) {
        if self.logged.insert(line.clone()) {
            state::log(&self.dir, level, &line);
        }
    }

    /// Logs `NO_SEED` where it is true, once at start and once each time the config is read
    /// again.
    fn warn_of_no_seed(&mut self) {
        if node::names_no_seed(&self.profile) {
            self.log_once(Level::Error, NO_SEED.to_owned());
        }
    }

    /// The config, `None` when it cannot be read, logged. Nothing is judged then, because
    /// standing read as empty would read every paused or reported node as not added.
    fn config(&mut self) -> Option<Config> {
        match config::load(&self.dir) {
            Ok(config) => Some(config),
            Err(err) => {
                // Once, as the heartbeat asks again every minute
                self.log_once(
                    Level::Error,
                    format!("{err}. Nothing is judged or pushed until it can be read."),
                );
                None
            }
        }
    }

    fn pass_all(&mut self) {
        self.is_node_running = node::running(&self.profile).is_some();
        let rids = match repos(self.profile.storage.path()) {
            Ok(rids) => rids,
            Err(err) => {
                self.unlisted(&err);
                return;
            }
        };
        // A repo gone from storage leaves no pass to judge its merges, so their retries and
        // days go too
        self.tracked.retain(|key, _| rids.contains(&key.rid));
        self.waits.retain(state::now(), |key| {
            key.split_once('/')
                .and_then(|(rid, _)| rid.parse().ok())
                .is_some_and(|rid| rids.contains(&rid))
        });
        // A merge that waited only for the sweep is judged at once when it finishes, not on
        // the backoff it took while waiting
        let wake = if self.sweep == Sweep::Done {
            Wake::Start
        } else {
            self.sweep_repos(&rids);
            if self.sweep == Sweep::Done {
                Wake::Swept
            } else {
                Wake::Start
            }
        };
        self.pass_each(rids, &wake);
    }

    fn pass_each(&mut self, rids: Vec<RepoId>, wake: &Wake) {
        let is_first = self.tracked.is_empty();
        for rid in in_order(&[&rids.into_iter().collect()], &self.refusals) {
            self.pass_repo(rid, wake);
            if is_first {
                state::renew_status(&self.dir);
            } else {
                self.write_status();
            }
        }
    }

    /// The start sweep: fetches every watched repo, reads every report and runs what `rm`
    /// and `report` queued, before anything is pushed. A watched repo it cannot fetch keeps every
    /// push in every repo waiting, because standing is global and an unread report could
    /// sit in that repo.
    fn sweep_repos(&mut self, rids: &[RepoId]) {
        if !self.is_subscribed {
            // The next subscribe sweeps, and a sweep with no subscription would miss what arrives
            self.sweep = Sweep::Reading;
            self.sweep_retry = None;
            return;
        }
        let Some(mut node) = node::running(&self.profile) else {
            // The stream is live but the node did not answer, so no message will come to sweep
            // again, and the timer does
            self.log_once(
                Level::Error,
                "The Radicle CLI's node did not answer, so the reports will be read again shortly"
                    .to_owned(),
            );
            self.stalled = Some("the Radicle CLI's node did not answer".to_owned());
            self.sweep = Sweep::Reading;
            self.arm_sweep_retry();
            return;
        };
        if self.sweep == Sweep::Reading && self.sweep_retry.is_none() {
            state::log(
                &self.dir,
                Level::Info,
                "Reading the reports in every repository before pushing anything",
            );
        }
        let user = *self.profile.id();
        let mut watched = Vec::new();
        // A repo that cannot be told watched or not may need the fetch it would skip, so it is
        // unread
        let mut unknown = Vec::new();
        for rid in rids {
            match is_watched(&self.profile, *rid, &user) {
                Ok(true) => watched.push(*rid),
                Ok(false) => {}
                Err(reason) => unknown.push((*rid, unreadable(&self.profile, *rid, &reason))),
            }
        }
        let profile = self.profile.clone();
        let dir = self.dir.clone();
        let unit = self.unit;
        let carriers = match config::load(&self.dir) {
            Ok(config) => Carriers::of(&config),
            Err(err) => {
                self.log_once(
                    Level::Error,
                    format!("Couldn't read your carriers ({err}), so a repository no other node is known to seed counts as unread"),
                );
                Carriers::Some
            }
        };
        let mut unpublished = Vec::new();
        let mut unread_unpublished = Vec::new();
        let mut seeds: BTreeMap<String, Vec<String>> = BTreeMap::new();
        // Taken out for the sweep, whose report reads borrow the service
        let mut refusals = std::mem::take(&mut self.refusals);
        let mut unread = sweep(
            &watched,
            |rid| {
                let fetched = node::fetch(&mut node, &profile, rid, &mut refusals)
                    .map_err(|err| err.to_string());
                state::renew_status(&dir);
                // A seed that refused it may still have it, so status leaves that to the log
                let is_unpublished =
                    matches!(&fetched, Ok(Fetched::Unpublished { dropped }) if dropped.is_empty());
                match swept(
                    fetched,
                    || is_only_users(&profile, rid, &user),
                    carriers,
                    unit,
                    rid,
                ) {
                    Ok(Swept::Fetched) => Ok(()),
                    Ok(Swept::Unpublished { dropped }) => {
                        unpublished.push((rid, dropped));
                        Ok(())
                    }
                    Err((why, missed)) => {
                        if is_unpublished {
                            unread_unpublished.push(rid.to_string());
                        }
                        if !missed.is_empty() {
                            seeds.insert(
                                rid.to_string(),
                                missed.iter().map(ToString::to_string).collect(),
                            );
                        }
                        Err(why)
                    }
                }
            },
            |rid| self.read_reports(rid),
        );
        self.refusals = refusals;
        // A repo that is not watched stops no push of rad carry's, but its reports still
        // count, so one that cannot be read stops every push as a watched one does
        for rid in rids
            .iter()
            .filter(|rid| !watched.contains(rid) && !unknown.iter().any(|(at, _)| at == *rid))
        {
            if let Err(reason) = self.read_reports(*rid) {
                unread.push((*rid, reason));
            }
        }
        unread.extend(unknown);
        for (rid, dropped) in unpublished {
            self.log_once(
                Level::Info,
                if dropped.is_empty() {
                    format!("{rid}: no other node is known to seed it and none wrote to it, so it has no report")
                } else {
                    format!(
                        "{rid}: {}, and no carrier is added, so no report in it can pause a node",
                        no_seed_has(&dropped)
                    )
                },
            );
        }
        for (rid, reason) in &unread {
            state::log(
                &self.dir,
                Level::Error,
                &format!(
                    "{rid}: couldn't read its reports, so nothing is pushed in any repository yet ({reason})"
                ),
            );
        }
        let unread: Vec<String> = unread.into_iter().map(|(rid, _)| rid.to_string()).collect();
        self.run_pending(|_| true);
        if unread.is_empty() {
            state::log(
                &self.dir,
                Level::Info,
                "Read the reports in every repository, so pushes can go ahead",
            );
            self.sweep = Sweep::Done;
            self.sweep_retry = None;
            self.swept_with = carriers;
            self.stalled = None;
        } else {
            let step = self
                .sweep_retry
                .map_or(0, |(step, _)| step + 1)
                .min(BACKOFF.len() - 1);
            self.sweep_retry = Some((step, Instant::now() + BACKOFF[step]));
            self.sweep = Sweep::Unread {
                rids: unread,
                seeds,
                unpublished: unread_unpublished,
            };
        }
    }

    /// The lock, `None` at once while another command holds it, or where it cannot be taken, which is
    /// logged, or in a home that now has a different key, whose config is not for this run to
    /// save.
    fn try_lock(&self) -> Option<config::Lock> {
        let lock = config::try_lock(&self.dir).unwrap_or_else(|err| {
            state::log(&self.dir, Level::Error, &err.to_string());
            None
        });
        lock.filter(|_| !self.is_home_replaced())
    }

    /// Replaces each queued publish that names no repo with one per repo where the user is a
    /// delegate and the report is not yet published, under the lock. `None` when the config
    /// cannot be read or written, which is logged, or while another command holds the lock.
    fn spread_publishes(&mut self) -> Option<Config> {
        let _lock = self.try_lock()?;
        let mut config = self.config()?;
        let (delegate, unknown) = match delegate_repos(&self.profile) {
            Ok(found) => found,
            Err(err) => {
                self.log_once(
                    Level::Error,
                    format!("{err}, so a report's publishes stay queued until it can"),
                );
                return None;
            }
        };
        let spread: Vec<config::Pending> = config
            .pending
            .iter()
            .filter(|pending| pending.act == Act::Publish && pending.rid.is_none())
            .cloned()
            .collect();
        let before = config.pending.clone();
        // A repo that could not be told may be one to publish in, so the publish that names no
        // repo stays queued until every repo can be told, and the rest are published meanwhile
        for reason in &unknown {
            self.log_once(
                Level::Error,
                format!("A report's publish stays queued: {reason}"),
            );
        }
        if unknown.is_empty() {
            config
                .pending
                .retain(|pending| !(pending.act == Act::Publish && pending.rid.is_none()));
        }
        for pending in spread {
            let published = config
                .reported(&pending.nid)
                .map(|reported| reported.published.clone())
                .unwrap_or_default();
            if delegate.is_empty() && unknown.is_empty() {
                state::log(
                    &self.dir,
                    Level::Error,
                    &format!(
                        "The report of node {} reached no other node, as you are a delegate of no repository the Radicle CLI's node seeds. Report that node on each of your other nodes too",
                        pending.nid
                    ),
                );
            }
            for rid in &delegate {
                let rid = rid.to_string();
                let entry = config::Pending {
                    act: Act::Publish,
                    nid: pending.nid,
                    rid: Some(rid.clone()),
                };
                if !published.contains(&rid) && !config.pending.contains(&entry) {
                    config.pending.push(entry);
                }
            }
        }
        // Unchanged while a repo stays unreadable, so the config is not rewritten every pass
        if config.pending != before
            && let Err(error) = config::save(&self.dir, &config)
        {
            state::log(&self.dir, Level::Error, &error.to_string());
            return None;
        }
        Some(config)
    }

    /// Reads `rid`'s reports and takeover notices. A report pauses the node its ref
    /// names, unless that node is reported, the report's writer is reported, or `add`
    /// answered it. Nothing read here ever lifts a pause.
    fn read_reports(&mut self, rid: RepoId) -> Result<(), String> {
        let read = read_repo_reports(&self.profile, rid);
        let read = match read {
            Ok(read) => read,
            Err(err) => {
                self.log_once(
                    Level::Error,
                    format!("{rid}: cannot read its reports ({err})"),
                );
                return Err(err);
            }
        };
        for why in &read.ignored {
            self.log_once(Level::Info, format!("{rid}: ignored {why}"));
        }
        let rid_text = rid.to_string();
        for by in &read.alarms {
            self.log_once(
                Level::Error,
                format!(
                    "{rid}: node {by} published a report naming the Radicle CLI's node, which rad carry ignores. Report the node that tried: `{}`",
                    view::carry_command(self.unit, &format!("report {by}"))
                ),
            );
        }
        self.alarms.retain(|alarm| alarm.rid != rid_text);
        self.alarms
            .extend(read.alarms.iter().map(|by| state::Alarm {
                rid: rid_text.clone(),
                by: by.to_string(),
            }));
        for notice in &read.notices {
            let act = match notice.act.as_deref() {
                Some("writer") => "become your writing node",
                Some("new-key") => "replace your identity with a new one",
                _ => "take over",
            };
            self.log_once(
                Level::Error,
                format!(
                    "{rid}: node {} published a notice that it will {act} a day after the notice. If you did not ask for this, report that node: `{}`",
                    notice.by,
                    view::carry_command(self.unit, &format!("report {}", notice.by))
                ),
            );
        }
        self.notices.retain(|notice| notice.rid != rid_text);
        self.notices
            .extend(read.notices.iter().map(|notice| state::Notice {
                rid: rid_text.clone(),
                by: notice.by.to_string(),
                act: notice.act.clone(),
            }));
        if read.reports.is_empty() {
            return Ok(());
        }
        let config = self.config().ok_or("cannot read your carriers")?;
        let is_replaced = || self.is_home_replaced();
        let applied = match record_reports(&self.dir, config, rid, read.reports, is_replaced) {
            Ok(Some(applied)) => applied,
            // The run loop logs it, and stops
            Ok(None) => return Err(OTHER_HOME.to_owned()),
            Err(err) => {
                state::log(&self.dir, Level::Error, &err.to_string());
                return Err(err.to_string());
            }
        };
        for by in &applied.from_reported {
            self.log_once(
                Level::Info,
                format!("{rid}: ignored a report from node {by}, which was reported stolen"),
            );
        }
        for (nid, name) in &applied.reported {
            self.log_reported(rid, nid, name);
        }
        for (nid, by, name) in applied.paused {
            let who = name.map_or_else(
                || format!("node {nid}"),
                |name| crate::log_who(&state::printable(&name), &nid),
            );
            state::log(
                &self.dir,
                Level::Error,
                &format!(
                    "Paused {who}: node {by} asked for the pause in {rid}. Nothing the paused node signed is pushed while it is paused. If it was taken, report it: `{}`. If it is safe, add it again: `{}`",
                    view::carry_command(self.unit, &format!("report {nid}")),
                    view::carry_command(self.unit, &format!("add {nid}")),
                ),
            );
        }
        Ok(())
    }

    /// Logs a node taken as reported because the user's own report in `rid` names it.
    fn log_reported(&self, rid: RepoId, nid: &NodeId, name: &str) {
        state::log(
            &self.dir,
            Level::Error,
            &format!(
                "{} was reported stolen before this restore, as your own report in {rid} says. Nothing that node signed is pushed or copied",
                if name == nid.to_string() {
                    format!("Node {nid}")
                } else {
                    crate::log_who(&state::printable(name), nid)
                }
            ),
        );
    }

    /// Reads the reports of every repo in storage and applies them to `config`,
    /// saving it if one paused a node. The caller holds the lock. A repo that cannot be read is
    /// an error and marks the sweep unread, because a report in it could name the node about
    /// to be pushed for.
    fn apply_stored_reports(&mut self, config: &mut Config) -> Result<(), Error> {
        // The home may have been replaced while the caller waited for the lock
        if self.is_home_replaced() {
            return Err(Error::refusal(OTHER_HOME));
        }
        let profile = self.profile.clone();
        let rids = match repos(profile.storage.path()) {
            Ok(rids) => rids,
            Err(err) => {
                self.unlisted(&err);
                return Err(err);
            }
        };
        let reports = match stored_reports(&rids, |rid| read_repo_reports(&profile, rid)) {
            Ok(reports) => reports,
            Err((rid, reason)) => {
                self.log_once(
                    Level::Error,
                    format!(
                        "{rid}: couldn't read its reports, so nothing is pushed in any repository yet ({reason})"
                    ),
                );
                self.sweep.mark_unread(rid);
                // A push runs only after a sweep that started subscribed
                self.arm_sweep_retry();
                return Err(Error::msg(
                    "reading every report before the push",
                    format!("{rid}: {reason}"),
                ));
            }
        };
        let now = state::now();
        let mut paused = Vec::new();
        let mut reported = Vec::new();
        let mut has_changed = false;
        for (rid, reports) in reports {
            let applied = apply_reports(config, rid, reports, now);
            has_changed |= applied.has_changed;
            reported.extend(applied.reported.into_iter().map(|report| (rid, report)));
            paused.extend(applied.paused.into_iter().map(|pause| (rid, pause)));
        }
        if !has_changed {
            return Ok(());
        }
        config::save(&self.dir, config)
            .map_err(|err| Error::msg("recording a pause", err.to_string()))?;
        for (rid, (nid, name)) in reported {
            self.log_reported(rid, &nid, &name);
        }
        for (rid, (nid, by, name)) in paused {
            let who = name.map_or_else(
                || format!("node {nid}"),
                |name| crate::log_who(&state::printable(&name), &nid),
            );
            state::log(
                &self.dir,
                Level::Error,
                &format!(
                    "Paused {who}: node {by} asked for the pause in {rid}. Nothing the paused node signed is pushed while it is paused. If it was taken, report it: `{}`. If it is safe, add it again: `{}`",
                    view::carry_command(self.unit, &format!("report {nid}")),
                    view::carry_command(self.unit, &format!("add {nid}")),
                ),
            );
        }
        Ok(())
    }

    /// Runs what `rm` and `report` queued while the node was down, of what `is_due` takes, by the
    /// repo it names. An act that fails stays queued, logged, for the next pass. Pushes do not
    /// wait on it, because standing is already written: what is queued only tells the node and the
    /// network. Once the sweep is done, nothing runs while another command holds the lock, as
    /// `rad carry report` holds it for as long as it asks your seeds, and what ran is recorded
    /// under it. The sweep itself does not wait for the lock and tries them all the same, because
    /// each is tried before the first push.
    fn run_pending(&mut self, is_due: impl Fn(Option<RepoId>) -> bool) {
        // What a home with a different key has queued is for its own node and user
        if self.is_home_replaced() {
            return;
        }
        let Some(config) = self.config() else {
            return;
        };
        if !config
            .pending
            .iter()
            .any(|pending| is_due(pending_repo(pending)))
        {
            return;
        }
        if self.sweep == Sweep::Done && self.try_lock().is_none() {
            return;
        }
        let Some(mut node) = node::running(&self.profile) else {
            return;
        };
        let user = *self.profile.id();
        // A publish queued where the profile did not load names no repo, so it is spread over
        // every repo where the user is a delegate before it runs. Not before a subscribe has loaded
        // the profile again, as a key file missing until then does not tell whose home this is
        let config = if self.is_subscribed
            && is_due(None)
            && config
                .pending
                .iter()
                .any(|pending| pending.act == Act::Publish && pending.rid.is_none())
        {
            // Unspread, those publishes stay queued and the other acts still run, as a Block of
            // a reported node must not wait on a repo that cannot be read
            self.spread_publishes().unwrap_or(config)
        } else {
            config
        };
        let mut done = Vec::new();
        let mut said = Vec::new();
        let mut queued: Vec<_> = config
            .pending
            .iter()
            .filter(|pending| is_due(pending_repo(pending)))
            .collect();
        queued.sort_by_key(|pending| {
            pending_repo(pending).and_then(|rid| self.refusals.slow_at(rid))
        });
        for pending in queued {
            let nid = pending.nid;
            // Only one that could not be spread, or is left for the next pass
            if pending.act == Act::Publish && pending.rid.is_none() {
                continue;
            }
            if nid == user {
                let line = format!(
                    "Dropped a queued {:?} naming the Radicle CLI's node, which rad carry never acts on",
                    pending.act
                );
                self.log_once(Level::Error, line.clone());
                said.push(line);
                done.push(pending.clone());
                continue;
            }
            let ran = |result: Result<String, String>| match result {
                Ok(line) => Ran::Done(Level::Info, line),
                Err(err) => Ran::Failed(err),
            };
            let ran = match pending.act {
                Act::Block => ran(node
                    .block(nid)
                    .map(|_| format!("Blocked node {nid}"))
                    .map_err(|err| err.to_string())),
                // An unfollow deletes a block too, so a reported node is never unfollowed
                Act::Unfollow if config.reported(&nid).is_some() => Ran::Done(
                    Level::Info,
                    format!(
                        "Left node {nid} blocked, as it was reported, in place of unfollowing it"
                    ),
                ),
                Act::Unfollow => ran(unfollow_unless_blocked(&self.profile, &mut node, nid)),
                // The home may have been replaced while the node was stopped, and what seeds showed
                // of it is only forgotten at the next subscribe
                Act::Publish if !self.is_subscribed => continue,
                Act::Publish => match (
                    pending.rid.as_deref().map(str::parse::<RepoId>),
                    config.reported(&nid),
                ) {
                    (Some(Ok(rid)), Some(reported)) => match report::publish_report(
                        &self.profile,
                        &self.dir,
                        rid,
                        &config,
                        reported,
                        &mut self.refusals,
                    ) {
                        Err(err) if err.is_wait => Ran::Waits(format!(
                            "{rid}: the report of node {nid} is not published yet, {err}"
                        )),
                        published => ran(published
                            .map(|()| report_line(&self.profile, &config, rid, &nid))
                            .map_err(|err| format!("{rid}: {err}"))),
                    },
                    _ => Ran::Done(
                        Level::Error,
                        format!(
                            "Dropped a queued publish of node {nid}'s report, which names no report or no repository"
                        ),
                    ),
                },
            };
            match ran {
                Ran::Done(level, line) => {
                    self.log_once(level, line.clone());
                    said.push(line);
                    done.push(pending.clone());
                }
                Ran::Waits(line) => self.log_once(Level::Info, line),
                Ran::Failed(err) => {
                    self.log_once(
                        Level::Error,
                        format!("Queued for node {nid}, failed and kept queued: {err}"),
                    );
                }
            }
            state::renew_status(&self.dir);
        }
        if done.is_empty() {
            return;
        }
        // Unrecorded, what ran stays queued and runs again, unlogged. An Unfollow then undoes a
        // `rad follow` typed in between
        let Some(_lock) = self.try_lock() else {
            return;
        };
        let Some(mut config) = self.config() else {
            return;
        };
        config.pending.retain(|pending| !done.contains(pending));
        for pending in done.iter().filter(|pending| pending.act == Act::Publish) {
            if let (Some(rid), Some(reported)) = (
                &pending.rid,
                config
                    .reported
                    .iter_mut()
                    .find(|reported| reported.nid == pending.nid),
            ) && !reported.published.contains(rid)
            {
                reported.published.push(rid.clone());
            }
        }
        if let Err(error) = config::save(&self.dir, &config) {
            state::log(&self.dir, Level::Error, &error.to_string());
            return;
        }
        // Queued anew, it is logged anew
        for line in said {
            self.logged.remove(&line);
        }
    }

    /// Storage could not be listed, so a repo's reports may go unread: nothing is pushed
    /// until a sweep lists and reads every repo again.
    fn unlisted(&mut self, err: &Error) {
        self.log_once(
            Level::Error,
            format!("{err}. Nothing is pushed in any repository until it can be listed"),
        );
        self.stalled = Some("your storage cannot be listed".to_owned());
        self.sweep = Sweep::Reading;
        self.arm_sweep_retry();
    }

    /// Moves each due retry of `rid`'s merges a step on, for a pass that could not judge them,
    /// so the timer does not fire again at once.
    fn defer_repo(&mut self, rid: RepoId) {
        let now = Instant::now();
        for tracked in self.tracked.iter_mut().filter(|(key, _)| key.rid == rid) {
            if let Some((step, due)) = tracked.1.retry
                && due <= now
            {
                let step = (step + 1).min(BACKOFF.len() - 1);
                tracked.1.retry = Some((step, now + BACKOFF[step]));
            }
        }
    }

    /// Sets the next sweep unless one is still due, a step further on the backoff than one that
    /// already fired, so a repo that never reads is swept on the backoff and not in a loop.
    fn arm_sweep_retry(&mut self) {
        let now = Instant::now();
        let step = match self.sweep_retry {
            Some((_, due)) if due > now => return,
            Some((step, _)) => (step + 1).min(BACKOFF.len() - 1),
            None => 0,
        };
        self.sweep_retry = Some((step, now + BACKOFF[step]));
    }

    /// Sends a finished sweep back to reading, to run at once, when it ran with no carrier added
    /// and `config` has one, as `add` does not tell a running service.
    fn sweep_again_for(&mut self, config: &Config) {
        if must_sweep_again(&self.sweep, self.swept_with, Carriers::of(config)) {
            state::log(
                &self.dir,
                Level::Info,
                "A carrier is added, so rad carry reads the reports in every repository again before pushing or copying anything",
            );
            self.sweep = Sweep::Reading;
            self.sweep_retry = Some((0, Instant::now()));
        }
    }

    /// Reads `rid`'s reports, judges again every user Merge in it, then copies into your
    /// namespace what nodes you added signed on its issues and patches.
    fn pass_repo(&mut self, rid: RepoId, wake: &Wake) {
        self.judge_repo(rid, wake);
        // After the merges, so a Merge this pass pushed is in your history before the copy
        // reads it, and whatever stopped the merges short, as the copy reads storage on its own
        self.copy_repo(rid);
    }

    /// Reads `rid`'s reports, then judges again every user Merge in it.
    fn judge_repo(&mut self, rid: RepoId, wake: &Wake) {
        self.is_node_running = node::running(&self.profile).is_some();
        // A report that cannot be read or recorded could name any node, so every push
        // waits for the next full sweep
        // read_reports logged why
        if self.read_reports(rid).is_err() {
            self.sweep.mark_unread(rid);
            if self.is_subscribed {
                self.arm_sweep_retry();
            }
        }
        let Some(config) = self.config() else {
            self.defer_repo(rid);
            return;
        };
        let mut errors = Vec::new();
        let found = discover(&self.profile, rid, &config, &mut errors);
        for error in errors {
            self.log_once(Level::Error, error);
        }
        let Some(Discovered {
            merges,
            default_branch,
        }) = found
        else {
            self.defer_repo(rid);
            return;
        };
        let keys: BTreeSet<Key> = merges
            .iter()
            .map(|found| key(rid, &found.carried))
            .collect();
        self.tracked
            .retain(|key, _| key.rid != rid || keys.contains(key));
        let prefix = format!("{rid}/");
        let present: BTreeSet<String> = merges
            .iter()
            .map(|found| waiting_key(rid, &found.carried))
            .collect();
        self.waits.retain(state::now(), |key| {
            !key.starts_with(&prefix) || present.contains(key)
        });
        for found in merges {
            let key = key(rid, &found.carried);
            let reset = match wake {
                Wake::Changed(changed) => changed.iter().any(|name| {
                    name.ends_with(&format!(
                        "/refs/cobs/xyz.radicle.patch/{}",
                        found.carried.patch
                    )) || Some(name) == default_branch.as_ref()
                        || name.contains("/refs/carry/")
                }),
                Wake::Swept | Wake::Config => true,
                Wake::Start | Wake::Timer => false,
            };
            self.judge(key, found, &config, reset);
        }
    }

    /// Copies into your namespace what nodes you added signed on issues and patches in `rid`.
    /// It writes as you, so it waits for what a push waits for: the sweep's read of every
    /// report, the node, your Radicle CLI's private key, and standing and every stored report
    /// read again under the lock right before the write.
    fn copy_repo(&mut self, rid: RepoId) {
        if self.sweep != Sweep::Done {
            return;
        }
        self.copy_waits.remove(&rid);
        match node::seeding(&self.profile, &rid) {
            Ok(Seeding::Seeded(_)) => {}
            Ok(Seeding::NotSeeded) => {
                self.copy_failed.remove(&rid);
                self.copy_kept_out.remove(&rid);
                return;
            }
            Err(err) => {
                self.log_once(Level::Error, format!("{rid}: {err}"));
                self.copy_failed.insert(
                    rid,
                    format!("not copying, as the seeding policy cannot be read ({err})"),
                );
                return;
            }
        }
        // `config` logs why it cannot be read
        let Some(config) = self.config() else {
            self.copy_failed.insert(
                rid,
                "not copying, as your carriers cannot be read. `rad carry log` says why".to_owned(),
            );
            return;
        };
        match self.read_copies(rid, &config) {
            Some(copies) if !copies.is_empty() => {}
            Some(_) => {
                self.copy_failed.remove(&rid);
                return;
            }
            None => return,
        }
        // The pass after the node answers again copies it, as the sweep passes every repo
        if node::running(&self.profile).is_none() {
            return;
        }
        if let Err(error) = self.profile.signer() {
            let why = format!(
                "not copying into your namespace until your Radicle CLI's private key can sign ({error})"
            );
            self.log_once(Level::Error, format!("{rid}: {why}"));
            self.copy_failed.insert(rid, why);
            return;
        }
        if let Err(refusal) = node::ask_seeds(&self.profile, &config, rid, &mut self.refusals) {
            if refusal.is_wait {
                self.log_once(Level::Info, format!("{rid}: not copying yet, {refusal}"));
                self.copy_failed.remove(&rid);
                self.copy_waits.insert(rid, refusal.to_string());
                return;
            }
            let why = format!(
                "not copying into your namespace yet, tried again every minute ({refusal})"
            );
            self.log_once(Level::Error, format!("{rid}: {why}"));
            self.copy_failed.insert(rid, why);
            return;
        }
        let dir = self.dir.clone();
        let took = config::lock(&self.dir, || {
            state::log(
                &dir,
                Level::Info,
                "Waiting for another rad carry command to finish before copying",
            );
        });
        let mut lock = match took {
            Ok(took) => took.into_lock(),
            Err(err) => {
                let why = format!("couldn't take the lock to copy ({err})");
                state::log(&self.dir, Level::Error, &format!("{rid}: {why}"));
                self.copy_failed.insert(rid, why);
                return;
            }
        };
        // Asked again, as the node may have stopped while this waited on the lock
        if node::running(&self.profile).is_none() {
            return;
        }
        let mut config = match config::load(&self.dir) {
            Ok(config) => config,
            Err(err) => {
                let why = format!("not copying, as your carriers cannot be read ({err})");
                self.log_once(Level::Error, format!("{rid}: {why}"));
                self.copy_failed.insert(rid, why);
                return;
            }
        };
        // `add` may have added the first carrier since the sweep, which then reads every repo
        // again and copies this after it
        self.sweep_again_for(&config);
        if self.sweep != Sweep::Done {
            return;
        }
        // A report that reached storage while rad carry missed its event still stops this
        if let Err(failure) = self.apply_stored_reports(&mut config) {
            let why = format!("not copying ({failure})");
            self.log_once(Level::Error, format!("{rid}: {why}"));
            self.copy_failed.insert(rid, why);
            return;
        }
        // A read that fails records why itself
        let Some(copies) = self.read_copies(rid, &config) else {
            return;
        };
        if copies.is_empty() {
            self.copy_failed.remove(&rid);
            return;
        }
        let lines: Vec<String> = copies
            .iter()
            .map(|copy| copied_line(copy, rid, &config))
            .collect();
        lock.note(&format!("Copying into your namespace in {rid}"));
        let before = own_head(&self.profile, rid).ok().flatten();
        let outcomes = match copy::write(
            &self.profile,
            &self.dir,
            rid,
            &copies,
            &config,
            &self.refusals,
        ) {
            Ok(outcomes) => outcomes,
            Err(err) if err.is_wait => {
                self.log_once(Level::Info, format!("{rid}: not copying yet, {err}"));
                lock.note(&format!("Not copied yet in {rid}, {err}"));
                self.copy_failed.remove(&rid);
                self.copy_waits.insert(rid, err.to_string());
                return;
            }
            Err(err) => vec![Err(err.to_string()); copies.len()],
        };
        let mut failed = 0;
        let mut last_error = String::new();
        for ((copy, line), outcome) in copies.iter().zip(&lines).zip(outcomes) {
            match outcome {
                Ok(()) => state::log(&self.dir, Level::Info, line),
                Err(err) => {
                    failed += 1;
                    last_error.clone_from(&err);
                    // Once per run, as it is tried again every minute until it goes through
                    self.log_once(
                        Level::Error,
                        format!(
                            "{rid}: couldn't copy {} {} into your namespace, so it will be tried again every minute: {err}",
                            copy.kind.noun(),
                            copy.object,
                        ),
                    );
                }
            }
        }
        self.note_written(rid, before);
        if failed == 0 {
            self.copy_failed.remove(&rid);
            lock.note(&format!("Copied into your namespace in {rid}"));
        } else {
            let failed = if failed == 1 {
                "1 issue or patch".to_owned()
            } else {
                format!("{failed} issues or patches")
            };
            self.copy_failed.insert(
                rid,
                format!("couldn't copy {failed} into your namespace, tried again every minute ({last_error})"),
            );
            lock.note(&format!(
                "Couldn't copy {failed} into your namespace in {rid}"
            ));
        }
    }

    /// What the copy step would write in `rid`, `None` when the repo cannot be read, which is
    /// logged. Each tip it leaves out is logged once, with why.
    fn read_copies(&mut self, rid: RepoId, config: &Config) -> Option<Vec<copy::Copy>> {
        let user = *self.profile.id();
        let read = self
            .profile
            .storage
            .repository(rid)
            .context("opening the repo")
            .and_then(|repo| copy::read(&repo, &user, config, &mut self.not_yours));
        match read {
            Ok(read) => {
                for line in read.skipped {
                    self.log_once(Level::Info, line);
                }
                let mut kept_out = read.kept_out;
                // A Merge the merge step refused, or `add` set aside, would keep every later
                // change to that patch out for good. A patch it has not judged yet, as when
                // this pass deferred the merges, is no claim, and one with a Merge of yours
                // done, merged or replaced by a later merge, needs nothing from the user
                for (patch, subject) in read.unpushed {
                    let states: Vec<&State> = self
                        .tracked
                        .iter()
                        .filter(|(key, _)| key.rid == rid && *key.patch == patch)
                        .map(|(_, tracked)| &tracked.state)
                        .collect();
                    let is_refused = states.contains(&&State::Refused)
                        && !states.contains(&&State::Waiting)
                        && !states.contains(&&State::Done);
                    if is_refused {
                        kept_out.push(copy::KeptOut {
                            subject,
                            why: format!(
                                "it has a merge of yours that rad carry will not push, so nothing later on this patch will be copied until a later merge of it is pushed. See {}",
                                copy::KEPT_OUT_URL
                            ),
                        });
                    }
                }
                if kept_out.is_empty() {
                    self.copy_kept_out.remove(&rid);
                } else {
                    self.copy_kept_out.insert(rid, kept_out);
                }
                Some(read.copies)
            }
            Err(err) => {
                // What it kept out when it last read the repo stays shown beside the error, as
                // a `!` that turns into nothing would say all is well. The next heartbeat
                // reads it again
                let why = format!("not copying ({err})");
                self.log_once(Level::Error, format!("{rid}: {why}"));
                self.copy_failed.insert(rid, why);
                None
            }
        }
    }

    /// Judges one carried merge and pushes it when the rule says so. A merge waiting on its
    /// backoff fetches nothing until the retry falls due or an event resets it.
    fn judge(&mut self, key: Key, found: Found, config: &Config, reset: bool) {
        let known = self
            .tracked
            .get(&key)
            .filter(|tracked| tracked.carried == found.carried);
        let is_due = match known.and_then(|tracked| tracked.retry) {
            Some((_, due)) => reset || due <= Instant::now(),
            None => true,
        };
        let step = known
            .and_then(|tracked| tracked.retry)
            .map_or(0, |(step, _)| if reset { 0 } else { step + 1 });
        let key_of_wait = waiting_key(key.rid, &found.carried);
        let waiting_since = self.waits.began(&key_of_wait, state::now());

        // Judged from storage even while the node is stopped, so a pushed or refused merge
        // reads as such. Only the fetch and the write need the node, and they ask it.
        let Some(outcome) = self.attempt(&key, &found, config, waiting_since, is_due) else {
            // A due merge that no longer evaluates, or whose repo is no longer seeded, is
            // dropped, because a retry left in the past would fire on every turn of the loop
            if is_due {
                self.tracked.remove(&key);
                self.waits.end(&key_of_wait);
            }
            return;
        };
        // The try may have taken long, as a fetch does on a laptop that slept, and the day starts
        // only when its outcome is known
        let now = state::now();
        keep_waiting(&mut self.waits, &key_of_wait, now, &outcome);
        let due = outcome
            .needs_second_node
            .then(|| self.waits.began(&key_of_wait, now).saturating_add(DAY));
        self.record(key, found.carried, outcome, step, due);
    }

    /// Keeps `outcome` as the merge's state and logs it when its message changed.
    fn record(
        &mut self,
        key: Key,
        carried: Carried,
        outcome: Outcome,
        step: usize,
        due: Option<u64>,
    ) {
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
        let problems = self.problems.clone();
        add_problems(&mut self.problems, rid, &outcome);
        let problems_changed = self.problems != problems;
        self.tracked.insert(
            key,
            Tracked {
                carried,
                state: outcome.state,
                message: outcome.message,
                said: outcome.said,
                retry,
                due,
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
        &mut self,
        key: &Key,
        found: &Found,
        config: &Config,
        waiting_since: u64,
        is_due: bool,
    ) -> Option<Outcome> {
        let rid = key.rid;
        let carried = &found.carried;
        let who = who(carried, config);
        let local = judge_local(
            &self.profile,
            self.unit,
            rid,
            found,
            context(rid, config, found, &self.waits, &self.known_authors),
            waiting_since,
            &who,
        );
        let (scope, name) = match local {
            Local::Drop => return None,
            Local::Settled(outcome) => return Some(outcome),
            Local::NeedsSecondNode { name, outcome } => {
                let outcome = self.or_other_wait(rid, carried, &name, config, outcome);
                return (is_due || outcome.needs_second_node).then_some(outcome);
            }
            Local::Open { scope, name, .. } => (scope, name),
        };
        if let Some(wait) = rule::judge_before_fetch(scope) {
            if !is_due {
                return None;
            }
            let about = WaitAbout::of_merge(carried, waiting_since);
            return Some(Outcome::wait(
                format!("{name}: {}", wait_message(&name, wait, rid, &about)),
                wait_said(&name, wait, rid, &about),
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
        let (fetch, fetch_error) =
            match node::fetch(&mut node, &self.profile, rid, &mut self.refusals) {
                // A report may sit only at a preferred seed, so the push waits for each
                Ok(Fetched::Missed { seeds }) => {
                    (Fetch::NoNode, Some(preferred_unread(self.unit, &seeds)))
                }
                Ok(Fetched::Reached) => (Fetch::Reached(Vec::new()), None),
                Ok(Fetched::Unpublished { dropped }) => {
                    (Fetch::NoNode, Some(no_seed_has(&dropped)))
                }
                Ok(Fetched::NoNode { last_error, .. }) => (
                    Fetch::NoNode,
                    Some(last_error.unwrap_or_else(|| "no connected node seeds it".to_owned())),
                ),
                Err(err) => return Some(Outcome::error(Some(&name), &err, Retry::Backoff)),
            };
        // The fetch may have brought a newer revision, so the rule runs on a fresh read
        let context = context(rid, config, found, &self.waits, &self.known_authors);
        let (facts, about) = match read_facts(&self.profile, rid, carried, context) {
            Ok(Some(read)) => read,
            Ok(None) => return None,
            Err(err) => return Some(Outcome::error(Some(&name), &err, Retry::Backoff)),
        };
        let name = self::name(&about, self.unit, rid, &who);
        let wait_about = WaitAbout::of(&facts, &about, waiting_since);
        let verdict = verdict(&self.profile, rid, |objects| {
            rule::judge_carried(scope, fetch, facts, objects)
        });
        let outcome = match verdict {
            Ok(Verdict::Push) => self.push(rid, found, &name, waiting_since),
            Ok(Verdict::Wait(wait)) => wait_outcome(
                wait,
                &name,
                rid,
                &wait_about,
                about.canonical_error.as_deref(),
                fetch_error,
            ),
            Ok(verdict) => Outcome::settled(&verdict, &name, rid, found, &wait_about),
            Err(err) => Outcome::error(Some(&name), &err, Retry::Backoff),
        };
        Some(self.or_other_wait(rid, carried, &name, config, outcome))
    }

    /// `outcome`, or what else keeps the merge waiting while its wait for a second node has
    /// yet to begin, so its day never runs out behind a wait that was there first. A day that
    /// runs goes on when one of these comes up, and stays what the status shows, as the push
    /// asks for all of them again.
    fn or_other_wait(
        &self,
        rid: RepoId,
        carried: &Carried,
        name: &Name,
        config: &Config,
        outcome: Outcome,
    ) -> Outcome {
        if !outcome.needs_second_node || self.waits.has_begun(&waiting_key(rid, carried)) {
            return outcome;
        }
        wait_on_this_computer(&self.profile, &self.sweep, rid, carried, name, config)
            .unwrap_or(outcome)
    }

    fn push(&mut self, rid: RepoId, found: &Found, name: &Name, waiting_since: u64) -> Outcome {
        let carried = &found.carried;
        if let Some(wait) = key_wait(&self.profile, name) {
            return wait;
        }
        if let Some(wait) = sweep_wait(&self.sweep, name) {
            return wait;
        }
        // The node is asked again right before the write, as the fetch may have taken a while
        if node::running(&self.profile).is_none() {
            return Outcome::node_stopped(name);
        }
        // What this brings is read below, as every read for the push comes after it
        let Some(config) = self.config() else {
            let failure = Error::msg("reading your carriers", "`rad carry log` says why");
            return Outcome::error(Some(name), &failure, Retry::Backoff);
        };
        if let Err(refusal) = node::ask_seeds(&self.profile, &config, rid, &mut self.refusals) {
            if refusal.is_wait {
                return Outcome::unasked(name, &refusal);
            }
            return Outcome {
                message: format!("{name}: {refusal}"),
                ..Outcome::error(Some(name), &refusal, Retry::Backoff)
            };
        }
        // The scope too, as `rad seed --scope followed` may have run during the fetch
        if let Some(wait) = scope_wait(&self.profile, rid, name) {
            return wait;
        }
        if let Some(wait) = unchosen_wait(&self.profile, rid, carried, name, &config) {
            return wait;
        }
        // Standing is read again under the lock `rm`, `report` and `add` take, so a stop typed
        // at any time before this point applies to this push
        let dir = self.dir.clone();
        let took = config::lock(&self.dir, || {
            state::log(
                &dir,
                Level::Info,
                "Waiting for another rad carry command to finish before pushing",
            );
        });
        let mut lock = match took {
            Ok(took) => took.into_lock(),
            Err(err) => {
                let failure = Error::msg("taking the lock", err.to_string());
                return Outcome::error(Some(name), &failure, Retry::Backoff);
            }
        };
        // Asked again, as the node may have stopped while this waited on the lock
        if node::running(&self.profile).is_none() {
            return Outcome::node_stopped(name);
        }
        let mut config = match config::load(&self.dir) {
            Ok(config) => config,
            Err(err) => {
                let failure = Error::msg("reading your carriers", err.to_string());
                return Outcome::error(Some(name), &failure, Retry::Backoff);
            }
        };
        // `add` may have added the first carrier since the sweep, which then reads every repo
        // again before this pushes
        self.sweep_again_for(&config);
        if let Some(wait) = sweep_wait(&self.sweep, name) {
            return wait;
        }
        // `add` may have set this Merge aside since it was found, as it lifted the pause that
        // made it wait, and the standing read here would let it through
        if config.refused.contains(&carried.key(rid)) {
            return Outcome::set_aside(name, &WaitAbout::of_merge(carried, waiting_since));
        }
        // Every report storage has now is applied before the rule runs, so one that
        // reached the node while rad carry missed its event still stops this push
        if let Err(failure) = self.apply_stored_reports(&mut config) {
            return Outcome::error(Some(name), &failure, Retry::Backoff);
        }
        let context = context(rid, &config, found, &self.waits, &self.known_authors);
        let (facts, about) = match read_facts(&self.profile, rid, carried, context) {
            Ok(Some(read)) => read,
            Ok(None) => {
                let failure =
                    Error::msg("judging the merge again", "the patch no longer evaluates");
                return Outcome::error(Some(name), &failure, Retry::Backoff);
            }
            Err(err) => return Outcome::error(Some(name), &err, Retry::Backoff),
        };
        let wait_about = WaitAbout::of(&facts, &about, waiting_since);
        match verdict(&self.profile, rid, |objects| rule::judge(&facts, objects)) {
            Ok(Verdict::Push) => {}
            Ok(Verdict::Wait(wait)) => {
                return wait_outcome(
                    wait,
                    name,
                    rid,
                    &wait_about,
                    about.canonical_error.as_deref(),
                    None,
                );
            }
            Ok(verdict) => return Outcome::settled(&verdict, name, rid, found, &wait_about),
            Err(err) => return Outcome::error(Some(name), &err, Retry::Backoff),
        }
        // Read again under the lock, with standing as it is now, as a report typed while the
        // first read ran must apply to this push
        if let Some(wait) = unchosen_wait(&self.profile, rid, carried, name, &config) {
            return wait;
        }
        // The rule made this author's code wait and then let it through, so it waited its day
        // or a second node merged it, and the author's next merges need not
        let cleared = facts
            .revisions
            .iter()
            .find(|revision| facts.is_author_new && revision.id == facts.merge.revision)
            .map(|revision| carried::author_key(rid, &facts.user, &revision.author));
        // Logged before the push, so a stop part way through still leaves a record of it
        let pushing = pushing_message(name);
        lock.note(&pushing);
        state::log(&self.dir, Level::Info, &pushing);
        let before = own_head(&self.profile, rid).ok().flatten();
        let pushed = push::push(
            &self.profile,
            &self.dir,
            rid,
            carried,
            &config,
            &self.refusals,
        );
        self.note_written(rid, before);
        let outcome = match pushed {
            Ok(pushed) => {
                let outcome = match pushed.after {
                    Ok(after) => {
                        let outcome = after_push(after, name);
                        if outcome.state == State::Pushed {
                            self.known_authors.extend(cleared);
                        }
                        outcome
                    }
                    Err(err) => Outcome::error(Some(name), &err, Retry::Backoff),
                };
                with_published(outcome, pushed.published, name)
            }
            Err(err) if err.is_wait => Outcome::unasked(name, &err),
            Err(err) => Outcome::error(Some(name), &err, Retry::Backoff),
        };
        // A command that waited on the lock says how the push it waited for ended
        lock.note(&outcome.message);
        outcome
    }

    /// Who is not known to have rad carry's last work in `rid`, as `status` names them.
    fn takers(&self, rid: RepoId) -> &'static str {
        let config = config::load(&self.dir).unwrap_or_default();
        node::takers(&self.profile, &config, [rid])
    }

    fn is_home_replaced(&self) -> bool {
        has_other_key(&self.profile.keystore, self.profile.id())
    }

    /// An error that stops the run where the home now has a different key.
    fn check_home(&self) -> Result<(), Error> {
        if self.is_home_replaced() {
            return Err(self.stopped(OTHER_HOME));
        }
        Ok(())
    }

    /// Stops the run. `main` prints the error, so only the log file is left.
    fn stopped(&self, why: &str) -> Error {
        state::record(&self.dir, Level::Error, &format!("Stopped: {why}"));
        Error::msg("reading your Radicle profile again", why)
    }

    fn write_status(&self) {
        let merges = self
            .tracked
            .iter()
            .filter(|(_, tracked)| tracked.state != State::Done)
            .map(|(key, tracked)| MergeStatus {
                rid: key.rid.to_string(),
                patch: key.patch.to_string(),
                carrier: tracked
                    .carried
                    .node()
                    .map(|nid| nid.to_string())
                    .unwrap_or_default(),
                entry: Some(tracked.carried.entry.to_string()),
                state: tracked.state.name().to_owned(),
                message: tracked.message.clone(),
                next_try: tracked.retry.map(|(_, due)| {
                    state::now() + due.saturating_duration_since(Instant::now()).as_secs()
                }),
                last_error: tracked.last_error.clone(),
                said: tracked.said.clone(),
            })
            .collect();
        write_status_of(
            &self.profile.keystore,
            self.profile.id(),
            &self.dir,
            &state::Status {
                updated: state::now(),
                is_node_running: self.is_node_running,
                problems: self
                    .problems
                    .iter()
                    .cloned()
                    .chain(self.copy_kept_out.iter().flat_map(|(rid, kept_out)| {
                        kept_out.iter().map(|kept| Problem {
                            rid: rid.to_string(),
                            message: state::KEPT_OUT_CHANGE.to_owned(),
                            said: state::Said {
                                subject: Some(kept.subject.clone()),
                                detail: Some(kept.why.clone()),
                                is_user_needed: true,
                                ..state::Said::default()
                            },
                        })
                    }))
                    .chain(self.copy_failed.iter().map(|(rid, why)| Problem {
                        rid: rid.to_string(),
                        message: state::COPY_FAILED.to_owned(),
                        said: state::Said {
                            detail: Some(why.clone()),
                            ..state::Said::default()
                        },
                    }))
                    .chain(self.copy_waits.iter().map(|(rid, why)| Problem {
                        rid: rid.to_string(),
                        message: state::COPY_WAITS.to_owned(),
                        said: state::Said {
                            detail: Some(why.clone()),
                            ..state::Said::default()
                        },
                    }))
                    .chain(self.untaken.keys().map(|rid| Problem {
                        rid: rid.to_string(),
                        message: state::UNTAKEN.to_owned(),
                        said: state::Said {
                            detail: Some(view::untaken_detail(
                                self.takers(*rid),
                                &self.profile.id().to_string(),
                            )),
                            ..state::Said::default()
                        },
                    }))
                    .collect(),
                merges,
                waits: self.waits.clone(),
                known_authors: self.known_authors.clone(),
                sweep: self.sweep.clone(),
                alarms: self.alarms.clone(),
                notices: self.notices.clone(),
                stalled: self.stalled.clone(),
            },
        );
    }
}

/// The head of your signed refs in `rid`, `None` where you have none.
fn own_head(profile: &Profile, rid: RepoId) -> Result<Option<Oid>, Error> {
    let repo = profile
        .storage
        .repository(rid)
        .context("opening the repo")?;
    let name = format!("refs/namespaces/{}/refs/rad/sigrefs", profile.id());
    match repo.backend.refname_to_id(&name) {
        Ok(head) => Ok(Some(head.into())),
        Err(err) if err.code() == radicle::git::raw::ErrorCode::NotFound => Ok(None),
        Err(err) => Err(err).context("reading your signed refs"),
    }
}

/// The log line of a report written in `rid`, which counts as published once a seed has it.
fn report_line(profile: &Profile, config: &Config, rid: RepoId, nid: &NodeId) -> String {
    match node::is_report_taken(profile, config, rid, nid) {
        Ok(true) => format!("Published the report of node {nid} in {rid}"),
        Ok(false) | Err(_) => format!(
            "Wrote the report of node {nid} in {rid} here, and {} is known to have it yet. `rad carry status` will say so until one does",
            node::takers(profile, config, [rid])
        ),
    }
}

/// The log line of a copy that was written.
fn copied_line(copy: &copy::Copy, rid: RepoId, config: &Config) -> String {
    let nodes: Vec<String> = copy
        .nodes
        .iter()
        .map(|nid| node_who(nid, config).log)
        .collect();
    format!(
        "Copied what {} signed on {} \"{}\" in {rid} into your namespace",
        nodes.join(" and "),
        copy.kind.noun(),
        state::printable(&copy.title),
    )
}

/// How one queued act went.
enum Ran {
    /// It ran, or can never run, and leaves the queue with this line.
    Done(Level, String),
    /// It waits for a seed to answer and stays queued, with the line that says so.
    Waits(String),
    /// It failed and stays queued.
    Failed(String),
}

/// The problem `outcome` in `rid` leaves in the status, if any. What a push published is named
/// by a fixed message, so a clean push can tell it from a push that went wrong.
fn problems_of(rid: String, outcome: &Outcome) -> Vec<Problem> {
    let problem = |message: &str, said: &Said| Problem {
        rid: rid.clone(),
        message: message.to_owned(),
        said: said.clone(),
    };
    match &outcome.mark {
        Mark::Published { alarm, push } => {
            let mut problems = vec![problem(state::PUBLISHED, alarm)];
            if let PushWas::WentWrong(went_wrong) = push {
                let (message, said) = &**went_wrong;
                problems.push(problem(message, said));
            }
            problems
        }
        Mark::Problem => vec![problem(&outcome.message, &outcome.said)],
        Mark::None | Mark::Clean => Vec::new(),
    }
}

/// The short id of the patch `unchosen` is on.
fn short_patch(unchosen: &copy::Unchosen) -> String {
    unchosen.patch.to_string()[..7].to_owned()
}

/// Each patch after the first and what it has, for the log line, which names every one so
/// the user can find them all. The status row names the first and a count.
fn other_patches(rest: &[copy::Unchosen]) -> String {
    rest.iter()
        .map(|unchosen| format!(". On patch {}, {}", short_patch(unchosen), unchosen.what))
        .collect()
}

/// `problems` after `outcome` in `rid`: a clean push drops the repo's problems but what a push
/// published, and the problems `outcome` leaves are added once.
fn add_problems(problems: &mut Vec<Problem>, rid: String, outcome: &Outcome) {
    if matches!(
        outcome.mark,
        Mark::Clean
            | Mark::Published {
                push: PushWas::Clean,
                ..
            }
    ) {
        after_clean_push(problems, &rid);
    }
    for problem in problems_of(rid, outcome) {
        if !problems.contains(&problem) {
            problems.push(problem);
        }
    }
}

/// What a clean push in `rid` leaves of `problems`: every other repo's problems, and what a
/// push published, which a later merge in the same pass would otherwise erase unseen.
fn after_clean_push(problems: &mut Vec<Problem>, rid: &str) {
    problems.retain(|problem| problem.rid != rid || problem.message == state::PUBLISHED);
}

/// What `push::push` did, as the merge's outcome.
/// `outcome`, raised to a problem when the push also published as yours a change no live node
/// of yours chose, or when that cannot be told. Nothing takes such a change back, so the
/// problem only tells the user, in the log and as a `✗` in the status until the user clears
/// it with `rad carry status --clear`.
fn with_published(
    outcome: Outcome,
    published: Result<Vec<copy::Unchosen>, Error>,
    name: &Name,
) -> Outcome {
    let mut rest = String::new();
    let detail = match published {
        Ok(published) => {
            let Some(first) = published.first() else {
                return outcome;
            };
            rest = other_patches(&published[1..]);
            let more = match published.len() {
                1 => String::new(),
                2 => ", and more on 1 other patch".to_owned(),
                count => format!(", and more on {} other patches", count - 1),
            };
            let patch = short_patch(first);
            match first.publishes {
                copy::Publishes::Yours => format!(
                    "The push also published as yours, on patch {patch}, {}{more}. It cannot be taken back. See {}",
                    first.what,
                    copy::HOW
                ),
                copy::Publishes::Unknown => format!(
                    "On patch {patch}, rad carry finds {}, so it can't tell what the push published as yours{more}. See {}",
                    first.what,
                    copy::HOW
                ),
            }
        }
        Err(err) => format!("rad carry can't tell what else the push published as yours ({err})"),
    };
    let message = format!("{}. {detail}{rest}", outcome.message);
    // The merge's row keeps what the push itself said, a problem it ran into included
    let alarm = said(
        name,
        &detail,
        Some(&view::carry_command(name.unit, state::CLEAR_ARGS)),
    );
    let push = match outcome.mark {
        Mark::Clean => PushWas::Clean,
        Mark::Problem => PushWas::WentWrong(Box::new((outcome.message, outcome.said.clone()))),
        Mark::None => PushWas::Neither,
        Mark::Published { push, .. } => push,
    };
    Outcome {
        level: Level::Error,
        message,
        mark: Mark::Published { alarm, push },
        ..outcome
    }
}

fn after_push(pushed: AfterPush, name: &Name) -> Outcome {
    let branch = &name.branch;
    match pushed {
        AfterPush::Pushed => Outcome::pushed(name),
        AfterPush::PushedWithoutMerge => Outcome {
            state: State::Pushed,
            level: Level::Error,
            message: format!(
                "{name}: the {branch} branch advanced to the revision's head but no Merge signed with your Radicle CLI's private key was written"
            ),
            said: said(
                name,
                &format!(
                    "The {branch} branch advanced to the revision's head, but no Merge signed with your Radicle CLI's private key was written"
                ),
                None,
            ),
            error: None,
            retry: Retry::No,
            mark: Mark::Problem,
            needs_second_node: false,
        },
        AfterPush::NotAdvanced { push_error } => Outcome {
            state: State::Waiting,
            level: Level::Error,
            message: format!("{name}: the push did not advance the {branch} branch"),
            said: said(
                name,
                &format!("The push did not advance the {branch} branch"),
                None,
            ),
            error: push_error,
            retry: Retry::Backoff,
            mark: Mark::None,
            needs_second_node: false,
        },
        AfterPush::Restored { push_error } => Outcome {
            state: State::Waiting,
            level: Level::Error,
            message: format!(
                "{name}: the {branch} branch advanced unsigned, so it was put back to its signed value"
            ),
            said: said(
                name,
                &format!(
                    "The {branch} branch advanced without a signature, so it was put back to its signed value"
                ),
                None,
            ),
            error: push_error,
            retry: Retry::Backoff,
            mark: Mark::None,
            needs_second_node: false,
        },
        AfterPush::LeftUnsigned { reason } => Outcome {
            state: State::Waiting,
            level: Level::Error,
            message: format!("{name}: the {branch} branch moved unsigned and {reason}, left as is"),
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
            needs_second_node: false,
        },
        AfterPush::MovedElsewhere { to } => Outcome {
            state: State::Waiting,
            level: Level::Error,
            message: format!(
                "{name}: the push moved the {branch} branch to {to}, not to the merge's commit"
            ),
            said: said(
                name,
                &format!("The push moved the {branch} branch to {to}, not to the merge's commit"),
                None,
            ),
            error: None,
            retry: Retry::No,
            mark: Mark::Problem,
            needs_second_node: false,
        },
    }
}

/// The key a merge is tracked by.
fn key(rid: RepoId, carried: &Carried) -> Key {
    Key {
        rid,
        patch: carried.patch,
        intent: carried.intent(),
    }
}

/// The status file's key for when a merge began to wait for a second node.
fn waiting_key(rid: RepoId, carried: &Carried) -> String {
    carried.key(rid)
}

/// Whether a merge rule 7 keeps waiting until `due` is judged again: its day is over, or the
/// clock was set back and its day starts now.
fn is_wake_due(due: u64, now: u64) -> bool {
    due <= now || due > now.saturating_add(DAY)
}

/// Rule 7's day starts once the status shows the merge waiting for a second node. A refusal
/// ends it, because a merge that was refused or read as merged meanwhile could otherwise be
/// pushed the moment that is over, with nobody shown that it waited.
fn keep_waiting(waits: &mut state::Waits, key: &str, now: u64, outcome: &Outcome) {
    if outcome.needs_second_node {
        waits.keep(key, now);
    } else if matches!(
        outcome.state,
        State::Refused | State::MergedElsewhere | State::UpToDate | State::Done
    ) {
        waits.end(key);
    }
}

/// What the executor knows of a merge beyond storage, from the config as it reads now.
fn context<'a>(
    rid: RepoId,
    config: &Config,
    found: &Found,
    waits: &state::Waits,
    known_authors: &'a BTreeSet<String>,
) -> carried::Context<'a> {
    // `add` may have set another node's Merge aside since it was found
    let is_set_aside = |nid: &NodeId| {
        let merge = Carried {
            stamp: Some(rule::Stamp::Node(*nid)),
            ..found.carried.clone()
        };
        config.refused.contains(&merge.key(rid))
    };
    carried::Context {
        standing: config.standings(),
        merge_nodes: found
            .merge_nodes
            .iter()
            .filter(|nid| !is_set_aside(nid))
            .copied()
            .collect(),
        is_second_node_wait_over: waits.is_over(&waiting_key(rid, &found.carried), state::now()),
        known_authors,
    }
}

/// The wait for a repo this node does not seed with scope all, `None` where it does. Under
/// scope followed it may not see the patch author's newest revision.
fn scope_wait(profile: &Profile, rid: RepoId, name: &Name) -> Option<Outcome> {
    match node::seeding(profile, &rid) {
        Ok(Seeding::Seeded(rule::Scope::All)) => None,
        Ok(Seeding::Seeded(rule::Scope::Followed)) => Some(followed_wait(rid, name)),
        Ok(Seeding::NotSeeded) => Some(Outcome::wait(
            format!("{name}: {rid} is no longer seeded"),
            said(
                name,
                "The Radicle CLI's node no longer seeds this repository",
                None,
            ),
            None,
            Retry::No,
        )),
        Err(err) => Some(Outcome::error(Some(name), &err, Retry::Backoff)),
    }
}

fn followed_wait(rid: RepoId, name: &Name) -> Outcome {
    let about = WaitAbout::default();
    Outcome::wait(
        format!(
            "{name}: {}",
            wait_message(name, Wait::ScopeFollowed, rid, &about)
        ),
        wait_said(name, Wait::ScopeFollowed, rid, &about),
        None,
        Retry::Backoff,
    )
}

/// What on this computer keeps a merge waiting whatever its code is. The key comes last, as
/// `status` asks this too, before the sweep, and its shell may lack what the service signs with.
/// A fetch, or a seed that has yet to answer, is no part of it, as it says nothing of
/// the merge and comes and goes with the network.
fn wait_on_this_computer(
    profile: &Profile,
    sweep: &Sweep,
    rid: RepoId,
    carried: &Carried,
    name: &Name,
    config: &Config,
) -> Option<Outcome> {
    scope_wait(profile, rid, name)
        .or_else(|| unchosen_wait(profile, rid, carried, name, config))
        .or_else(|| sweep_wait(sweep, name))
        .or_else(|| key_wait(profile, name))
}

/// The wait for a private key that cannot sign, `None` while it can.
fn key_wait(profile: &Profile, name: &Name) -> Option<Outcome> {
    let error = profile.signer().err()?;
    let (line, said) = match view::key_fix(name.unit, service::key_problem_from_env(profile)) {
        view::KeyFix::Command(command) => (
            format!("{name}: waiting for your Radicle CLI's private key. Run {command}."),
            said(
                name,
                "Your Radicle CLI's private key cannot sign yet",
                Some(command),
            ),
        ),
        view::KeyFix::Instruction(step) => (
            format!("{name}: waiting for your Radicle CLI's private key. {step}."),
            Said {
                is_user_needed: true,
                ..said(
                    name,
                    &format!("Your Radicle CLI's private key cannot sign yet. {step}"),
                    None,
                )
            },
        ),
    };
    Some(Outcome::wait(
        line,
        said,
        Some(error.to_string()),
        Retry::Backoff,
    ))
}

/// A wait while pushing `carried` would publish as yours a change no live node of yours
/// chose, on its patch or any other the push merges, or while that cannot be told.
fn unchosen_wait(
    profile: &Profile,
    rid: RepoId,
    carried: &Carried,
    name: &Name,
    config: &Config,
) -> Option<Outcome> {
    let found = profile
        .storage
        .repository(rid)
        .context("opening the repo")
        .and_then(|repo| copy::merge_would_publish(profile, &repo, config, carried.commit));
    let found = match found {
        Ok(found) => found,
        Err(err) => {
            let failure = Error::msg(
                "telling what the push would publish, so it waits",
                err.to_string(),
            );
            return Some(Outcome::error(Some(name), &failure, Retry::Backoff));
        }
    };
    let first = found.first()?;
    let more = match found.len() {
        1 => String::new(),
        2 => ", and more on 1 other patch".to_owned(),
        count => format!(", and more on {} other patches", count - 1),
    };
    let patch = short_patch(first);
    let mut detail = match first.publishes {
        copy::Publishes::Yours => format!(
            "Pushing it would also publish as yours, on patch {patch}, {}{more}",
            first.what
        ),
        copy::Publishes::Unknown => format!(
            "On patch {patch}, rad carry finds {}, so it can't tell what pushing this merge would publish{more}",
            first.what
        ),
    };
    if let Some(next) = &first.next {
        detail.push_str(&format!(". {next}"));
    }
    detail.push_str(match first.publishes {
        copy::Publishes::Yours => ". Any change to that patch from the Radicle CLI, or a merge from it that brings in its head, would publish it as yours too",
        copy::Publishes::Unknown => ". Any change to that patch from the Radicle CLI, or a merge from it that brings in its head, would take it into your history too",
    });
    detail.push_str(&format!(". See {}", copy::HOW));
    Some(Outcome::wait(
        format!("{name}: waits. {detail}{}", other_patches(&found[1..])),
        Said {
            is_user_needed: true,
            ..said(name, &detail, None)
        },
        None,
        Retry::Backoff,
    ))
}

/// The wait for the start sweep, `None` once it read every repo. Nothing is pushed before
/// every report was read, since one could name this merge's node.
fn sweep_wait(sweep: &Sweep, name: &Name) -> Option<Outcome> {
    (*sweep != Sweep::Done).then(|| {
        Outcome::wait(
            format!("{name}: waiting until the reports in every repository are read"),
            said(
                name,
                "Not pushed until rad carry has read the reports in every repository",
                None,
            ),
            None,
            Retry::Backoff,
        )
    })
}

/// Reads `rid`'s reports, an error naming the way out, since a fetch cannot mend a repo
/// storage cannot read and rad has no command that removes one.
pub fn read_repo_reports(profile: &Profile, rid: RepoId) -> Result<report::Read, String> {
    let user = *profile.id();
    profile
        .storage
        .repository(rid)
        .map_err(|err| err.to_string())
        .and_then(|repo| report::read(&repo.backend, &user).map_err(|err| err.to_string()))
        .map_err(|err| unreadable(profile, rid, &err))
}

/// Why `rid` cannot be read, with the way out.
pub fn unreadable(profile: &Profile, rid: RepoId, err: &str) -> String {
    let path = profile.storage.path().join(rid.canonical());
    format!(
        "{err}. If the repository is broken in storage, stop the Radicle CLI's node, move {} out of storage and start the node again",
        path.display()
    )
}

/// One repo's reports.
type RepoReports = (RepoId, Vec<report::Report>);

/// The reports of every repo in `rids` by repo, or the first repo `read` fails on.
fn stored_reports(
    rids: &[RepoId],
    mut read: impl FnMut(RepoId) -> Result<report::Read, String>,
) -> Result<Vec<RepoReports>, (RepoId, String)> {
    rids.iter()
        .map(|rid| {
            read(*rid)
                .map(|read| (*rid, read.reports))
                .map_err(|reason| (*rid, reason))
        })
        .collect()
}

/// Why a fetch of a repo no seed keeps reached nothing, naming `dropped`, the seeds that
/// refused it.
pub fn no_seed_has(dropped: &[NodeId]) -> String {
    if dropped.is_empty() {
        return "no other node is known to seed it".to_owned();
    }
    format!(
        "no other node is known to seed it now, as {} turned the fetch away, which a node does for a repository it no longer seeds",
        names(dropped)
    )
}

/// Why a repo that other nodes wrote to and no seed keeps cannot be fetched, with both ways
/// out, because a plain `rad sync --fetch` asks no seed. `dropped` names the seeds that
/// refused it.
pub fn no_seed_known(unit: Unit, rid: RepoId, dropped: &[NodeId]) -> String {
    let none = if dropped.is_empty() {
        "no other node is known to seed it".to_owned()
    } else {
        no_seed_has(dropped)
    };
    format!(
        "{none}, so `rad carry` can't tell whether another node has a report there. If another node seeds this repository, fetch it with `{}`. If this repository is only on this computer, stop seeding it with `{}`, which keeps it on disk but hides it from `rad ls`, and seed it again with `{}` before you publish it",
        view::rad_command(unit, &format!("sync --fetch --seed <NID> {rid}")),
        view::rad_command(unit, &format!("unseed {rid}")),
        view::rad_command(unit, &format!("seed {rid}")),
    )
}

/// Why a repo counts as unread while preferred seeds that seed it did not answer, with the
/// way out. The node keeps reconnecting to preferred seeds, and one that keeps turning the
/// fetch away stops counting, but one that is gone stays listed for good, so only the user can
/// end that wait. `missed` is not empty.
pub fn preferred_unread(unit: Unit, missed: &[(NodeId, String)]) -> String {
    let restart = match unit {
        Unit::Missing | Unit::Manual => "restart rad carry".to_owned(),
        _ => format!(
            "restart rad carry with `{}`",
            view::service_fix(unit, false).command
        ),
    };
    let way_out = format!(
        "The Radicle CLI's node will connect to its preferred seeds again by itself, and this will clear once each answers. A preferred seed that turns every fetch away, as one that no longer seeds this repository does, will stop counting at the first try after it has done so for 10 minutes. If one stays unreachable, take it out of preferredSeeds in {} and {restart}",
        preferred_config(unit)
    );
    format!(
        "your preferred {} not read ({}), and a report may sit only there, so nothing is pushed until each answers. {way_out}",
        if missed.len() == 1 {
            "seed was"
        } else {
            "seeds were"
        },
        seed_whys(missed),
    )
}

/// Seeds by Node ID, as one clause.
fn names(seeds: &[NodeId]) -> String {
    seeds
        .iter()
        .map(NodeId::to_string)
        .collect::<Vec<_>>()
        .join(", ")
}

/// Each seed with why it did not answer, as one clause.
pub fn seed_whys(missed: &[(NodeId, String)]) -> String {
    missed
        .iter()
        .map(|(nid, why)| format!("{nid}: {why}"))
        .collect::<Vec<_>>()
        .join("; ")
}

/// Where the user sets preferred seeds. Under the NixOS module the node's config is generated
/// from the module's settings.
pub fn preferred_config(unit: Unit) -> &'static str {
    match unit {
        Unit::System => "the services.radicle settings of your NixOS configuration",
        Unit::Missing | Unit::TiedToNode | Unit::AtLogin | Unit::Manual => "your Radicle config",
    }
}

/// Whether storage has no namespace of `rid` but the user's own, or cannot tell, which
/// reads as `false` so the sweep fails closed.
pub fn is_only_users(profile: &Profile, rid: RepoId, user: &NodeId) -> bool {
    let Ok(repo) = profile.storage.repository(rid) else {
        return false;
    };
    let Ok(references) = repo.backend.references_glob("refs/namespaces/*") else {
        return false;
    };
    references.into_iter().all(|reference| {
        reference
            .ok()
            .and_then(|reference| reference.name().ok().map(str::to_owned))
            .and_then(|name| {
                let rest = name.strip_prefix("refs/namespaces/")?.to_owned();
                let namespace = rest.split('/').next()?.parse::<NodeId>().ok()?;
                Some(namespace == *user)
            })
            .unwrap_or(false)
    })
}

/// How the start sweep's fetch of one repo went, when it counts as read.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Swept {
    Fetched,
    /// No seed keeps it and no other node wrote to the copy here, with no carrier added.
    /// `dropped` names the seeds that turned it away, empty when none is known.
    Unpublished {
        dropped: Vec<NodeId>,
    },
}

/// Whether the start sweep counts `rid` as fetched, from what its fetch reached, else why not and
/// which of your preferred seeds were not read. `is_only_users` says whether storage has no
/// namespace but yours, asked only for a repo no seed of which is known.
fn swept(
    fetched: Result<Fetched, String>,
    is_only_users: impl FnOnce() -> bool,
    carriers: Carriers,
    unit: Unit,
    rid: RepoId,
) -> Result<Swept, (String, Vec<NodeId>)> {
    match fetched {
        Ok(Fetched::Missed { seeds }) => Err((
            preferred_unread(unit, &seeds),
            seeds.iter().map(|(nid, _)| *nid).collect(),
        )),
        Ok(Fetched::Reached) => Ok(Swept::Fetched),
        // No seed keeps it and no other node ever wrote here, as for a repo `rad init` made
        // and never published, so no report can have reached it unless a carrier could have
        // written there through a seed this node never heard of, or whose routing entry it
        // dropped past `routing_max_size`. One seeds dropped may have had a report, but with
        // no carrier added none can pause a node, and the first carrier added sweeps again
        Ok(Fetched::Unpublished { dropped }) if carriers == Carriers::None && is_only_users() => {
            Ok(Swept::Unpublished { dropped })
        }
        Ok(Fetched::Unpublished { dropped }) => {
            Err((no_seed_known(unit, rid, &dropped), Vec::new()))
        }
        Ok(Fetched::NoNode { asked: 0, .. }) => {
            Err(("no connected node seeds it".to_owned(), Vec::new()))
        }
        Ok(Fetched::NoNode {
            asked, last_error, ..
        }) => Err((
            last_error
                .unwrap_or_else(|| format!("{asked} connected nodes that seed it did not answer")),
            Vec::new(),
        )),
        Err(err) => Err((err, Vec::new())),
    }
}

/// Whether any node is added, as a config that cannot be read counts as some.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Carriers {
    None,
    Some,
}

impl Carriers {
    fn of(config: &Config) -> Self {
        if config.carriers.is_empty() {
            Carriers::None
        } else {
            Carriers::Some
        }
    }
}

/// Whether a sweep that is done must run again, as it ran `swept_with` no carrier added and
/// `now` one is. Such a sweep counts a repo no seed keeps as read without a fetch, which is
/// right only while no carrier is added.
fn must_sweep_again(sweep: &Sweep, swept_with: Carriers, now: Carriers) -> bool {
    *sweep == Sweep::Done && swept_with == Carriers::None && now == Carriers::Some
}

/// Fetches each watched repo with `fetch` and reads its reports with `read`, returning
/// the repos it could not read with why. Pushes wait until this comes back empty, so one
/// unread repo stops every push in every repo, as a report in it could name any node.
fn sweep(
    watched: &[RepoId],
    mut fetch: impl FnMut(RepoId) -> Result<(), String>,
    mut read: impl FnMut(RepoId) -> Result<(), String>,
) -> Vec<(RepoId, String)> {
    let mut unread = Vec::new();
    for rid in watched {
        if let Err(reason) = fetch(*rid).and_then(|()| read(*rid)) {
            unread.push((*rid, reason));
        }
    }
    unread
}

/// What `apply_reports` did, for the log.
#[derive(Debug, Default)]
struct Applied {
    /// Each node paused, the node that asked, and its `add` name.
    paused: Vec<(NodeId, NodeId, Option<String>)>,
    /// Each node newly taken as reported, from a final report of the user's, and its name.
    reported: Vec<(NodeId, String)>,
    /// The writers of reports ignored, as they were reported stolen.
    from_reported: Vec<NodeId>,
    /// Whether the config changed, so it is saved.
    has_changed: bool,
}

/// Applies `reports`, read in `rid`, to `config` as last read, and saves what they change
/// under the lock. That a report is in one more repo is left for a later read while another
/// command holds the lock, as `rad carry report` holds it for as long as it publishes, and
/// notes that itself. A pause or a report the config lacks waits for the lock. `None`, with
/// nothing saved, where the home `is_replaced` by the time the lock is taken.
fn record_reports(
    dir: &Path,
    mut config: Config,
    rid: RepoId,
    reports: Vec<report::Report>,
    is_replaced: impl Fn() -> bool,
) -> Result<Option<Applied>, config::Error> {
    let applied = apply_reports(&mut config, rid, reports.clone(), state::now());
    if !applied.has_changed {
        return Ok(Some(applied));
    }
    let _lock = if applied.paused.is_empty() && applied.reported.is_empty() {
        match config::try_lock(dir)? {
            Some(lock) => lock,
            None => return Ok(Some(applied)),
        }
    } else {
        config::lock(dir, || {
            state::log(
                dir,
                Level::Info,
                "Waiting for another rad carry command to finish, to record a pause or a report",
            );
        })?
        .into_lock()
    };
    if is_replaced() {
        return Ok(None);
    }
    let mut config = config::load(dir)?;
    let applied = apply_reports(&mut config, rid, reports, state::now());
    if applied.has_changed {
        config::save(dir, &config)?;
    }
    Ok(Some(applied))
}

/// Pauses the node each of `reports`, read in `rid`, names, unless its writer or that node was
/// reported, the node is paused already, or `add` answered the report. Nothing here lifts a
/// pause, so a report that is dropped or rewound leaves its node paused until `add` or
/// `report`. The user's own final report reports its node again where the config lost it, as
/// after a restored backup. It is not queued for the repos that lack it, because a restored copy
/// can be behind and nobody asked for a signature there. `status` counts them for the user.
fn apply_reports(
    config: &mut Config,
    rid: RepoId,
    reports: Vec<report::Report>,
    now: u64,
) -> Applied {
    let mut applied = Applied::default();
    let here = rid.to_string();
    for report in reports {
        if config.reported(&report.by).is_some() {
            applied.from_reported.push(report.by);
            continue;
        }
        let id = report.answer_id();
        if report.is_final {
            let nid = report.node;
            if let Some(reported) = config
                .reported
                .iter_mut()
                .find(|reported| reported.nid == nid)
            {
                if reported.id == id && !reported.published.contains(&here) {
                    reported.published.push(here.clone());
                    applied.has_changed = true;
                }
                continue;
            }
            let name = config
                .name_of(&nid)
                .map_or_else(|| nid.to_string(), str::to_owned);
            config.carriers.retain(|carrier| carrier.nid != nid);
            // Its own reports are void, as when `report` ran
            config
                .paused
                .retain(|paused| paused.nid != nid && paused.by != nid);
            config.pending.retain(|pending| pending.nid != nid);
            config.pending.push(config::Pending {
                act: Act::Block,
                nid,
                rid: None,
            });
            config.reported.push(config::Reported {
                nid,
                name: name.clone(),
                // The report's own time, so writing it again gives the commit already published
                at: report.time.unwrap_or(now),
                id,
                published: vec![here.clone()],
            });
            applied.has_changed = true;
            applied.reported.push((nid, name));
            continue;
        }
        let answered = Answered {
            nid: report.node,
            id: id.clone(),
        };
        if config.answered.contains(&answered)
            || config.standing(&report.node) == Standing::Reported
            || config.paused(&report.node).is_some()
        {
            continue;
        }
        let name = config.name_of(&report.node).map(str::to_owned);
        applied.paused.push((report.node, report.by, name.clone()));
        config.paused.push(Paused {
            nid: report.node,
            name,
            by: report.by,
            id,
            seen: now,
            is_unread: report.is_unread,
        });
        applied.has_changed = true;
    }
    applied
}

/// Lifts the pause on `nid` and answers the report that paused it and every one of `reports`,
/// so none of them pauses it again. Nothing when `nid` is not paused.
pub fn answer(config: &mut Config, nid: &NodeId, reports: &[report::Report]) {
    let Some(paused) = config.paused(nid).cloned() else {
        return;
    };
    config.paused.retain(|other| other.nid != *nid);
    let ids = reports.iter().map(report::Report::answer_id);
    for id in ids.chain([paused.id]) {
        let answered = Answered { nid: *nid, id };
        if !config.answered.contains(&answered) {
            config.answered.push(answered);
        }
    }
}

/// Unfollows `nid` unless the user blocked it, since an unfollow deletes the row whatever it
/// says, a block too.
fn unfollow_unless_blocked(
    profile: &Profile,
    node: &mut Node,
    nid: NodeId,
) -> Result<String, String> {
    let policy = profile
        .policies()
        .and_then(|policies| policies.follow_policy(&nid))
        .map_err(|err| format!("cannot read the follow policy: {err}"))?
        .map(|found| found.policy);
    match policy {
        Some(radicle::node::policy::Policy::Block) => Ok(format!(
            "Left node {nid} blocked, as you set, in place of unfollowing it"
        )),
        None => Ok(format!("Node {nid} was no longer followed")),
        Some(radicle::node::policy::Policy::Allow) => node
            .unfollow(nid)
            .map(|_| format!("Unfollowed node {nid}"))
            .map_err(|err| err.to_string()),
    }
}

/// Whether the start sweep must fetch `rid` before anything is pushed: a repo this node seeds
/// where the user is a delegate, as rad carry pushes only there and a node of the user's
/// publishes its reports there. An error when that cannot be read, which the caller
/// takes as unread, since the fetch it would skip could bring a report.
pub fn is_watched(profile: &Profile, rid: RepoId, user: &NodeId) -> Result<bool, String> {
    match node::seeding(profile, &rid).map_err(|err| err.to_string())? {
        Seeding::Seeded(_) => {}
        Seeding::NotSeeded => return Ok(false),
    }
    let repo = profile
        .storage
        .repository(rid)
        .map_err(|err| format!("cannot open it: {err}"))?;
    let doc = carried::identity_doc(&repo).map_err(|err| err.to_string())?;
    Ok(doc.doc.is_delegate(&(*user).into()))
}

/// What storage has for one repo's user Merges.
struct Discovered {
    merges: Vec<Found>,
    default_branch: Option<String>,
}

/// Reads `rid`'s user Merges from storage, the one reading the service's pass and `rad carry
/// status` share. A read that fails is pushed to `errors` and the rest goes on. `None` when the
/// repo cannot be opened.
fn discover(
    profile: &Profile,
    rid: RepoId,
    config: &Config,
    errors: &mut Vec<String>,
) -> Option<Discovered> {
    let user = *profile.id();
    let repo = profile.storage.repository(rid).ok()?;
    let set_aside: BTreeSet<String> = config.refused.iter().cloned().collect();
    let all = match carried::find_all(&repo, &user, &set_aside, errors) {
        Ok(all) => all,
        Err(err) => {
            errors.push(format!("{rid}: {err}"));
            return None;
        }
    };
    let merges = all
        .iter()
        .map(|carried| {
            // A set-aside Merge speaks for nothing, so it is no second node and hides no refusal
            let same_patch = all
                .iter()
                .filter(|other| other.patch == carried.patch && !other.is_set_aside);
            Found {
                merge_nodes: same_patch
                    .clone()
                    .filter(|other| other.revision == carried.revision)
                    .filter_map(Carried::node)
                    .collect::<BTreeSet<_>>()
                    .into_iter()
                    .collect(),
                merged_revisions: same_patch
                    .filter(|other| other.entry != carried.entry)
                    .map(|other| other.revision.into_inner())
                    .collect(),
                carried: carried.clone(),
            }
        })
        .collect();
    let default_branch = carried::default_branch(&repo)
        .map(|branch| format!("refs/namespaces/{user}/{branch}"))
        .ok();
    Some(Discovered {
        merges,
        default_branch,
    })
}

/// The outcome of a rule wait, as the line and level the log gives it.
fn wait_outcome(
    wait: Wait,
    name: &Name,
    rid: RepoId,
    about: &WaitAbout,
    canonical_error: Option<&str>,
    fetch_error: Option<String>,
) -> Outcome {
    let mut said = wait_said(name, wait, rid, about);
    let message = match (canonical_error, wait) {
        // The read failure is the reason, so it goes into the line itself
        (Some(error), Wait::NoBase) => {
            said.detail = said.detail.map(|detail| format!("{detail} ({error})"));
            format!("{name}: {} ({error})", wait_message(name, wait, rid, about))
        }
        _ => format!("{name}: {}", wait_message(name, wait, rid, about)),
    };
    let level = match wait {
        Wait::NoBase => Level::Error,
        _ => Level::Info,
    };
    Outcome {
        level,
        needs_second_node: wait == Wait::SecondNode,
        ..Outcome::wait(message, said, fetch_error, Retry::Backoff)
    }
}

/// What storage alone says of one user Merge, before any fetch.
enum Local {
    /// Not worth a word, as the repo is not seeded or the merge no longer evaluates.
    Drop,
    /// Settled, or failed to read.
    Settled(Outcome),
    /// Waits for a second node or its day, and for nothing else storage tells of.
    NeedsSecondNode { name: Name, outcome: Outcome },
    /// Could still be pushed, once a fetch and the scope allow.
    Open {
        scope: rule::Scope,
        name: Name,
        verdict: Verdict<Oid>,
        /// Why the canonical head could not be read, for the `no-base` wait's line.
        canonical_error: Option<String>,
        about: WaitAbout,
    },
}

/// The first half of a try, which reads storage only: no fetch, no write.
fn judge_local(
    profile: &Profile,
    unit: Unit,
    rid: RepoId,
    found: &Found,
    context: carried::Context<'_>,
    waiting_since: u64,
    who: &Who,
) -> Local {
    let scope = match node::seeding(profile, &rid) {
        Ok(Seeding::Seeded(scope)) => scope,
        Ok(Seeding::NotSeeded) => return Local::Drop,
        Err(err) => return Local::Settled(Outcome::error(None, &err, Retry::Backoff)),
    };
    let (facts, about) = match read_facts(profile, rid, &found.carried, context) {
        Ok(Some(read)) => read,
        Ok(None) => return Local::Drop,
        Err(err) => return Local::Settled(Outcome::error(None, &err, Retry::Backoff)),
    };
    for note in &about.notes {
        state::record(
            &config::dir(profile.home.path()),
            Level::Info,
            &format!("{rid}: {note}"),
        );
    }
    if let Some(bad) = &found.carried.bad_stamp {
        state::record(
            &config::dir(profile.home.path()),
            Level::Info,
            &format!(
                "{rid}: the stamp of Merge {} does not count: {bad}",
                found.carried.entry
            ),
        );
    }
    let name = name(&about, unit, rid, who);
    let wait_about = WaitAbout::of(&facts, &about, waiting_since);
    // One the delegates made moot since reads as merged and delays no copy
    let is_merged = matches!(
        facts.status,
        rule::Status::Merged | rule::Status::MergedElsewhere
    );
    if found.carried.is_set_aside && !is_merged {
        return Local::Settled(Outcome::set_aside(&name, &wait_about));
    }
    // Judging on the local view first spares a fetch for a merge that cannot be pushed anyway,
    // and lets a merged one read as done. A stale view under scope followed lacks only
    // newer facts, so what it settles stays true, and what it would push waits on the scope.
    // A missing base waits on the fetch too, as it may bring the canonical head
    match verdict(profile, rid, |objects| rule::judge(&facts, objects)) {
        Ok(verdict @ (Verdict::Push | Verdict::Wait(Wait::MissingCommit | Wait::NoBase))) => {
            Local::Open {
                scope,
                name,
                verdict,
                canonical_error: about.canonical_error,
                about: wait_about,
            }
        }
        Ok(Verdict::UpToDate) => {
            Local::Settled(up_to_date(profile, rid, &name, found, &wait_about))
        }
        Ok(verdict) => {
            let outcome = Outcome::settled(&verdict, &name, rid, found, &wait_about);
            if outcome.needs_second_node {
                Local::NeedsSecondNode { name, outcome }
            } else {
                Local::Settled(outcome)
            }
        }
        Err(err) => Local::Settled(Outcome::error(Some(&name), &err, Retry::Backoff)),
    }
}

/// The status of every user Merge storage has, as `rad carry status` shows them while the
/// service is down. It judges with `judge_local` as the service does, so no second rule
/// decides, and reads standing as it is now. When each merge began to wait and the known
/// authors come from `status`, the status file.
pub fn stored_merges(
    profile: &Profile,
    unit: Unit,
    config: &Config,
    status: &state::Status,
    errors: &mut Vec<String>,
) -> Vec<MergeStatus> {
    let mut merges = Vec::new();
    let rids = match repos(profile.storage.path()) {
        Ok(rids) => rids,
        Err(err) => {
            errors.push(err.to_string());
            return merges;
        }
    };
    for rid in rids {
        let Some(discovered) = discover(profile, rid, config, errors) else {
            continue;
        };
        for found in &discovered.merges {
            let carried = &found.carried;
            let key = waiting_key(rid, carried);
            let since = status.waits.began(&key, state::now());
            let who = who(carried, config);
            let context = context(rid, config, found, &status.waits, &status.known_authors);
            let outcome = match judge_local(profile, unit, rid, found, context, since, &who) {
                Local::Drop => continue,
                Local::Settled(outcome) => outcome,
                Local::NeedsSecondNode { outcome, .. } if status.waits.has_begun(&key) => outcome,
                // Only the service starts a day, once it has read every report
                Local::NeedsSecondNode { name, outcome } => {
                    wait_on_this_computer(profile, &Sweep::Reading, rid, carried, &name, config)
                        .unwrap_or(outcome)
                }
                Local::Open {
                    scope,
                    name,
                    verdict,
                    canonical_error,
                    about,
                } => match (rule::judge_before_fetch(scope), verdict) {
                    (Some(wait), _) => Outcome::wait(
                        format!("{name}: {}", wait_message(&name, wait, rid, &about)),
                        wait_said(&name, wait, rid, &about),
                        None,
                        Retry::Backoff,
                    ),
                    (None, Verdict::Wait(wait)) => {
                        wait_outcome(wait, &name, rid, &about, canonical_error.as_deref(), None)
                    }
                    // Storage alone says it could be pushed. The service still reads every
                    // report and fetches first, which may find a newer revision or a pause.
                    (None, _) => Outcome::wait(
                        format!(
                            "{name}: ready to push once rad carry has read every report and fetched"
                        ),
                        said(
                            &name,
                            "Ready to push once rad carry has read every report and fetched",
                            None,
                        ),
                        None,
                        Retry::Backoff,
                    ),
                },
            };
            if outcome.state != State::Done {
                merges.push(MergeStatus {
                    rid: rid.to_string(),
                    patch: carried.patch.to_string(),
                    carrier: carried
                        .node()
                        .map(|nid| nid.to_string())
                        .unwrap_or_default(),
                    entry: Some(carried.entry.to_string()),
                    state: outcome.state.name().to_owned(),
                    message: outcome.message.clone(),
                    next_try: None,
                    last_error: outcome.error.clone(),
                    said: outcome.said.clone(),
                });
            }
        }
    }
    merges
}

fn read_facts(
    profile: &Profile,
    rid: RepoId,
    carried: &Carried,
    context: carried::Context,
) -> Result<Option<carried::Judged>, Error> {
    let repo = profile
        .storage
        .repository(rid)
        .map_err(|err| Error::msg("opening the repo", err.to_string()))?;
    carried::facts(&repo, carried, context)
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

/// The default branch has the commit. That is settled only if the user's signed refs say so
/// too, because a push stopped half way, or a restore the node's stop prevented, leaves the
/// branch advanced but unsigned, and the next Radicle write would sign it with nobody choosing
/// it.
fn up_to_date(
    profile: &Profile,
    rid: RepoId,
    name: &Name,
    found: &Found,
    about: &WaitAbout,
) -> Outcome {
    let is_signed = profile
        .storage
        .repository(rid)
        .map_err(|err| Error::msg("opening the repo", err.to_string()))
        .and_then(|repo| push::is_branch_signed(&repo, profile.id()));
    let branch = &name.branch;
    match is_signed {
        Ok(true) => Outcome::settled(&Verdict::UpToDate, name, rid, found, about),
        Ok(false) => Outcome {
            state: State::Waiting,
            level: Level::Error,
            message: format!(
                "{name}: the {branch} branch has it, but your signed refs do not, so it was never announced. The next Radicle write on the Radicle CLI's node will sign the branch as it is."
            ),
            said: said(
                name,
                &format!(
                    "The {branch} branch has it, but your signed refs do not, so it was never announced. The next Radicle write on the Radicle CLI's node will sign the branch as it is"
                ),
                None,
            ),
            error: None,
            retry: Retry::No,
            mark: Mark::None,
            needs_second_node: false,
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
#[derive(Debug, Clone, PartialEq, Eq)]
enum Mark {
    None,
    /// A clean push, which clears the repo's problems but a `Published` one.
    Clean,
    /// A push that went wrong, which stays until a clean one in the same repo.
    Problem,
    /// A push that published as yours a change no live node chose, which stays until the user
    /// clears it, because it is the only notice of what nothing takes back. It carries its own
    /// words, so the merge's row keeps its own and never shows the alarm once it is cleared.
    Published {
        alarm: Said,
        /// What the push itself was, so the alarm neither pushes its own problem out of the
        /// status nor keeps a clean push from clearing the repo's earlier ones.
        push: PushWas,
    },
}

/// What a push that also published was, on its own.
#[derive(Debug, Clone, PartialEq, Eq)]
enum PushWas {
    Clean,
    /// It went wrong, with its log line and its words.
    WentWrong(Box<(String, Said)>),
    /// It did not advance the branch, or failed before it could tell.
    Neither,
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
    /// Whether the merge waits on rule 7 alone.
    needs_second_node: bool,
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
            needs_second_node: false,
        }
    }

    /// `add` set the Merge aside when it took its node back from a pause or a removal, so only
    /// merging again from another node pushes.
    fn set_aside(name: &Name, about: &WaitAbout) -> Self {
        let node = about.node_text();
        let detail = format!(
            "Merged on {node} before you added that node again, so this merge is not pushed"
        );
        Self {
            state: State::Refused,
            level: Level::Info,
            message: format!(
                "{name}: won't be pushed (set-aside), merged on {node} before you added that node again"
            ),
            said: said(name, &detail, None),
            error: None,
            retry: Retry::No,
            mark: Mark::None,
            needs_second_node: false,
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
            needs_second_node: false,
        }
    }

    /// No retry, because the node coming back starts a pass over every repo.
    fn node_stopped(name: &Name) -> Self {
        Self {
            state: State::Waiting,
            level: Level::Error,
            message: format!("{name}: {}", node::not_running(name.unit)),
            said: said(name, "The Radicle CLI's node is stopped", None),
            error: None,
            retry: Retry::No,
            mark: Mark::None,
            needs_second_node: false,
        }
    }

    /// A push that waits for what your seeds have of your work, with why.
    fn unasked(name: &Name, wait: &Error) -> Self {
        let said = Said {
            is_user_needed: true,
            ..said(name, &format!("Not pushed yet, {wait}"), None)
        };
        Self::wait(format!("{name}: {wait}"), said, None, Retry::Backoff)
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
            needs_second_node: false,
        }
    }

    fn settled(
        verdict: &Verdict<Oid>,
        name: &Name,
        rid: RepoId,
        found: &Found,
        about: &WaitAbout,
    ) -> Self {
        let (state, message, said) = match verdict {
            Verdict::UpToDate => (
                State::UpToDate,
                format!("{name}: already up to date"),
                subject_only(name),
            ),
            Verdict::Refuse(Refusal::Merged) => {
                (State::Done, format!("{name}: merged"), subject_only(name))
            }
            // Another Merge of the user's names the newer revision and speaks for the patch
            Verdict::Refuse(Refusal::NewerRevision(newer))
                if found.merged_revisions.contains(newer) =>
            {
                (
                    State::Done,
                    format!("{name}: a later merge of the newer revision {newer} replaces it"),
                    subject_only(name),
                )
            }
            Verdict::Refuse(refusal) => (
                if *refusal == Refusal::MergedElsewhere {
                    State::MergedElsewhere
                } else {
                    State::Refused
                },
                format!(
                    "{name}: won't be pushed ({}), {}",
                    // `rm` removes a node, so the log says so, where the shared cases keep
                    // the carrier nodes' own word
                    match refusal {
                        Refusal::ForgottenCarrier => "removed-carrier",
                        other => other.name(),
                    },
                    refusal_message(refusal, &name.branch, about)
                ),
                Said {
                    // Only the user can change what the key may do, or merge again on a node
                    // that names itself or on this one
                    is_user_needed: matches!(
                        refusal,
                        Refusal::NotAllowed | Refusal::NoStamp | Refusal::MergedUnverified
                    ),
                    ..said(name, &refusal_detail(refusal, &name.branch, about), None)
                },
            ),
            Verdict::Push => (
                State::Waiting,
                format!("{name}: can be pushed"),
                said(name, "Ready to push", None),
            ),
            Verdict::Wait(wait) => (
                State::Waiting,
                format!("{name}: {}", wait_message(name, *wait, rid, about)),
                wait_said(name, *wait, rid, about),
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
            needs_second_node: *verdict == Verdict::Wait(Wait::SecondNode),
        }
    }
}

/// How a carrier reads: in full for the log, by its name alone for the status.
struct Who {
    log: String,
    short: String,
}

/// The node a Merge's stamp names, by its `add` name when it has one, else `node` and its
/// Node ID's last 8 characters.
fn who(carried: &Carried, config: &Config) -> Who {
    match &carried.stamp {
        Some(rule::Stamp::Node(nid)) => node_who(nid, config),
        Some(rule::Stamp::Newer) => Who {
            log: "a node on a newer stamp".to_owned(),
            short: "a node on a newer stamp".to_owned(),
        },
        None => Who {
            log: "a node that names itself in no change".to_owned(),
            short: "an unnamed node".to_owned(),
        },
    }
}

fn node_who(nid: &NodeId, config: &Config) -> Who {
    match config.name_of(nid) {
        Some(name) => {
            let name = state::printable(name);
            Who {
                log: crate::log_who(&name, nid),
                short: name,
            }
        }
        None => {
            let nid = nid.to_string();
            let tail = format!("node {}", &nid[nid.len().saturating_sub(8)..]);
            Who {
                log: tail.clone(),
                short: tail,
            }
        }
    }
}

/// What a wait or a refusal names beyond the merge: the nodes involved and rule 7's time.
#[derive(Debug, Clone, Default)]
struct WaitAbout {
    /// The node the Merge's stamp names.
    node: Option<NodeId>,
    /// The node the merged revision's stamp names.
    revision_node: Option<NodeId>,
    /// When rule 7's day ends.
    due: u64,
    /// Whether rule 7 makes the code wait, as this node has yet to push code of that author.
    is_author_new: bool,
    is_merge_published: bool,
}

impl WaitAbout {
    fn of_merge(carried: &Carried, waiting_since: u64) -> Self {
        Self {
            node: carried.node(),
            revision_node: None,
            due: waiting_since.saturating_add(DAY),
            is_author_new: false,
            is_merge_published: false,
        }
    }

    fn of(
        facts: &rule::Facts<radicle::crypto::PublicKey, Oid, NodeId>,
        about: &carried::About,
        waiting_since: u64,
    ) -> Self {
        let node = |stamp: &Option<rule::Stamp<NodeId>>| match stamp {
            Some(rule::Stamp::Node(nid)) => Some(*nid),
            _ => None,
        };
        Self {
            node: node(&facts.merge.stamp),
            revision_node: facts
                .revisions
                .iter()
                .find(|revision| revision.id == facts.merge.revision)
                .and_then(|revision| node(&revision.stamp)),
            due: waiting_since.saturating_add(DAY),
            is_author_new: facts.is_author_new,
            is_merge_published: about.is_merge_published,
        }
    }

    fn node_text(&self) -> String {
        self.node
            .map_or_else(|| "its node".to_owned(), |nid| format!("node {nid}"))
    }

    fn revision_node_text(&self) -> String {
        self.revision_node.map_or_else(
            || "the node that pushed the revision".to_owned(),
            |nid| format!("node {nid}, which pushed the revision,"),
        )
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

/// The repos this node seeds where the user is a delegate, where a final report is published,
/// and why each repo that could not be told was left out, so one broken repo delays the
/// report only there. An error when storage cannot be listed.
pub fn delegate_repos(profile: &Profile) -> Result<(Vec<RepoId>, Vec<String>), Error> {
    let user = *profile.id();
    let mut delegate = Vec::new();
    let mut unknown = Vec::new();
    for rid in repos(profile.storage.path())? {
        match is_watched(profile, rid, &user) {
            Ok(true) => delegate.push(rid),
            Ok(false) => {}
            Err(reason) => unknown.push(format!(
                "Couldn't tell whether you are a delegate of {rid} ({})",
                unreadable(profile, rid, &reason)
            )),
        }
    }
    Ok((delegate, unknown))
}

/// A repo's name as its identity says, `None` when it cannot be read.
pub fn repo_name(profile: &Profile, rid: RepoId) -> Option<String> {
    let repo = profile.storage.repository(rid).ok()?;
    let doc = carried::identity_doc(&repo).ok()?.doc;
    let project = doc.project()?.ok()?;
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

/// The status's words for a rule wait.
fn wait_said(name: &Name, wait: Wait, rid: RepoId, about: &WaitAbout) -> Said {
    let unit = name.unit;
    let report = |nid: Option<NodeId>| {
        view::carry_command(
            unit,
            &format!(
                "report {}",
                nid.map_or_else(|| "<NID>".to_owned(), |nid| nid.to_string())
            ),
        )
    };
    match wait {
        Wait::ScopeFollowed => said(
            name,
            "The Radicle CLI's node seeds this repository with scope followed, so it may not see the patch author's newest revision",
            Some(&view::rad_command(unit, &format!("seed {rid} --scope all"))),
        ),
        Wait::NoFetch => said(name, "The repository has not been fetched yet", None),
        Wait::MissingCommit => said(name, "The commit has not arrived yet", None),
        Wait::NoBase => said(
            name,
            "You have no default branch in this repository and its canonical head cannot be computed, so there is nothing to fast-forward",
            None,
        ),
        // The user cannot know from here whether the node is theirs, so no action is due
        Wait::NotAdded => Said {
            is_user_needed: false,
            ..said(
                name,
                &format!(
                    "Only merges from a node you added are pushed. If {} is yours, add it",
                    about.node_text()
                ),
                Some(&view::carry_command(unit, "add <NID> --name <name>")),
            )
        },
        Wait::NotAddedRevision => Said {
            is_user_needed: false,
            ..said(
                name,
                &format!(
                    "{} is not added. If it is yours, add it",
                    about.revision_node_text()
                ),
                Some(&view::carry_command(unit, "add <NID> --name <name>")),
            )
        },
        Wait::PausedNode => said(
            name,
            &format!(
                "{} is paused. If it was taken, report it. If it is safe, add it again",
                about.node_text()
            ),
            Some(&report(about.node)),
        ),
        Wait::PausedRevision => said(
            name,
            &format!(
                "{} is paused. If it was taken, report it. If it is safe, add it again",
                about.revision_node_text()
            ),
            Some(&report(about.revision_node)),
        ),
        Wait::NewerStamp => said(
            name,
            "A node names itself in a newer way than this rad carry reads. Update rad carry",
            None,
        ),
        Wait::SecondNode => said(
            name,
            &format!(
                "{}. It will be pushed once a second node of yours merges it too, or after {}",
                if about.is_author_new {
                    "rad carry has no record of pushing this author's code in this repository"
                } else {
                    "No second node of yours vouches for this code, which is signed as yours"
                },
                state::utc(about.due)
            ),
            None,
        ),
    }
}

/// The log line written before the push, so a stop part way through still leaves a record.
fn pushing_message(name: &Name) -> String {
    format!("Pushing {name}")
}

fn pushed_message(name: &Name) -> String {
    format!("Pushed {name}")
}

fn wait_message(name: &Name, wait: Wait, rid: RepoId, about: &WaitAbout) -> String {
    match wait {
        Wait::ScopeFollowed => format!(
            "The Radicle CLI's node seeds {rid} with scope followed, so it may not see the patch author's newest revision. Run `{}` to let rad carry push merges here.",
            view::rad_command(name.unit, &format!("seed {rid} --scope all"))
        ),
        Wait::NoFetch => "waiting for a fetch".to_owned(),
        Wait::MissingCommit => "waiting for the commit to arrive".to_owned(),
        Wait::NoBase => format!(
            "waiting, as you have no default branch in {rid} and its canonical head cannot be computed, so there is nothing to fast-forward"
        ),
        Wait::NotAdded => format!(
            "only merges from a node added with `{}` are pushed, and {} is not",
            view::carry_command(name.unit, "add <NID>"),
            about.node_text()
        ),
        Wait::NotAddedRevision => format!(
            "waiting, as {} is not added with `{}`",
            about.revision_node_text(),
            view::carry_command(name.unit, "add <NID>")
        ),
        Wait::PausedNode => format!("waiting, as {} is paused", about.node_text()),
        Wait::PausedRevision => format!("waiting, as {} is paused", about.revision_node_text()),
        Wait::NewerStamp => "waiting, as a node names itself in a newer way than this rad carry reads. Update rad carry.".to_owned(),
        Wait::SecondNode => format!(
            "waiting for a merge of it from a second node of yours, or until {}{}",
            state::utc(about.due),
            if about.is_author_new {
                ", as rad carry has no record of pushing this author's code in this repository"
            } else {
                ""
            }
        ),
    }
}

/// What the status says of a refusal. The newer revision shows as the short commit id.
fn refusal_detail(refusal: &Refusal<Oid>, branch: &str, about: &WaitAbout) -> String {
    match refusal {
        Refusal::NewerRevision(newer) => {
            format!(
                "a newer revision, {}, came after it. Merging it from the Radicle CLI instead would publish every revision on that patch as yours",
                &newer.to_string()[..7]
            )
        }
        Refusal::NoStamp => {
            "Merged by a node that doesn't name itself in each change, so rad carry can't tell which node it was".to_owned()
        }
        other => refusal_message(other, branch, about),
    }
}

fn refusal_message(refusal: &Refusal<Oid>, branch: &str, about: &WaitAbout) -> String {
    match refusal {
        Refusal::NotUser => "it was signed with a key other than your Radicle CLI's private key".to_owned(),
        Refusal::NoStamp => {
            "the node that merged it doesn't name itself in each change, so rad carry can't tell which node it was".to_owned()
        }
        Refusal::ForgottenCarrier => format!("{} was removed", about.node_text()),
        Refusal::ReportedCarrier => format!("{} was reported stolen", about.node_text()),
        Refusal::DisownedRevision => format!(
            "{} was removed or reported stolen",
            about.revision_node_text()
        ),
        Refusal::UnstampedRevision => {
            "the revision names no node of yours".to_owned()
        }
        Refusal::Archived => "the patch is archived".to_owned(),
        Refusal::Merged => "the patch is already merged".to_owned(),
        Refusal::MergedElsewhere => format!(
            "the patch is already merged, and the {branch} branch doesn't have this commit{}",
            if about.is_merge_published {
                ""
            } else {
                ". Later changes to the patch from that node won't be copied"
            }
        ),
        Refusal::MergedUnverified => format!(
            "the patch is marked as merged, but fewer delegates than the threshold merged the same revision at its head, and the {branch} branch doesn't have the commit this merge names. Check the patch. Merging it with the Radicle CLI on this computer would push it, and may publish every revision on it as yours"
        ),
        Refusal::NotDefaultTarget => "the patch targets another branch".to_owned(),
        Refusal::Redacted => "its revision was redacted".to_owned(),
        Refusal::NewerRevision(newer) => format!("a newer revision {newer} came after it"),
        Refusal::NotHead => "it names a commit other than the revision's head".to_owned(),
        Refusal::NotAllowed => "your identity is not allowed to advance the default branch".to_owned(),
        Refusal::NotFastForward => format!("the {branch} branch advanced past the patch's base"),
    }
}

#[cfg(test)]
mod tests {
    use std::str::FromStr as _;

    use super::*;
    use crate::term::Style;

    fn pushed_name() -> Name {
        Name {
            unit: Unit::AtLogin,
            log: "R1 \"Fix\" in rad:z2vj8AW1HqtMjqPBxTT85NJHKys1P".to_owned(),
            row: "R1 \"Fix\" from phone".to_owned(),
            repo: Some("carry".to_owned()),
            branch: "master".to_owned(),
        }
    }

    #[test]
    fn nothing_is_written_on_answers_from_before_the_nodes_stream_ended() {
        let dir = tempfile::tempdir().expect("a temp dir");
        let home = radicle::profile::Home::new(dir.path()).expect("a home");
        let alias = "me".parse().expect("an alias");
        let profile = Profile::init(home, alias, None, radicle::crypto::Seed::new([7; 32]))
            .expect("a profile");
        let socket = dir.path().join("fake.sock");
        let node = crate::probe::tests::UnixListener::bind(&socket).expect("a socket");
        let ended = Arc::new(AtomicU64::new(0));
        let mut refusals = node::Refusals::new(Arc::clone(&ended));
        let (sender, receiver) = mpsc::channel();
        let counter = Arc::clone(&ended);
        thread::spawn(move || listen(&socket, &sender, &counter));
        let stream = node.accept().expect("the subscribe");
        assert!(matches!(receiver.recv(), Ok(Message::Connected(0))));
        let config = Config::default();
        let carry = config::dir(dir.path());
        let write = |refusals: &mut node::Refusals| {
            [
                node::ask_seeds(&profile, &config, rid(1), refusals).err(),
                copy::write(&profile, &carry, rid(1), &[], &config, refusals).err(),
            ]
            .map(|err| err.is_some_and(|err| err.is_wait))
        };
        assert_eq!(write(&mut refusals), [false, false]);
        // The node stops, and the message that says so is not taken, as in a long pass
        drop(stream);
        let deadline = Instant::now() + Duration::from_secs(5);
        while ended.load(Ordering::SeqCst) == 0 && Instant::now() < deadline {
            thread::sleep(Duration::from_millis(10));
        }
        assert_eq!(write(&mut refusals), [true, true]);
        refusals.forget_shown(1);
        assert_eq!(write(&mut refusals), [false, false]);
    }

    #[test]
    fn the_profile_is_replaced_only_by_the_one_of_the_same_home_and_node_id() {
        let profile = |byte: u8, dir: &Path| {
            Profile::init(
                radicle::profile::Home::new(dir).expect("a home"),
                "me".parse().expect("an alias"),
                None,
                radicle::crypto::Seed::new([byte; 32]),
            )
            .expect("a profile")
        };
        let dirs = [(); 3].map(|()| tempfile::tempdir().expect("a temp dir"));
        let current = profile(7, dirs[0].path());
        let mut changed = current.clone();
        changed.config.node.alias = "changed".parse().expect("an alias");
        let taken = reloaded(&current, Ok(changed)).expect("the same home");
        assert_eq!(taken.config.node.alias.as_str(), "changed");
        assert!(reloaded(&current, Ok(profile(7, dirs[1].path()))).is_err());
        let mut rekeyed = current.clone();
        rekeyed.public_key = *profile(8, dirs[2].path()).id();
        assert!(reloaded(&current, Ok(rekeyed)).is_err());
        let missing = radicle::profile::Error::NotFound(dirs[0].path().to_owned());
        assert!(reloaded(&current, Err(missing)).is_err());
    }

    #[test]
    fn a_repo_a_seed_was_slow_with_goes_last_whatever_is_due_in_it() {
        let nid = NodeId::from([1; 32]);
        let mut refusals = node::Refusals::default();
        refusals.time_out(rid(3), nid, "timed out");
        thread::sleep(Duration::from_millis(2));
        refusals.time_out(rid(1), nid, "timed out");
        let [publishes, copies, merges] = [1, 2, 3].map(|byte| BTreeSet::from([rid(byte)]));
        assert_eq!(
            in_order(&[&publishes, &copies, &merges], &refusals),
            [rid(2), rid(3), rid(1)]
        );
    }

    /// A reported node's change the push published on the patch `byte` repeated.
    fn unchosen(byte: &str) -> copy::Unchosen {
        copy::Unchosen {
            patch: Oid::from_str(byte.repeat(40).as_str()).expect("an oid"),
            what: "a change of yours from phone, which you reported (1a2b3c4)".to_owned(),
            publishes: copy::Publishes::Yours,
            next: None,
        }
    }

    #[test]
    fn what_a_push_published_stays_in_the_status_after_a_later_clean_push_in_that_repo() {
        let name = pushed_name();
        let rid = "rad:z2vj8AW1HqtMjqPBxTT85NJHKys1P";
        let alarm = with_published(
            Outcome::pushed(&name),
            Ok(vec![unchosen("a"), unchosen("b")]),
            &name,
        );
        assert!(
            alarm.message.contains("patch aaaaaaa") && alarm.message.contains("patch bbbbbbb"),
            "the log line names every patch: {}",
            alarm.message
        );
        // A push that went wrong in that repo before
        let wrong = after_push(AfterPush::PushedWithoutMerge, &name);
        let mut problems = problems_of(rid.to_owned(), &wrong);
        add_problems(&mut problems, rid.to_owned(), &alarm);
        assert!(
            problems
                .iter()
                .all(|problem| problem.message == state::PUBLISHED),
            "a clean push that also published drops what went wrong before: {problems:?}"
        );
        // The next merge in the same pass pushes clean
        after_clean_push(&mut problems, rid);
        assert_eq!(problems.len(), 1, "the alarm is gone after a clean push");
        assert_eq!(problems[0].message, state::PUBLISHED);
        assert_eq!(
            problems[0].said.fix.as_deref(),
            Some("rad carry status --clear")
        );
        // The merge's own row never carries the alarm, which would show again once cleared
        assert_eq!(alarm.said, subject_only(&name));
    }

    /// The alarm must not hide that the same push moved the branch wrong, which a later re-judge
    /// of the merge's row would otherwise leave nowhere but the log.
    #[test]
    fn a_push_that_went_wrong_and_published_keeps_both_problems() {
        let name = pushed_name();
        let rid = "rad:z2vj8AW1HqtMjqPBxTT85NJHKys1P";
        let to = Oid::from_str("c".repeat(40).as_str()).expect("an oid");
        let wrong = after_push(AfterPush::MovedElsewhere { to }, &name);
        let alarm = with_published(wrong, Ok(vec![unchosen("a")]), &name);
        let problems = problems_of(rid.to_owned(), &alarm);
        assert_eq!(
            problems.len(),
            2,
            "both problems reach the status: {problems:?}"
        );
        assert!(
            problems
                .iter()
                .any(|problem| problem.message == state::PUBLISHED)
        );
        assert!(
            problems
                .iter()
                .any(|problem| problem.message != state::PUBLISHED),
            "the push's own problem stays: {problems:?}"
        );
    }

    fn nid(byte: u8) -> NodeId {
        NodeId::from(radicle::crypto::PublicKey::from([byte; 32]))
    }

    /// A v1 report from `by` naming `node`, with its tree and its id each `tree` and `id`
    /// repeated.
    fn report(by: u8, node: u8, tree: u8, id: u8) -> report::Report {
        let tree = Oid::from_str(&format!("{tree:02x}").repeat(20)).expect("an oid");
        report::Report {
            by: nid(by),
            node: nid(node),
            tree,
            id: Some(format!("{id:02x}").repeat(16)),
            commit: tree,
            time: Some(5),
            is_unread: false,
            is_final: false,
        }
    }

    fn rid(repo: u8) -> RepoId {
        RepoId::from(Oid::from_str(&format!("{repo:02x}").repeat(20)).expect("an oid"))
    }

    /// A restored home can have a config from before the report, or none, beside a storage
    /// that has the report, and the stolen node would push again.
    #[test]
    fn your_own_final_report_reports_its_node_again_and_signs_nothing() {
        let mut config = Config::default();
        config.carriers.push(config::Carrier {
            nid: nid(2),
            name: "lost".to_owned(),
            added: 0,
            was_followed_before: false,
            other: BTreeMap::new(),
        });
        let final_report = report::Report {
            is_final: true,
            ..report(9, 2, 1, 1)
        };
        let applied = apply_reports(&mut config, rid(1), vec![final_report.clone()], 10);
        assert_eq!(applied.reported, vec![(nid(2), "lost".to_owned())]);
        assert_eq!(config.standing(&nid(2)), Standing::Reported);
        assert!(config.carriers.is_empty());
        // A publish would sign in repositories a restore can have left behind
        let queued = [config::Pending {
            act: Act::Block,
            nid: nid(2),
            rid: None,
        }];
        assert_eq!(config.pending, queued);
        // The report's own time, or writing it again would replace the commit published before
        assert_eq!(config.reported[0].at, 5);
        // Found in the next repository, it counts as published there
        let again = apply_reports(&mut config, rid(2), vec![final_report.clone()], 20);
        assert!(again.reported.is_empty() && again.has_changed);
        let found = [rid(1), rid(2)].map(|rid| rid.to_string());
        assert_eq!(config.reported[0].published, found);
        assert_eq!(config.pending, queued);
        assert!(!apply_reports(&mut config, rid(2), vec![final_report], 30).has_changed);
    }

    #[test]
    fn a_held_lock_keeps_a_pause_waiting_but_not_the_note_that_a_report_is_in_one_more_repo() {
        let dir = tempfile::tempdir().expect("a temp dir");
        let final_report = report::Report {
            is_final: true,
            ..report(9, 2, 1, 1)
        };
        let mut config = Config::default();
        apply_reports(&mut config, rid(1), vec![final_report.clone()], 10);
        config::save(dir.path(), &config).expect("it saves");
        let record = |report: report::Report| {
            let (sender, receiver) = mpsc::channel();
            let dir = dir.path().to_owned();
            thread::spawn(move || {
                let config = config::load(&dir).expect("a config");
                let applied = record_reports(&dir, config, rid(2), vec![report], || false);
                sender.send(applied.is_ok())
            });
            receiver
        };
        let read = || config::load(dir.path()).expect("a config");
        let lock = config::try_lock(dir.path()).expect("a lock file");
        assert!(lock.is_some());
        let noted = record(final_report.clone()).recv_timeout(Duration::from_secs(10));
        assert_eq!(noted, Ok(true));
        assert_eq!(read().reported[0].published, [rid(1).to_string()]);
        let paused = record(report(3, 4, 2, 2));
        let early = paused.recv_timeout(Duration::from_millis(500));
        assert_eq!(early, Err(RecvTimeoutError::Timeout));
        drop(lock);
        assert_eq!(paused.recv_timeout(Duration::from_secs(10)), Ok(true));
        assert_eq!(read().standing(&nid(4)), Standing::Paused);
        let both = [rid(1), rid(2)].map(|rid| rid.to_string());
        // A program another test starts holds a copy of the released lock for a moment
        let is_noted = (0..100).any(|_| {
            thread::sleep(Duration::from_millis(20));
            let noted = record(final_report.clone()).recv_timeout(Duration::from_secs(10));
            assert_eq!(noted, Ok(true));
            read().reported[0].published == both
        });
        assert!(is_noted);
    }

    #[test]
    fn a_home_with_a_different_key_once_the_lock_is_taken_gets_no_pause() {
        let dir = tempfile::tempdir().expect("a temp dir");
        let reports = vec![report(3, 4, 2, 2)];
        let applied = record_reports(dir.path(), Config::default(), rid(1), reports, || true);
        assert!(matches!(applied, Ok(None)));
        let config = config::load(dir.path()).expect("a config");
        assert_eq!(config.standing(&nid(4)), Standing::NotAdded);
    }

    #[test]
    fn only_a_key_that_was_read_can_say_that_the_home_was_replaced() {
        let dir = tempfile::tempdir().expect("a temp dir");
        let keystore = Keystore::new(&dir.path());
        assert!(!has_other_key(&keystore, &nid(1)));
        let user = keystore
            .init("user", None, radicle::crypto::Seed::new([1; 32]))
            .expect("a key");
        assert!(!has_other_key(&keystore, &user));
        assert!(has_other_key(&keystore, &nid(1)));
        let written = |user: &NodeId| {
            write_status_of(&keystore, user, dir.path(), &state::Status::default());
            state::read_status(dir.path()).is_some()
        };
        assert!(!written(&nid(1)));
        assert!(written(&user));
        std::fs::write(dir.path().join("radicle.pub"), "").expect("it writes");
        assert!(!has_other_key(&keystore, &nid(1)));
    }

    /// An empty list would read as a storage that has no report.
    #[test]
    fn storage_that_cannot_be_listed_is_an_error_and_not_an_empty_list() {
        let dir = tempfile::tempdir().expect("a temp dir");
        assert!(repos(&dir.path().join("gone")).is_err());
        let rid = "z2XsFhTLvCYSEywzvRiUq8wWeggwJ";
        fs::create_dir(dir.path().join(rid)).expect("a repo");
        fs::create_dir(dir.path().join("not-a-rid")).expect("a dir");
        assert_eq!(
            repos(dir.path()).expect("listed"),
            vec![format!("rad:{rid}").parse::<RepoId>().expect("a rid")]
        );
    }

    /// Nothing from the network loosens a pause: only `add` or `report` ends a pause.
    #[test]
    fn the_push_time_read_takes_every_repos_reports_and_one_unreadable_repo_fails_it() {
        let one: RepoId = "rad:z2XsFhTLvCYSEywzvRiUq8wWeggwJ".parse().expect("a rid");
        let two: RepoId = "rad:z3gqcJUoA1n9HaHKufZs5FCSGazv5".parse().expect("a rid");
        let read = |rid: RepoId| {
            Ok(report::Read {
                reports: if rid == two {
                    vec![report(1, 2, 1, 1)]
                } else {
                    Vec::new()
                },
                ..report::Read::default()
            })
        };
        let reports = stored_reports(&[one, two], read).expect("both read");
        let mut config = Config::default();
        for (rid, reports) in reports {
            apply_reports(&mut config, rid, reports, 10);
        }
        assert_eq!(config.standing(&nid(2)), Standing::Paused);

        let broken = |rid: RepoId| {
            if rid == one {
                Err("bad".to_owned())
            } else {
                read(rid)
            }
        };
        assert_eq!(
            stored_reports(&[one, two], broken).map(|_| ()),
            Err((one, "bad".to_owned()))
        );
    }

    #[test]
    fn a_report_pauses_until_add_and_a_reported_writer_or_an_answered_one_pauses_nothing() {
        let mut config = Config::default();
        let applied = apply_reports(&mut config, rid(1), vec![report(1, 2, 1, 1)], 10);
        assert_eq!(applied.paused.len(), 1);
        assert_eq!(config.standing(&nid(2)), Standing::Paused);

        // The report dropped or rewound: nothing read lifts the pause
        apply_reports(&mut config, rid(1), Vec::new(), 20);
        assert_eq!(config.standing(&nid(2)), Standing::Paused);

        // `add` lifted it and answered it, so the same report replayed pauses nothing, while
        // a new report of the same node does
        answer(&mut config, &nid(2), &[]);
        assert!(
            apply_reports(&mut config, rid(1), vec![report(1, 2, 1, 1)], 30)
                .paused
                .is_empty()
        );
        assert_eq!(
            apply_reports(&mut config, rid(1), vec![report(1, 2, 2, 2)], 40)
                .paused
                .len(),
            1
        );

        // A reported writer pauses nothing, and a reported node stays reported
        config.paused.clear();
        config.reported.push(config::Reported {
            nid: nid(1),
            name: "lost".to_owned(),
            at: 0,
            id: "00".repeat(16),
            published: Vec::new(),
        });
        let applied = apply_reports(&mut config, rid(1), vec![report(1, 3, 2, 2)], 50);
        assert!(applied.paused.is_empty());
        assert_eq!(applied.from_reported, vec![nid(1)]);
        apply_reports(&mut config, rid(1), vec![report(3, 1, 1, 1)], 60);
        assert_eq!(config.standing(&nid(1)), Standing::Reported);
    }

    /// A node of the user's whose key changed writes its report again with the same id in its
    /// new namespace, so under a new tree, and the user answered it already.
    #[test]
    fn an_answered_report_written_again_by_another_writer_pauses_nothing() {
        let mut config = Config::default();
        apply_reports(&mut config, rid(1), vec![report(1, 2, 1, 1)], 10);
        answer(&mut config, &nid(2), &[report(1, 2, 1, 1)]);
        assert!(
            apply_reports(&mut config, rid(1), vec![report(3, 2, 3, 1)], 20)
                .paused
                .is_empty()
        );
        assert!(config.paused.is_empty());
        // The answer is the paused node's alone, so the same id naming another node pauses it
        assert_eq!(
            apply_reports(&mut config, rid(1), vec![report(3, 4, 3, 1)], 30)
                .paused
                .len(),
            1
        );
    }

    #[test]
    fn a_push_waits_while_the_start_sweep_is_reading_or_left_a_repo_unread() {
        let name = Name {
            unit: Unit::AtLogin,
            log: "R1".to_owned(),
            row: "R1".to_owned(),
            repo: None,
            branch: "main".to_owned(),
        };
        assert!(sweep_wait(&Sweep::Reading, &name).is_some());
        let unread = Sweep::Unread {
            rids: vec!["rad:z3gqcJUoA1n9HaHKufZs5FCSGazv5".to_owned()],
            seeds: BTreeMap::new(),
            unpublished: Vec::new(),
        };
        assert!(sweep_wait(&unread, &name).is_some());
        assert!(sweep_wait(&Sweep::Done, &name).is_none());
    }

    /// A report may sit only at one of your preferred seeds, or, once a carrier is added,
    /// at a seed this node never heard of, so neither counts a repo as read.
    #[test]
    fn a_repo_is_unread_while_a_preferred_seed_did_not_answer_or_a_carrier_could_have_written() {
        let rid: RepoId = "rad:z3gqcJUoA1n9HaHKufZs5FCSGazv5"
            .parse()
            .expect("a repo id");
        let seed = NodeId::from(radicle::crypto::PublicKey::from([2; 32]));
        assert_eq!(
            swept(
                Ok(Fetched::Reached),
                || false,
                Carriers::Some,
                Unit::AtLogin,
                rid
            ),
            Ok(Swept::Fetched)
        );
        let (why, seeds) = swept(
            Ok(Fetched::Missed {
                seeds: vec![(seed, "peer is not connected".to_owned())],
            }),
            || false,
            Carriers::Some,
            Unit::AtLogin,
            rid,
        )
        .expect_err("a preferred seed did not answer");
        assert_eq!(seeds, vec![seed]);
        assert!(why.contains(&seed.to_string()), "{why}");
        assert_eq!(
            swept(
                Ok(Fetched::Unpublished {
                    dropped: Vec::new()
                }),
                || true,
                Carriers::None,
                Unit::AtLogin,
                rid
            ),
            Ok(Swept::Unpublished {
                dropped: Vec::new()
            })
        );
        assert!(
            swept(
                Ok(Fetched::Unpublished {
                    dropped: Vec::new()
                }),
                || true,
                Carriers::Some,
                Unit::AtLogin,
                rid
            )
            .is_err()
        );
    }

    #[test]
    fn one_repo_the_sweep_cannot_fetch_or_read_stops_every_push_until_a_full_sweep_reads_all() {
        let one: RepoId = "rad:z2XsFhTLvCYSEywzvRiUq8wWeggwJ"
            .parse()
            .expect("a repo id");
        let two: RepoId = "rad:z3gqcJUoA1n9HaHKufZs5FCSGazv5"
            .parse()
            .expect("a repo id");
        let unread = sweep(
            &[one, two],
            |rid| {
                if rid == two {
                    Err("no seed".to_owned())
                } else {
                    Ok(())
                }
            },
            |_| Ok(()),
        );
        assert_eq!(unread, vec![(two, "no seed".to_owned())]);
        let unread = sweep(
            &[one, two],
            |_| Ok(()),
            |rid| {
                if rid == one {
                    Err("unreadable".to_owned())
                } else {
                    Ok(())
                }
            },
        );
        assert_eq!(unread, vec![(one, "unreadable".to_owned())]);
        assert!(sweep(&[one, two], |_| Ok(()), |_| Ok(())).is_empty());
    }

    #[test]
    fn the_start_line_for_a_key_that_cannot_sign_carries_its_fix_and_cause() {
        let wrong = view::key_fix(Unit::System, view::KeyProblem::WrongPassphrase);
        let line = no_key_line(wrong, "unlock failed");
        assert!(
            line.contains("does not unlock your Radicle CLI's private key"),
            "{line}"
        );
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
        let about = WaitAbout::default();
        let seed = wait_message(&name, Wait::ScopeFollowed, rid, &about);
        assert!(seed.contains("`sudo rad-system seed "), "{seed}");
        let not_added = wait_message(&name, Wait::NotAdded, rid, &about);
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
        let nid = NodeId::from(radicle::crypto::PublicKey::from([7; 32]));
        let carrier_name = "chrome-phone".to_owned();
        let who = Who {
            log: crate::log_who(&carrier_name, &nid),
            short: carrier_name.clone(),
        };
        let about = WaitAbout {
            node: Some(nid),
            ..WaitAbout::default()
        };
        let oid = Oid::from_str("6a7cb5ea8bf2b3f6e4dd16fc43e7bdbb4ec9a3fe").expect("an oid");
        let found = Found {
            carried: Carried {
                patch: oid.into(),
                entry: oid,
                revision: oid.into(),
                commit: oid,
                signer: nid,
                timestamp: 0,
                stamp: Some(rule::Stamp::Node(nid)),
                bad_stamp: None,
                is_set_aside: false,
            },
            merge_nodes: vec![nid],
            merged_revisions: BTreeSet::new(),
        };
        let named = |revision: usize, title: &str| {
            let about = carried::About {
                title: title.to_owned(),
                repo: Some("field-notes".to_owned()),
                revision: Some(revision),
                canonical_error: None,
                branch: "main".to_owned(),
                notes: Vec::new(),
                is_merge_published: false,
            };
            name(&about, Unit::AtLogin, rid, &who)
        };
        let waiting_name = named(1, "Add a --json flag to rad ls");
        let pushed_name = named(2, "Retry the fetch on timeout");
        let refused_name = named(3, "Bump the fetch timeout");
        let waiting = wait_outcome(Wait::MissingCommit, &waiting_name, rid, &about, None, None);
        let pushed = Outcome::pushed(&pushed_name);
        let refused = Outcome::settled(
            &Verdict::Refuse(Refusal::NotFastForward),
            &refused_name,
            rid,
            &found,
            &about,
        );

        let row = |patch: &str, outcome: &Outcome, next_try: Option<u64>| MergeStatus {
            rid: rid.to_string(),
            patch: patch.to_owned(),
            carrier: nid.to_string(),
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
            ..state::Status::default()
        };
        let carriers = [carrier_name.clone()];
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
                standing: &[],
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

    fn found_merge() -> Found {
        let oid = Oid::from_str("6a7cb5ea8bf2b3f6e4dd16fc43e7bdbb4ec9a3fe").expect("an oid");
        Found {
            carried: Carried {
                patch: oid.into(),
                entry: oid,
                revision: oid.into(),
                commit: oid,
                signer: nid(1),
                timestamp: 0,
                stamp: Some(rule::Stamp::Node(nid(2))),
                bad_stamp: None,
                is_set_aside: false,
            },
            merge_nodes: vec![nid(2), nid(3)],
            merged_revisions: BTreeSet::new(),
        }
    }

    #[test]
    fn a_merge_add_set_aside_is_no_second_node() {
        let mut config = Config::default();
        let found = found_merge();
        let nodes = |config: &Config| {
            context(
                rid(1),
                config,
                &found,
                &state::Waits::default(),
                &BTreeSet::new(),
            )
            .merge_nodes
        };
        assert_eq!(nodes(&config), vec![nid(2), nid(3)]);
        let other = Carried {
            stamp: Some(rule::Stamp::Node(nid(3))),
            ..found.carried.clone()
        };
        config.refused.push(other.key(rid(1)));
        assert_eq!(nodes(&config), vec![nid(2)]);
    }

    #[test]
    fn a_merge_with_no_time_in_the_past_starts_its_day_now() {
        let dir = tempfile::tempdir().expect("a temp dir");
        let (found, config) = (found_merge(), Config::default());
        let key = waiting_key(rid(1), &found.carried);
        let is_over = |file: &str| {
            std::fs::write(dir.path().join("status.json"), file).expect("written");
            let last = state::read_status(dir.path()).unwrap_or_default();
            context(rid(1), &config, &found, &last.waits, &last.known_authors)
                .is_second_node_wait_over
        };
        let file = |time: u64| {
            format!(r#"{{"updated":1,"isNodeRunning":true,"waitingSince":{{"{key}":{time}}}}}"#)
        };
        assert!(is_over(&file(state::now() - DAY)));
        assert!(!is_over(&file(state::now() + 9 * DAY)));
        assert!(!is_over("{\"waitingSince\":"));
    }

    /// If the day ran from when a merge is first found, one that reads as merged for a day,
    /// with no row in the status, would then be pushed at once.
    #[test]
    fn a_refusal_ends_the_day_and_any_other_wait_lets_it_run() {
        let found = found_merge();
        let name = pushed_name();
        let mut waits = state::Waits::default();
        let mut judged = |now: u64, verdict: &Verdict<Oid>| {
            let outcome = Outcome::settled(verdict, &name, rid(1), &found, &WaitAbout::default());
            keep_waiting(&mut waits, "merge", now, &outcome);
            waits.has_begun("merge").then(|| waits.began("merge", now))
        };
        let second_node = Verdict::Wait(Wait::SecondNode);
        assert_eq!(judged(1, &Verdict::Refuse(Refusal::Merged)), None);
        assert_eq!(judged(2, &Verdict::Wait(Wait::NotAdded)), None);
        assert_eq!(judged(3, &second_node), Some(3));
        assert_eq!(judged(4, &Verdict::Wait(Wait::PausedNode)), Some(3));
        assert_eq!(judged(5, &second_node), Some(3));
        assert_eq!(judged(6, &Verdict::Refuse(Refusal::Merged)), None);
        assert_eq!(judged(7, &second_node), Some(7));
        assert_eq!(judged(8, &Verdict::Refuse(Refusal::Archived)), None);
        assert!(!is_wake_due(9 + DAY, 9));
        assert!(is_wake_due(9 + DAY, 9 + DAY));
        assert!(is_wake_due(9 + DAY, 8), "the clock was set back");
    }
}

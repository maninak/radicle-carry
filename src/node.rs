//! What rad carry asks of the Radicle CLI's node: whether it runs, its seeding scope, a fetch.

use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use radicle::Profile;
use radicle::crypto::PublicKey;
use radicle::git::{Oid, raw};
use radicle::identity::RepoId;
use radicle::node::policy::{Scope as PolicyScope, SeedingPolicy};
use radicle::node::seed::Store as _;
use radicle::node::{
    Address, ConnectOptions, FetchResult, Handle as _, Node, NodeId, Session, State,
};
use radicle::storage::refs::SignedRefs;
use radicle::storage::{ReadRepository as _, ReadStorage as _};

use crate::config::Config;
use crate::error::{Context as _, Error};
use crate::probe::{Probe, Reply};
use crate::rule;
use crate::service::Unit;
use crate::view;

/// The line rad carry logs, and says, whenever it would write with the node stopped.
const NOT_RUNNING: &str = "Not writing: the Radicle CLI's node is not running";

/// `NOT_RUNNING` with the command that starts the node under `unit`.
pub fn not_running(unit: Unit) -> String {
    match unit {
        Unit::System => format!("{NOT_RUNNING} ({})", view::node_fix(unit)),
        Unit::Missing | Unit::AtLogin | Unit::TiedToNode | Unit::Manual => {
            format!("{NOT_RUNNING} (rad node start)")
        }
    }
}

/// How long one fetch before the push may take per node.
pub const FETCH_TIMEOUT: Duration = Duration::from_secs(15);

/// The node, if its control socket answers a status call.
pub fn running(profile: &Profile) -> Option<Node> {
    let node = Node::new(profile.home.socket_from_env());
    node.is_running().then_some(node)
}

/// How the node seeds a repo.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Seeding {
    Seeded(rule::Scope),
    NotSeeded,
}

/// The repo's seeding policy, the node's default applying when the repo has none, as the
/// node's own fetch reads it.
pub fn seeding(profile: &Profile, rid: &RepoId) -> Result<Seeding, Error> {
    let policy = profile
        .policies()
        .context("opening the policy database")?
        .seed_policy(rid)
        .context("reading the seeding policy")?;
    Ok(match policy.policy {
        SeedingPolicy::Allow {
            scope: PolicyScope::All,
        } => Seeding::Seeded(rule::Scope::All),
        SeedingPolicy::Allow {
            scope: PolicyScope::Followed,
        } => Seeding::Seeded(rule::Scope::Followed),
        SeedingPolicy::Block => Seeding::NotSeeded,
    })
}

/// What the fetch before the push reached.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Fetched {
    /// At least one seed answered, and so did each of your preferred seeds that seeds it.
    Reached,
    /// One of your preferred seeds that seeds it did not answer, whatever else did, so a
    /// report or a Merge sitting only there was not read. Each such seed, with why.
    Missed { seeds: Vec<(NodeId, String)> },
    /// No seed keeps it: the node knows none other than itself, connected or not, as for a
    /// repo `rad init` made that was never published, or each it knows refused it. `dropped`
    /// names the ones that refused, sorted, and is empty in the first case.
    Unpublished { dropped: Vec<NodeId> },
    /// No seed answered, and none of them is a preferred seed of it.
    NoNode {
        asked: usize,
        last_error: Option<String>,
    },
}

/// How one seed answered a fetch.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Answer {
    Fetched,
    /// It closed every fetch of the repo before sending anything, over a session that stayed
    /// up, for `REFUSAL_SETTLES`, which is what heartwood's node does for a repo it does not
    /// have or blocks. A report lives in the repo's refs, so a seed without the repo
    /// has none. One that keeps the repo but turns it away serves none, so waiting on it
    /// waits for good.
    Refused,
    /// It did not answer, with why, so it may have what this node has not read.
    Failed(String),
}

/// The reason heartwood 1.10.3 gives for a fetch whose seed closed the stream before sending
/// anything. Its responder worker (`radicle-node/src/worker.rs`, `is_authorized`) refuses a
/// blocked repo or one storage cannot open, `wire.rs` `worker_result` then only sends `Close`,
/// and the asking side reads that as `ConnectionReset` (`worker/channels.rs`) inside
/// `HandshakeError::Io` (`radicle-fetch/src/lib.rs`), every error above which is
/// transparent. A seed that goes down reports `peer disconnected` instead. Our own node's
/// disconnect also closes the stream this way, and the session check in `fetch` catches it
/// once the node has seen the disconnect. The same `Close` follows a responder that fails
/// before it writes, as when `git upload-pack` cannot start, which SECURITY.md accepts. A
/// reworded error in a later release matches nothing, so such a seed waits as one that did
/// not answer.
pub const REFUSED: &str = "an I/O error occurred during the fetch handshake (connection reset)";

/// How long a seed must turn away every fetch of a repo before it counts as not seeding it,
/// because a seed that keeps the repo also turns a fetch away while it cannot read its header
/// in time, open the repo or start `git`, and that passes within minutes.
const REFUSAL_SETTLES: Duration = Duration::from_secs(10 * 60);

/// The longest gap between two refusals of one window: twice rad carry's longest retry step of
/// 15 minutes, as a retry is armed once a whole sweep is done. Two refusals with no fetch
/// between them for longer start the window again, so a blip long ago and a blip now never add
/// up to a settled refusal.
const REFUSAL_GAP: Duration = Duration::from_secs(30 * 60);

/// What `status` and `log` say of a seed that turned the fetch away but does not count yet.
const TURNED_AWAY: &str =
    "it turned the fetch away, as a node does for a repository it no longer seeds";

/// What heartwood's reasons for a fetch that ran out of time have in common.
const TIMED_OUT: &str = "timed out";

/// What earlier asks of each seed gave, kept by a caller that asks again.
#[derive(Debug, Default)]
pub struct Refusals {
    /// When each seed began turning away every fetch of each repo and when it last did. Any other
    /// answer from that seed forgets it.
    turned_away: BTreeMap<(RepoId, NodeId), (Instant, Instant)>,
    /// The head of your signed refs that each seed showed a `Probe`, `None` where it has none.
    shown: BTreeMap<(RepoId, NodeId), Option<Oid>>,
    /// The last ask of each seed in which a `Probe` got no answer: in one repo, or in none as it
    /// could not reach the seed.
    unshown: BTreeMap<(Option<RepoId>, NodeId), (Instant, String)>,
    /// When a fetch of each repo from each seed last timed out, and why.
    timed_out: BTreeMap<(RepoId, NodeId), (Instant, String)>,
    /// When this pass over the repos began.
    pass: Option<Instant>,
    /// Why no `Probe` could be started in this pass.
    unstarted: Option<String>,
    /// How many streams of your node's events have ended, counted by the thread that reads them.
    ended: Arc<AtomicU64>,
    /// That count when the stream began in which the seeds showed what `shown` has.
    asked_in: u64,
}

impl Refusals {
    pub fn new(ended: Arc<AtomicU64>) -> Self {
        Self {
            ended,
            ..Self::default()
        }
    }

    /// Makes every seed show your signed refs again before the next write, as the home may have
    /// been replaced while the node was stopped. `ended` is how many streams ended before this one.
    pub fn forget_shown(&mut self, ended: u64) {
        self.shown.clear();
        self.unshown.clear();
        self.asked_in = ended;
    }

    /// Notes that the seed `nid` let a fetch of `rid` time out, with why.
    pub fn time_out(&mut self, rid: RepoId, nid: NodeId, why: &str) {
        self.timed_out
            .insert((rid, nid), (Instant::now(), why.to_owned()));
    }

    /// Refuses once the stream that the seeds were asked in has ended. A pass over the repos can
    /// take minutes, and the node can stop and start within it.
    fn refuse_ended(&self) -> Result<(), Error> {
        if self.ended.load(Ordering::SeqCst) == self.asked_in {
            return Ok(());
        }
        Err(Error::wait(
            "the Radicle CLI's node stopped or restarted, so rad carry asks your seeds again first",
        ))
    }

    /// Asks every seed again that gave no answer in the last pass over the repos.
    pub fn begin_pass(&mut self) {
        self.pass = Some(Instant::now());
        self.unstarted = None;
    }

    /// Why the seed `nid` is not asked again in this pass: it let a fetch time out, which takes
    /// `FETCH_TIMEOUT` in each repo.
    fn silence(&self, nid: NodeId) -> Option<String> {
        self.timed_out
            .iter()
            .filter(|((_, seed), _)| *seed == nid)
            .find(|(_, (at, _))| self.pass.is_none_or(|began| *at >= began))
            .map(|(_, (_, why))| why.clone())
    }

    /// When a seed last let a fetch of `rid` time out, if its last one did. A pass takes repos in this
    /// order, so that one a seed is always slow with does not keep the others from being asked.
    pub fn slow_at(&self, rid: RepoId) -> Option<Instant> {
        self.timed_out
            .iter()
            .filter(|((repo, _), _)| *repo == rid)
            .map(|(_, (at, _))| *at)
            .max()
    }
}

/// How long a seed that gave a `Probe` no answer is not asked again, as each try delays every
/// other repo and leaves one more node in the seed's database.
const UNSHOWN_PAUSE: Duration = Duration::from_secs(5 * 60);

/// The refusal window after a refusal at `now`, from the one `seen` before: kept when the last
/// refusal was at most `REFUSAL_GAP` ago, else started again.
fn refusal_window(seen: Option<(Instant, Instant)>, now: Instant) -> (Instant, Instant) {
    match seen {
        Some((first, last)) if now.saturating_duration_since(last) <= REFUSAL_GAP => (first, now),
        _ => (now, now),
    }
}

/// Fetches `rid` from every connected node that seeds it, as `rad sync --fetch` does from the
/// connected ones, and from each of your preferred seeds the node knows seeds it, connected or
/// not, since a report may sit only there.
pub fn fetch(
    node: &mut Node,
    profile: &Profile,
    rid: RepoId,
    refusals: &mut Refusals,
) -> Result<Fetched, Error> {
    let seeds = node
        .seeds_for(rid, [*profile.id()])
        .context("asking the node for seeds")?;
    if !seeds.iter().any(|seed| seed.nid != *profile.id()) {
        return Ok(Fetched::Unpublished {
            dropped: Vec::new(),
        });
    }
    let preferred = preferred(profile);
    let known: Vec<NodeId> = seeds
        .iter()
        .map(|seed| seed.nid)
        .filter(|nid| nid != profile.id())
        .collect();
    let asked: BTreeSet<NodeId> = seeds
        .connected()
        .map(|seed| seed.nid)
        .filter(|nid| nid != profile.id())
        .chain(known.iter().copied().filter(|nid| preferred.contains(nid)))
        .collect();
    let answers = ask(node, rid, &asked, refusals)?;
    Ok(fetched(&preferred, &known, &answers))
}

/// Fetches `rid` from each of `asked`, one after the other.
fn ask(
    node: &mut Node,
    rid: RepoId,
    asked: &BTreeSet<NodeId>,
    refusals: &mut Refusals,
) -> Result<BTreeMap<NodeId, Answer>, Error> {
    const READING: &str = "asking the node for its sessions";
    let before = node.sessions().context(READING)?;
    let mut replies = BTreeMap::new();
    let mut unasked = BTreeMap::new();
    for nid in asked {
        if let Some(why) = refusals.silence(*nid) {
            unasked.insert(*nid, Answer::Failed(crate::state::printable(&why)));
            continue;
        }
        let reply = match node.fetch(rid, *nid, FETCH_TIMEOUT, None) {
            Ok(FetchResult::Success { .. }) => Ok(()),
            Ok(FetchResult::Failed { reason }) => Err(reason),
            Err(err) => Err(err.to_string()),
        };
        if let Err(why) = &reply
            && why.contains(TIMED_OUT)
        {
            refusals.time_out(rid, *nid, why);
        } else {
            refusals.timed_out.remove(&(rid, *nid));
        }
        replies.insert(*nid, reply);
    }
    // Our own node closes a fetch's stream the same way when it drops the session, so a
    // refusal counts only over the session that was up before the fetch and still is
    let after = if replies
        .values()
        .any(|r| r.as_ref().err().is_some_and(|w| w == REFUSED))
    {
        Some(node.sessions().context(READING)?)
    } else {
        None
    };
    let now = Instant::now();
    Ok(replies
        .into_iter()
        .map(|(nid, reply)| {
            let same_session = after.as_ref().is_some_and(|after| {
                session(&before, &nid).is_some_and(|began| session(after, &nid) == Some(began))
            });
            let refusing_for = if same_session && reply.as_ref().err().is_some_and(|w| w == REFUSED)
            {
                let (first, last) =
                    refusal_window(refusals.turned_away.get(&(rid, nid)).copied(), now);
                refusals.turned_away.insert((rid, nid), (first, last));
                Some(now.saturating_duration_since(first))
            } else {
                refusals.turned_away.remove(&(rid, nid));
                None
            };
            (nid, answer(reply, refusing_for))
        })
        .chain(unasked)
        .collect())
}

/// When the node's session with `nid` began, if it is connected now.
fn session(sessions: &[Session], nid: &NodeId) -> Option<impl PartialEq + use<>> {
    sessions
        .iter()
        .find(|session| session.nid == *nid)
        .and_then(|session| match session.state {
            State::Connected { since, .. } => Some(since),
            _ => None,
        })
}

/// One seed's answer, from what its fetch returned and, when it turned the fetch away over a
/// session that lasted from before the fetch until after it, how long it has turned away every
/// fetch of the repo.
fn answer(reply: Result<(), String>, refusing_for: Option<Duration>) -> Answer {
    match (reply, refusing_for) {
        (Ok(()), _) => Answer::Fetched,
        (Err(_), Some(time)) if time >= REFUSAL_SETTLES => Answer::Refused,
        (Err(_), Some(_)) => Answer::Failed(TURNED_AWAY.to_owned()),
        (Err(why), None) => Answer::Failed(crate::state::printable(&why)),
    }
}

/// What a fetch reached, from each seed's answer. A preferred seed of the repo that did not
/// answer makes it `Missed` whatever else answered, which every caller must then wait on. A
/// seed that refused it counts as not seeding it.
pub fn fetched(
    preferred: &BTreeSet<NodeId>,
    known: &[NodeId],
    answers: &BTreeMap<NodeId, Answer>,
) -> Fetched {
    let seeds = missed(preferred, known, answers);
    if !seeds.is_empty() {
        return Fetched::Missed { seeds };
    }
    if answers.values().any(|answer| *answer == Answer::Fetched) {
        return Fetched::Reached;
    }
    if known
        .iter()
        .all(|nid| answers.get(nid) == Some(&Answer::Refused))
    {
        let mut dropped = known.to_vec();
        dropped.sort();
        dropped.dedup();
        return Fetched::Unpublished { dropped };
    }
    Fetched::NoNode {
        asked: answers.len(),
        last_error: answers
            .iter()
            .filter_map(|(nid, answer)| match answer {
                Answer::Failed(why) => Some(format!("{nid}: {why}")),
                Answer::Refused => Some(format!(
                    "{nid}: it turns every fetch away, as a node does for a repository it no longer seeds"
                )),
                Answer::Fetched => None,
            })
            .next_back(),
    }
}

/// The page that says what to do about newer signed refs elsewhere, or about a seed that does
/// not answer, by full URL, as a user who installed from a package has no README.
pub const RESTORED: &str =
    "https://github.com/maninak/radicle-carry/blob/master/docs/after-a-restore.md";

/// Why a report waits in a repo only this computer has, as a private one can be. See
/// `is_quiet` in `src/main.rs` for when it needs the user.
pub const NO_OTHER_NODE: &str = "no other node is known to have this repository yet, so the report waits until one does. If a seed of yours has it, check that the seed is running";

/// What rad carry is about to sign in a repo.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Signing {
    /// A merge or a copy.
    Work,
    /// A final report, which also needs a node that has the repo to answer.
    Report,
}

/// Whether what a node says of your signed refs counts. One you reported or blocked never does,
/// or a stolen node could keep its own report from going out. One you added does, as it can be
/// the only seed that has your newer work.
fn is_counted(standing: rule::Standing, is_blocked: bool) -> bool {
    !is_blocked && standing != rule::Standing::Reported
}

/// Those of `nids` that count, as `is_counted` says, without this node, whose own row says
/// nothing its storage does not.
fn counted(
    profile: &Profile,
    config: &Config,
    nids: impl IntoIterator<Item = NodeId>,
) -> Result<BTreeSet<NodeId>, Error> {
    let policies = profile
        .policies()
        .context("opening the node's follow policies")?;
    let mut counted = BTreeSet::new();
    for nid in nids {
        let is_blocked = policies
            .is_blocked(&nid)
            .context("reading the node's follow policies")?;
        if nid != *profile.id() && is_counted(config.standing(&nid), is_blocked) {
            counted.insert(nid);
        }
    }
    Ok(counted)
}

/// The seeds your config names. Only these count for a push, as anyone can announce refs of
/// yours that never existed, and what a seed says ends when you take it out of the config.
fn configured(profile: &Profile) -> BTreeSet<NodeId> {
    addresses(profile).into_keys().collect()
}

/// Whether your config names no seed, so a push or a copy has none to ask for newer work of yours.
pub fn names_no_seed(profile: &Profile) -> bool {
    configured(profile).is_empty()
}

/// Each seed your config names, with every address it gives, as one may be a Tor address.
fn addresses(profile: &Profile) -> BTreeMap<NodeId, Vec<Address>> {
    let config = &profile.config;
    let mut addresses: BTreeMap<NodeId, Vec<Address>> = BTreeMap::new();
    for peer in config.preferred_seeds.iter().chain(&config.node.connect) {
        let (nid, address) = peer.clone().into();
        addresses.entry(nid).or_default().push(address);
    }
    addresses
}

/// Refuses to sign a merge or a copy in `rid` until each seed in your config that is known to have
/// the repo has answered a fetch of it, and as `refuse_unshown` and `refuse_fork` do. The fetch can
/// bring a report or a change the write must heed, so ask before anything is read for the
/// write, and before `carry/lock` is taken, as a silent seed takes `FETCH_TIMEOUT`.
pub fn ask_seeds(
    profile: &Profile,
    config: &Config,
    rid: RepoId,
    refusals: &mut Refusals,
) -> Result<(), Error> {
    refuse(profile, config, rid, Signing::Work, Some(refusals))
}

/// Refuses to sign a merge or a copy in `rid` while one of your seeds announces signed refs of
/// yours that yours here do not build on, as after a restored backup or with a second Radicle
/// CLI's node running as you. It fetches nothing, see `ask_seeds`. A pass is not proof. A node
/// keeps and relays only the last announcement of a repo from each node, which may name another
/// namespace than yours, and heartwood ignores what a seed has in your own namespace when it
/// fetches a repo it has. So call it right before each write, with the `refusals` of the ask,
/// as the home can have changed since.
pub fn refuse_fork(
    profile: &Profile,
    config: &Config,
    rid: RepoId,
    refusals: &Refusals,
) -> Result<(), Error> {
    refusals.refuse_ended()?;
    let seeds = counted(profile, config, configured(profile))?;
    refuse_behind(profile, rid, &seeds)?;
    refuse_shown(profile, rid, &seeds, refusals)
}

/// Refuses to publish a report in `rid` as `ask_seeds` does a push, and until at least one node
/// that has the repo answered. Where none of your seeds is known to have it, what every connected
/// node says counts too. Without `refusals`, as for `status`, nothing is fetched, so it always
/// says what the report waits for.
pub fn refuse_report(
    profile: &Profile,
    config: &Config,
    rid: RepoId,
    refusals: Option<&mut Refusals>,
) -> Result<(), Error> {
    refuse(profile, config, rid, Signing::Report, refusals)
}

fn refuse(
    profile: &Profile,
    config: &Config,
    rid: RepoId,
    signing: Signing,
    mut refusals: Option<&mut Refusals>,
) -> Result<(), Error> {
    if let Some(refusals) = refusals.as_deref() {
        refusals.refuse_ended()?;
    }
    let mut node = Node::new(profile.home.socket_from_env());
    let seeds = node
        .seeds_for(rid, [*profile.id()])
        .context("asking the node for seeds")?;
    let mut compared = counted(profile, config, configured(profile))?;
    let sources = counted(profile, config, seeds.iter().map(|seed| seed.nid))?;
    if signing == Signing::Report && sources.is_empty() {
        return Err(Error::refusal(NO_OTHER_NODE));
    }
    let awaited: BTreeSet<NodeId> = compared.intersection(&sources).copied().collect();
    let names_seed = !compared.is_empty();
    let connected: BTreeSet<NodeId> = sources
        .iter()
        .filter(|nid| seeds.is_connected(nid))
        .copied()
        .collect();
    if signing == Signing::Report && awaited.is_empty() {
        compared.extend(&connected);
    }
    // Before the fetch too, so that a repo that is behind is not fetched on every try
    refuse_behind(profile, rid, &compared)?;
    if let Some(refusals) = refusals.as_deref() {
        refuse_shown(profile, rid, &compared, refusals)?;
    }
    let answers = match refusals.as_deref_mut() {
        // Nothing is fetched while a seed to wait for is not connected, as it cannot answer
        Some(refusals) if awaited.is_subset(&connected) => {
            let others = match signing {
                Signing::Work => BTreeSet::new(),
                Signing::Report => connected.difference(&awaited).copied().collect(),
            };
            let answers = ask_enough(&awaited, &others, |asked| {
                ask(&mut node, rid, asked, refusals)
            })?;
            refuse_behind(profile, rid, &compared)?;
            answers
        }
        _ => awaited
            .difference(&connected)
            .map(|nid| (*nid, Answer::Failed("not connected".to_owned())))
            .collect(),
    };
    match refusals {
        // Nothing was asked, so only a seed that is not connected can be named
        None if answers.is_empty() && names_seed => Err(Error::wait(UNASKED)),
        None => unanswered(signing, &awaited, &answers).map_or(Ok(()), |why| Err(Error::wait(why))),
        Some(refusals) => match unanswered(signing, &awaited, &answers) {
            Some(why) => Err(Error::wait(why)),
            None => refuse_unshown(
                &mut node, profile, config, rid, &sources, &answers, refusals,
            ),
        },
    }
}

/// Whether the identity in storage says `rid` is public.
fn is_public(profile: &Profile, rid: RepoId) -> Result<bool, Error> {
    Ok(profile
        .storage
        .repository(rid)
        .context("opening the repo")?
        .identity_doc()
        .context("reading the repo's identity")?
        .is_public())
}

/// Refuses until the seeds in your config have shown a `Probe` which signed refs of yours they have
/// in `rid`, once while this runs, and while yours here do not build on them. This is what tells a
/// home restored from a backup, as nothing in the home can. Each preferred seed is waited for. A
/// `node.connect` peer is only while it is known to have the repo, as one that is often off would
/// delay repos it never had, and is asked anyway where it is up. A private repo is not
/// asked about, as a seed only shows it to a node on its allow list, and its id must not reach
/// other seeds. `answers` are those of the fetch your own node just made.
fn refuse_unshown(
    node: &mut Node,
    profile: &Profile,
    config: &Config,
    rid: RepoId,
    sources: &BTreeSet<NodeId>,
    answers: &BTreeMap<NodeId, Answer>,
    refusals: &mut Refusals,
) -> Result<(), Error> {
    if !is_public(profile, rid)? {
        return Ok(());
    }
    let seeds = counted(profile, config, configured(profile))?;
    let preferred = preferred(profile);
    let sessions = node
        .sessions()
        .context("asking the node for its sessions")?;
    // The rest are asked too, so that newer work at one shows while another is down, and so that the
    // time each turns the fetch away counts from now
    let mut waits = None;
    for (nid, addresses) in addresses(profile) {
        let is_awaited = preferred.contains(&nid) || sources.contains(&nid);
        if !seeds.contains(&nid) || refusals.shown.contains_key(&(rid, nid)) {
            continue;
        }
        let paused = |asked| {
            refusals
                .unshown
                .get(&(asked, nid))
                .filter(|(at, _)| at.elapsed() < UNSHOWN_PAUSE)
                .map(|(_, why)| why.clone())
        };
        if let Some(why) = paused(Some(rid)) {
            waits.get_or_insert(why);
            continue;
        }
        if let Some(why) = refusals.silence(nid) {
            waits.get_or_insert_with(|| waiting(&nid, &why));
            continue;
        }
        let mut reached = None;
        let reply = match paused(None) {
            Some(why) => Reply::Unreached(why),
            None => {
                let mut reply = Reply::Unreached("it has no address".to_owned());
                for address in addresses {
                    reply = shown(profile, rid, nid, &address, refusals)?;
                    if !matches!(reply, Reply::Unreached(_)) {
                        reached = Some(address);
                        break;
                    }
                }
                if let Reply::Unreached(why) = &reply {
                    refusals
                        .unshown
                        .insert((None, nid), (Instant::now(), why.clone()));
                }
                reply
            }
        };
        // Your own node can be connected to one that a `Probe` cannot dial, as when it dialled you
        let is_up = reached.is_some() || session(&sessions, &nid).is_some();
        let why = match reply {
            Reply::Head(head) => {
                refusals.shown.insert((rid, nid), head);
                // After each, so that the next seed is not shown what this one has
                refuse_shown(profile, rid, &seeds, refusals)?;
                continue;
            }
            Reply::Unreached(why) if !is_up => {
                if is_awaited {
                    waits.get_or_insert(awaiting(&nid.to_string(), Some(&why)));
                }
                continue;
            }
            Reply::TurnedAway | Reply::Unreached(_) => {
                let own = own_answer(node, rid, nid, reached, answers, refusals)?;
                if lacks(&own, is_awaited) {
                    refusals.shown.insert((rid, nid), None);
                    continue;
                }
                match (own, reply) {
                    (Answer::Failed(why), _) => waiting(&nid, &why),
                    (_, Reply::Unreached(why)) => awaiting(&nid.to_string(), Some(&why)),
                    _ => format!(
                        "seed {nid} shows this repository to the Radicle CLI's node only, as if it were private there, so rad carry cannot tell whether it has newer work of yours. See {RESTORED}"
                    ),
                }
            }
            Reply::Failed(why) => {
                if why.contains(TIMED_OUT) {
                    refusals.time_out(rid, nid, &why);
                }
                waiting(&nid, &why)
            }
        };
        waits.get_or_insert_with(|| why.clone());
        refusals
            .unshown
            .insert((Some(rid), nid), (Instant::now(), why));
    }
    waits.map_or(Ok(()), |why| Err(Error::wait(why)))
}

/// What the seed `nid`, reached at `address`, shows a `Probe` of your signed refs in `rid`.
fn shown(
    profile: &Profile,
    rid: RepoId,
    nid: NodeId,
    address: &Address,
    refusals: &mut Refusals,
) -> Result<Reply, Error> {
    let repo = profile
        .storage
        .repository(rid)
        .context("opening the repo")?;
    // heartwood replaces refs of yours that do not load unchecked, as after an older `rad` signed on
    // newer ones, so an ask with those in place would tell nothing
    let is_yours_sound = matches!(SignedRefs::load(*profile.id(), &repo), Ok(Some(_)));
    if is_yours_sound
        && let Some(reply) = started(profile, refusals)?.ask(&repo, nid, address.clone(), false)?
    {
        return Ok(reply);
    }
    let reply = started(profile, refusals)?.ask(&repo, nid, address.clone(), true)?;
    Ok(reply.unwrap_or_else(|| Reply::Failed("it gave no answer".to_owned())))
}

/// A running `Probe`. One that could not start is not tried again in the same pass, as that can
/// take 20 s in each repo.
fn started(profile: &Profile, refusals: &mut Refusals) -> Result<Probe, Error> {
    if let Some(why) = &refusals.unstarted {
        return Err(Error::refusal(why.clone()));
    }
    Probe::start(profile).inspect_err(|err| refusals.unstarted = Some(err.to_string()))
}

/// Refuses while yours in `rid` do not build on a head that one of `seeds` showed.
fn refuse_shown(
    profile: &Profile,
    rid: RepoId,
    seeds: &BTreeSet<NodeId>,
    refusals: &Refusals,
) -> Result<(), Error> {
    let shown: Vec<(NodeId, Oid)> = refusals
        .shown
        .iter()
        .filter(|((repo, nid), _)| *repo == rid && seeds.contains(nid))
        .filter_map(|((_, nid), head)| head.map(|head| (*nid, head)))
        .collect();
    let repo = profile
        .storage
        .repository(rid)
        .context("opening the repo")?;
    match ahead(&repo.backend, profile.id(), &shown)? {
        Some(seed) => Err(Error::refusal(behind(seed))),
        None => Ok(()),
    }
}

/// What the seed `nid`, which turned a `Probe` away, answers your own node, connected at `reached`
/// if it is not yet.
fn own_answer(
    node: &mut Node,
    rid: RepoId,
    nid: NodeId,
    reached: Option<Address>,
    answers: &BTreeMap<NodeId, Answer>,
    refusals: &mut Refusals,
) -> Result<Answer, Error> {
    if let Some(answer) = answers.get(&nid) {
        return Ok(answer.clone());
    }
    let sessions = node
        .sessions()
        .context("asking the node for its sessions")?;
    if session(&sessions, &nid).is_none()
        && let Some(address) = reached
    {
        let options = ConnectOptions {
            persistent: false,
            timeout: FETCH_TIMEOUT,
        };
        // One that fails leaves no session, so the fetch below fails too
        let _ = node.connect(nid, address, options);
    }
    let mut answers = ask(node, rid, &[nid].into(), refusals)?;
    Ok(answers
        .remove(&nid)
        .unwrap_or_else(|| Answer::Failed("not asked".to_owned())))
}

/// Whether a seed that turned a `Probe` away has none of the repo, from what it answered your `own`
/// node. A repo made private since a backup is shown only to a key on its allow list, and a seed
/// with many repos does not list them all, so one to wait for must have turned your node away for
/// `REFUSAL_SETTLES`.
fn lacks(own: &Answer, is_awaited: bool) -> bool {
    match own {
        Answer::Refused => true,
        Answer::Failed(why) => !is_awaited && why == TURNED_AWAY,
        Answer::Fetched => false,
    }
}

/// What `status` says a report waits for, as it asks no seed itself.
const UNASKED: &str = "it waits until each of your seeds has answered and none has newer work of yours. `rad carry log` says which it waits for";

/// Whether a fetch failed as the seed was down or silent, from heartwood's reason. A reworded reason
/// only reads as a failed fetch.
fn is_silence(why: &str) -> bool {
    // `REFUSED` comes here only where the session ended too
    [TIMED_OUT, "not connected", "disconnected", REFUSED]
        .iter()
        .any(|part| why.contains(part))
}

/// What a write says while the seed `nid` did not answer its fetch for the reason `why`. One that is
/// down or silent may answer later. One that turned the fetch away stops counting in time, and any
/// other failure stays until something changes at the seed or here.
fn waiting(nid: &NodeId, why: &str) -> String {
    if why == TURNED_AWAY {
        return format!(
            "seed {nid} says it does not have this repository. Keep rad carry running, as it writes here once the seed has said so for 10 to 20 minutes"
        );
    }
    if is_silence(why) {
        return awaiting(&nid.to_string(), Some(why));
    }
    format!(
        "a fetch from {nid} failed ({why}), so nothing is written here until one works. See {RESTORED}"
    )
}

/// What a write says while it waits for `seeds`, with `why` the last ask failed where known.
fn awaiting(seeds: &str, why: Option<&str>) -> String {
    let why = why.map(|why| format!(" ({why})")).unwrap_or_default();
    format!(
        "waiting for an answer from {seeds}{why}, which may have newer work of yours. If it is gone for good, see {RESTORED}"
    )
}

fn behind(seed: NodeId) -> String {
    format!(
        "seed {seed} has newer work of yours than this computer, so nothing is written here yet. This happens after restoring a backup, when two computers run a node with the same private key, or when a stolen node has your Radicle CLI's private key. See {RESTORED}"
    )
}

/// Asks each of `awaited`, then `others`, one at a time until one node has fetched. It stops at the
/// first awaited one that is silent, as the write waits whatever the rest say and each silent one
/// takes `FETCH_TIMEOUT`. One that turns the fetch away does so at once, and the rest are asked
/// after it, so that the time each has done so counts from now.
fn ask_enough(
    awaited: &BTreeSet<NodeId>,
    others: &BTreeSet<NodeId>,
    mut ask: impl FnMut(&BTreeSet<NodeId>) -> Result<BTreeMap<NodeId, Answer>, Error>,
) -> Result<BTreeMap<NodeId, Answer>, Error> {
    let mut answers = BTreeMap::new();
    for nid in awaited {
        answers.extend(ask(&[*nid].into())?);
        if let Some(Answer::Failed(why)) = answers.get(nid)
            && why != TURNED_AWAY
        {
            return Ok(answers);
        }
    }
    if !silent(awaited, &answers).is_empty() {
        return Ok(answers);
    }
    for nid in others {
        if has_fetched(&answers) {
            break;
        }
        answers.extend(ask(&[*nid].into())?);
    }
    Ok(answers)
}

fn has_fetched(answers: &BTreeMap<NodeId, Answer>) -> bool {
    answers.values().any(|answer| *answer == Answer::Fetched)
}

/// Those of `awaited` that failed to answer or, where none did, those not asked. A seed that turned
/// the fetch away for long enough to count as not having the repo has answered.
fn silent(awaited: &BTreeSet<NodeId>, answers: &BTreeMap<NodeId, Answer>) -> Vec<NodeId> {
    let (failed, unasked): (Vec<NodeId>, Vec<NodeId>) = awaited
        .iter()
        .filter(|nid| !matches!(answers.get(*nid), Some(Answer::Fetched | Answer::Refused)))
        .partition(|nid| answers.contains_key(*nid));
    if failed.is_empty() { unasked } else { failed }
}

/// Why `signing` still waits for an answer, if it does. A seed that refused has answered for
/// itself only, so a report still needs a node that has the repo.
fn unanswered(
    signing: Signing,
    awaited: &BTreeSet<NodeId>,
    answers: &BTreeMap<NodeId, Answer>,
) -> Option<String> {
    let silent = silent(awaited, answers);
    let failed = silent.iter().find_map(|nid| match answers.get(nid) {
        Some(Answer::Failed(why)) if !is_silence(why) || silent.len() == 1 => {
            Some(waiting(nid, why))
        }
        _ => None,
    });
    if failed.is_some() {
        return failed;
    }
    if !silent.is_empty() {
        let silent: Vec<String> = silent.iter().map(ToString::to_string).collect();
        return Some(awaiting(&silent.join(" and "), None));
    }
    (signing == Signing::Report && !has_fetched(answers)).then(|| "no node that has this repository answered. If your config names no seed, add one you use to preferredSeeds, then restart the Radicle CLI's node".to_owned())
}

/// Which nodes can say that your work in `rid` got out, as `telling` picks them, whether they are
/// your seeds, and the heads of your signed refs there that each last announced.
fn tellers(
    profile: &Profile,
    config: &Config,
    rid: RepoId,
) -> Result<(bool, Vec<raw::Oid>), Error> {
    const READING: &str = "reading which of your signed refs each node has";
    let database = profile.database().context("opening the node's database")?;
    let rows = database
        .seeds_for(&rid)
        .context(READING)?
        .collect::<Result<Vec<_>, _>>()
        .context(READING)?;
    let routed = radicle::node::routing::Store::get(&database, &rid).context(READING)?;
    let configured = configured(profile);
    let telling = telling(
        &configured,
        counted(profile, config, routed)?,
        counted(profile, config, rows.iter().map(|row| row.nid))?,
        is_public(profile, rid)?,
    );
    let heads = rows
        .into_iter()
        .filter(|row| telling.contains(&row.nid))
        .map(|row| raw::Oid::from(row.synced_at.oid))
        .collect();
    Ok((!telling.is_disjoint(&configured), heads))
}

/// Who is not known to have your work in any of `rids`, as a message names them. Only your seeds
/// are asked where one has the repo, so another node may have the work there.
pub fn takers(
    profile: &Profile,
    config: &Config,
    rids: impl IntoIterator<Item = RepoId>,
) -> &'static str {
    let is_seeds = |rid| tellers(profile, config, rid).map_or(true, |(is_seeds, _)| is_seeds);
    if rids.into_iter().any(is_seeds) {
        "none of your seeds"
    } else {
        "no other node"
    }
}

/// Which nodes can say that your work in a repo got out: those of `configured` that have it or, with
/// none, all that `announced` your refs there. A seed that dropped the repo leaves the routing
/// table, so it is not in `routed`, but it keeps its row. A private repo is in no inventory, so
/// there the table drops a seed that still has it, and the row counts too.
fn telling(
    configured: &BTreeSet<NodeId>,
    mut routed: BTreeSet<NodeId>,
    announced: BTreeSet<NodeId>,
    is_public: bool,
) -> BTreeSet<NodeId> {
    if !is_public {
        routed.extend(&announced);
    }
    let yours: BTreeSet<NodeId> = configured.intersection(&routed).copied().collect();
    if yours.is_empty() { announced } else { yours }
}

/// Whether a node that `tellers` asks has your signed refs in `rid` as they were at `head`, or
/// newer ones. It knows what the node announced, so a seed that took them while this node was
/// away can read as not having them until your next change there.
pub fn is_taken(profile: &Profile, config: &Config, rid: RepoId, head: Oid) -> Result<bool, Error> {
    let (_, heads) = tellers(profile, config, rid)?;
    let repo = profile
        .storage
        .repository(rid)
        .context("opening the repo")?;
    builds_on(&repo.backend, &heads, raw::Oid::from(head))
}

/// Whether one of `heads` is `head` or built on it. One `repo` lacks cannot be told, so it is not.
fn builds_on(repo: &raw::Repository, heads: &[raw::Oid], head: raw::Oid) -> Result<bool, Error> {
    for taken in heads {
        if *taken == head {
            return Ok(true);
        }
        // Looked up first, as the walk gives a missing commit no error code of its own
        match repo.find_commit(*taken) {
            Ok(_) => {}
            Err(err) if err.code() == raw::ErrorCode::NotFound => continue,
            Err(err) => return Err(err).context("reading your signed refs"),
        }
        if repo
            .graph_descendant_of(*taken, head)
            .context("walking your signed refs")?
        {
            return Ok(true);
        }
    }
    Ok(false)
}

/// Whether a node that `tellers` asks has your final report of `reported` in `rid`, told by the
/// refs it announced, so work of yours it has not taken since does not count against the report.
pub fn is_report_taken(
    profile: &Profile,
    config: &Config,
    rid: RepoId,
    reported: &NodeId,
) -> Result<bool, Error> {
    let (_, heads) = tellers(profile, config, rid)?;
    let repo = profile
        .storage
        .repository(rid)
        .context("opening the repo")?;
    let name = format!("{}{}", crate::report::PREFIX, reported.to_human());
    for head in heads {
        if names_ref(&repo.backend, head, &name)? {
            return Ok(true);
        }
    }
    Ok(false)
}

/// Whether the signed refs at `head` name the ref `name`. A `head` that `repo` lacks cannot be
/// told, so it does not.
fn names_ref(repo: &raw::Repository, head: raw::Oid, name: &str) -> Result<bool, Error> {
    const READING: &str = "reading your signed refs";
    let commit = match repo.find_commit(head) {
        Ok(commit) => commit,
        Err(err) if err.code() == raw::ErrorCode::NotFound => return Ok(false),
        Err(err) => return Err(err).context(READING),
    };
    let tree = commit.tree().context(READING)?;
    let entry = tree.get_path(Path::new("refs")).context(READING)?;
    let blob = repo.find_blob(entry.id()).context(READING)?;
    Ok(String::from_utf8_lossy(blob.content()).lines().any(|line| {
        line.split_once(' ')
            .is_some_and(|(_, listed)| listed == name)
    }))
}

/// Refuses while one of `seeds` announces signed refs of yours that yours in `rid` do not build
/// on. Signing over them forks your history for good, and seeds then refuse it. heartwood never
/// fetches a node's own refs into a repo it has, so no fetch catches up.
fn refuse_behind(profile: &Profile, rid: RepoId, seeds: &BTreeSet<NodeId>) -> Result<(), Error> {
    const READING: &str = "reading which of your signed refs each node has";
    let database = profile.database().context("opening the node's database")?;
    let mut announced = Vec::new();
    for row in database.seeds_for(&rid).context(READING)? {
        let row = row.context(READING)?;
        if seeds.contains(&row.nid) {
            announced.push((row.nid, row.synced_at.oid));
        }
    }
    let repo = profile
        .storage
        .repository(rid)
        .context("opening the repo")?;
    let Some(seed) = ahead(&repo.backend, profile.id(), &announced)? else {
        return Ok(());
    };
    Err(Error::refusal(behind(seed)))
}

/// The first of `announced`, each a node and the head of the user's signed refs it announced,
/// whose head the user's signed refs in `repo` do not build on. One they do build on is only
/// behind. A head `repo` lacks cannot be one they build on.
fn ahead(
    repo: &raw::Repository,
    user: &PublicKey,
    announced: &[(NodeId, Oid)],
) -> Result<Option<NodeId>, Error> {
    let own = match repo.refname_to_id(&format!("refs/namespaces/{user}/refs/rad/sigrefs")) {
        Ok(own) => Some(own),
        Err(err) if err.code() == raw::ErrorCode::NotFound => None,
        Err(err) => return Err(err).context("reading your signed refs"),
    };
    for (nid, head) in announced {
        let head = raw::Oid::from(*head);
        let is_built_on = match (own, repo.find_commit(head)) {
            (None, _) => false,
            (Some(own), Ok(_)) => {
                own == head
                    || repo
                        .graph_descendant_of(own, head)
                        .context("walking your signed refs")?
            }
            (Some(_), Err(err)) if err.code() == raw::ErrorCode::NotFound => false,
            (Some(_), Err(err)) => return Err(err).context("reading your signed refs"),
        };
        if !is_built_on {
            return Ok(Some(*nid));
        }
    }
    Ok(None)
}

/// The Node IDs of your preferred seeds, as `rad` reads them from the profile's config.
fn preferred(profile: &Profile) -> BTreeSet<NodeId> {
    profile
        .config
        .preferred_seeds
        .iter()
        .map(|seed| <(NodeId, radicle::node::Address)>::from(seed.clone()).0)
        .collect()
}

/// Each seed in `preferred` that `known` lists as seeding the repo and that did not answer in
/// `answers`, with why, sorted. One no fetch was asked of counts as not answering, and one
/// that refused the repo as answering.
fn missed(
    preferred: &BTreeSet<NodeId>,
    known: &[NodeId],
    answers: &BTreeMap<NodeId, Answer>,
) -> Vec<(NodeId, String)> {
    let mut missed: Vec<(NodeId, String)> = known
        .iter()
        .filter(|nid| preferred.contains(*nid))
        .filter_map(|nid| match answers.get(nid) {
            Some(Answer::Fetched | Answer::Refused) => None,
            Some(Answer::Failed(why)) => Some((*nid, why.clone())),
            None => Some((*nid, "it was not asked".to_owned())),
        })
        .collect();
    missed.sort();
    missed.dedup();
    missed
}

#[cfg(test)]
mod tests {
    use super::*;

    fn nid(byte: u8) -> NodeId {
        NodeId::from(radicle::crypto::PublicKey::from([byte; 32]))
    }

    fn failed(why: &str) -> Answer {
        Answer::Failed(why.to_owned())
    }

    /// Signing over signed refs only a seed has forks the user's history for good, while a seed
    /// that is only behind must not stop a push.
    #[test]
    fn a_seed_with_signed_refs_yours_do_not_build_on_is_ahead_and_one_behind_is_not() {
        let dir = tempfile::tempdir().expect("a temp dir");
        let repo = raw::Repository::init_bare(dir.path()).expect("a repo");
        let who = raw::Signature::new("t", "t@t", &raw::Time::new(1, 0)).expect("who");
        let tree = repo.treebuilder(None).expect("a tree").write();
        let tree = repo.find_tree(tree.expect("a tree")).expect("a tree");
        let commit = |message: &str, parents: &[raw::Oid]| {
            let parents = parents
                .iter()
                .map(|oid| repo.find_commit(*oid).expect("a parent"))
                .collect::<Vec<_>>();
            repo.commit(
                None,
                &who,
                &who,
                message,
                &tree,
                &parents.iter().collect::<Vec<_>>(),
            )
            .expect("a commit")
        };
        let old = commit("old", &[]);
        let own = commit("own", &[old]);
        let other = commit("other", &[old]);
        let lacking = raw::Oid::from_str(&"ab".repeat(20)).expect("an oid");
        let user = PublicKey::from([7; 32]);
        let seen = |heads: &[raw::Oid]| {
            let announced = heads
                .iter()
                .zip(1..)
                .map(|(head, byte)| (nid(byte), Oid::from(*head)))
                .collect::<Vec<_>>();
            ahead(&repo, &user, &announced).expect("compared")
        };
        // No signed refs of the user's here, while a seed has some
        assert_eq!(seen(&[]), None);
        assert_eq!(seen(&[old]), Some(nid(1)));
        let name = format!("refs/namespaces/{user}/refs/rad/sigrefs");
        repo.reference(&name, own, true, "test").expect("a ref");
        assert_eq!(seen(&[own, old]), None);
        assert_eq!(seen(&[own, lacking]), Some(nid(2)));
        assert_eq!(seen(&[other]), Some(nid(1)));
        // The other way round, a seed took what is at `own` only at `own` or past it
        let past = commit("past", &[own]);
        let taken = |heads: &[raw::Oid]| builds_on(&repo, heads, own).expect("compared");
        assert!(!taken(&[]));
        assert!(!taken(&[old, other, lacking]));
        assert!(taken(&[old, own]));
        assert!(taken(&[lacking, past]));
    }

    /// `report` says a report is out only by this, and a tick for one no seed has leaves the
    /// user's other nodes using a stolen one.
    #[test]
    fn signed_refs_name_a_report_only_where_its_ref_is_listed_in_full() {
        let dir = tempfile::tempdir().expect("a temp dir");
        let repo = raw::Repository::init_bare(dir.path()).expect("a repo");
        let who = raw::Signature::new("t", "t@t", &raw::Time::new(1, 0)).expect("who");
        let oid = "ab".repeat(20);
        let listed = format!("{oid} refs/carry/reports/one\n{oid} refs/heads/master\n");
        let blob = repo.blob(listed.as_bytes()).expect("a blob");
        let mut tree = repo.treebuilder(None).expect("a tree");
        tree.insert("refs", blob, 0o100_644).expect("an entry");
        let tree = repo
            .find_tree(tree.write().expect("a tree"))
            .expect("a tree");
        let head = repo
            .commit(None, &who, &who, "refs", &tree, &[])
            .expect("a commit");
        let names = |head, name| names_ref(&repo, head, name).expect("read");
        assert!(names(head, "refs/carry/reports/one"));
        assert!(!names(head, "refs/carry/reports/on"));
        let lacking = raw::Oid::from_str(&oid).expect("an oid");
        assert!(!names(lacking, "refs/carry/reports/one"));
    }

    /// Anything signed over newer work of yours splits your history for good, so a seed that did
    /// not answer makes it wait, and one that dropped the repo speaks for itself only. A push
    /// or a copy needs no other node, as a config may name no seed.
    #[test]
    fn a_write_waits_for_each_awaited_seed_and_a_report_for_one_node_that_has_the_repo_too() {
        let awaited: BTreeSet<NodeId> = [nid(1)].into();
        let waits = |signing, answers: &[(NodeId, Answer)]| {
            unanswered(signing, &awaited, &answers.iter().cloned().collect()).is_some()
        };
        for signing in [Signing::Work, Signing::Report] {
            assert!(waits(signing, &[]));
            assert!(waits(
                signing,
                &[(nid(1), failed("timed out")), (nid(2), Answer::Fetched)]
            ));
            assert!(!waits(
                signing,
                &[(nid(1), Answer::Refused), (nid(2), Answer::Fetched)]
            ));
        }
        assert!(waits(Signing::Report, &[(nid(1), Answer::Refused)]));
        assert!(!waits(Signing::Work, &[(nid(1), Answer::Refused)]));
    }

    /// Each node that does not answer takes 15 s, in which nothing else is pushed or copied, and
    /// for a report `carry/lock` is held too, so `add` and `rm` wait on it.
    #[test]
    fn a_seed_to_wait_for_lacks_a_repo_once_its_refusals_last_and_another_at_the_first() {
        assert!(lacks(&Answer::Refused, true));
        assert!(!lacks(&failed(TURNED_AWAY), true));
        assert!(lacks(&failed(TURNED_AWAY), false));
        // It showed the repo to your node, or said nothing
        for is_awaited in [true, false] {
            assert!(!lacks(&Answer::Fetched, is_awaited));
            assert!(!lacks(&failed("timed out"), is_awaited));
        }
    }

    #[test]
    fn a_seed_that_let_one_repo_time_out_is_asked_again_in_the_next_pass_with_that_repo_last() {
        let rid = |byte: u8| {
            RepoId::from(Oid::from(
                raw::Oid::from_bytes(&[byte; 20]).expect("20 bytes"),
            ))
        };
        let mut refusals = Refusals::default();
        refusals.begin_pass();
        refusals.time_out(rid(1), nid(1), "timed out");
        assert!(refusals.silence(nid(1)).is_some());
        assert!(refusals.silence(nid(2)).is_none());
        std::thread::sleep(Duration::from_millis(2));
        refusals.begin_pass();
        assert!(refusals.silence(nid(1)).is_none());
        refusals.time_out(rid(3), nid(1), "timed out");
        let mut rids = [rid(3), rid(1), rid(2)];
        rids.sort_by_key(|rid| refusals.slow_at(*rid));
        assert_eq!(rids, [rid(2), rid(1), rid(3)]);
    }

    #[test]
    fn a_fetch_that_failed_reads_as_a_wait_only_where_the_seed_was_down_or_silent() {
        let is_wait = |why| waiting(&nid(1), why).starts_with("waiting for an answer from");
        assert!(is_wait("channel timed out"));
        assert!(is_wait("peer z6Mk is not connected; cannot initiate fetch"));
        assert!(is_wait("failed fetch to rad:z3, peer disconnected: reset"));
        assert!(is_wait(REFUSED));
        assert!(!is_wait("delegate 'z6Mk' has diverged 'rad/sigrefs'"));
        assert!(!is_wait(TURNED_AWAY));
    }

    #[test]
    fn nodes_beyond_the_awaited_seeds_are_asked_only_until_one_has_answered() {
        let asked_with = |awaited: &[u8], failing: &[u8]| {
            let mut asked = Vec::new();
            let set = |bytes: &[u8]| bytes.iter().map(|byte| nid(*byte)).collect();
            ask_enough(&set(awaited), &set(&[3, 4, 5]), |nids| {
                asked.extend(nids.iter().copied());
                Ok(nids
                    .iter()
                    .map(|at| {
                        let fails = failing.iter().any(|byte| nid(*byte) == *at);
                        let answer = if fails {
                            failed("down")
                        } else {
                            Answer::Fetched
                        };
                        (*at, answer)
                    })
                    .collect())
            })
            .expect("asked");
            asked
        };
        assert_eq!(asked_with(&[1, 2], &[]), [nid(1), nid(2)]);
        assert_eq!(asked_with(&[1, 2], &[2]), [nid(1), nid(2)]);
        assert_eq!(asked_with(&[1, 2], &[1]), [nid(1)]);
        assert_eq!(asked_with(&[], &[3]), [nid(3), nid(4)]);
    }

    /// A phone that has your work must not clear the mark while a seed of yours still lacks it.
    #[test]
    fn your_seeds_that_have_the_repo_say_whether_work_got_out_and_others_only_without_one() {
        let set = |bytes: &[u8]| bytes.iter().map(|byte| nid(*byte)).collect::<BTreeSet<_>>();
        let told = |routed: &[u8], announced: &[u8], is_public| {
            telling(&set(&[1, 2]), set(routed), set(announced), is_public)
        };
        assert_eq!(told(&[1, 5], &[1, 5], true), set(&[1]));
        assert_eq!(told(&[5], &[1, 5], true), set(&[1, 5]));
        assert_eq!(told(&[], &[1, 5], false), set(&[1]));
        assert_eq!(told(&[2], &[1, 5], false), set(&[1, 2]));
    }

    /// A stolen node must not delay the report of it, but one you added can be the only
    /// seed that has your newer work.
    #[test]
    fn every_node_counts_but_a_reported_or_blocked_one() {
        use rule::Standing;
        for standing in [
            Standing::Live,
            Standing::Paused,
            Standing::NotAdded,
            Standing::Forgotten,
        ] {
            assert!(is_counted(standing, false));
            assert!(!is_counted(standing, true));
        }
        assert!(!is_counted(Standing::Reported, false));
    }

    /// A report may sit only at one of your preferred seeds, so one that seeds the repo
    /// and did not answer, or was never asked as it is not connected, is missed though another
    /// seed answered. A preferred seed the node does not know seeds the repo is not.
    #[test]
    fn a_preferred_seed_of_the_repo_that_did_not_answer_is_missed() {
        let preferred: BTreeSet<NodeId> = [nid(1), nid(2), nid(3), nid(4)].into();
        let known = [nid(1), nid(2), nid(3), nid(5)];
        let answers: BTreeMap<NodeId, Answer> = [
            (nid(1), Answer::Fetched),
            (nid(2), failed("peer is not connected")),
            (nid(5), Answer::Fetched),
        ]
        .into();
        assert_eq!(
            fetched(&preferred, &known, &answers),
            Fetched::Missed {
                seeds: vec![
                    (nid(2), "peer is not connected".to_owned()),
                    (nid(3), "it was not asked".to_owned()),
                ]
            }
        );
        // No seed answered at all, and the preferred one is still named
        let none: BTreeMap<NodeId, Answer> = [(nid(1), failed("timed out"))].into();
        assert_eq!(
            fetched(&preferred, &[nid(1)], &none),
            Fetched::Missed {
                seeds: vec![(nid(1), "timed out".to_owned())]
            }
        );
        let answered: BTreeMap<NodeId, Answer> = [(nid(1), Answer::Fetched)].into();
        assert_eq!(
            fetched(&preferred, &[nid(1), nid(5)], &answered),
            Fetched::Reached
        );
    }

    /// A seed that has turned away every fetch of the repo for ten minutes, over a session
    /// that stayed up, has no report it will give, so it stops counting as a seed of
    /// it. A shorter refusal may be a seed that keeps the repo and failed for a moment, and a
    /// seed that is down did not answer, so both still wait.
    #[test]
    fn a_preferred_seed_that_refused_the_repo_counts_as_answered_and_an_unreachable_one_waits() {
        let refused = || Err(REFUSED.to_owned());
        assert_eq!(answer(refused(), Some(REFUSAL_SETTLES)), Answer::Refused);
        assert_eq!(
            answer(refused(), Some(REFUSAL_SETTLES - Duration::from_secs(1))),
            failed(TURNED_AWAY)
        );
        assert_eq!(answer(refused(), None), failed(REFUSED));
        // A refusal long ago and one now, with no fetch between, are two blips, not one window
        let start = Instant::now();
        let soon = start + REFUSAL_GAP;
        assert_eq!(refusal_window(Some((start, start)), soon), (start, soon));
        let later = soon + Duration::from_secs(1);
        assert_eq!(refusal_window(Some((start, start)), later), (later, later));
        let down = "failed fetch to rad:z3gqcJUoA1n9HaHKufZs5FCSGazv5, peer disconnected: connection reset";

        let preferred: BTreeSet<NodeId> = [nid(1), nid(2)].into();
        let refused_and_fetched: BTreeMap<NodeId, Answer> =
            [(nid(1), Answer::Refused), (nid(5), Answer::Fetched)].into();
        assert_eq!(
            fetched(&preferred, &[nid(1), nid(5)], &refused_and_fetched),
            Fetched::Reached
        );
        // Every seed it knows refused it, so none keeps it, as for a repo never published
        let all_refused: BTreeMap<NodeId, Answer> =
            [(nid(1), Answer::Refused), (nid(5), Answer::Refused)].into();
        assert_eq!(
            fetched(&preferred, &[nid(5), nid(1)], &all_refused),
            Fetched::Unpublished {
                dropped: vec![nid(1), nid(5)]
            }
        );
        // A seed it knows of that was not asked may still keep it
        assert_eq!(
            fetched(&preferred, &[nid(1), nid(6)], &all_refused),
            Fetched::NoNode {
                asked: 2,
                last_error: Some(format!(
                    "{}: it turns every fetch away, as a node does for a repository it no longer seeds",
                    nid(5)
                ))
            }
        );
        // A preferred seed that refused beside one that is down still waits on the down one
        let one_down: BTreeMap<NodeId, Answer> =
            [(nid(1), Answer::Refused), (nid(2), failed(down))].into();
        assert_eq!(
            fetched(&preferred, &[nid(1), nid(2)], &one_down),
            Fetched::Missed {
                seeds: vec![(nid(2), down.to_owned())]
            }
        );
    }
}

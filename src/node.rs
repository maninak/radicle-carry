//! What rad carry asks of the Radicle CLI's node: whether it runs, its seeding scope, a fetch.

use std::collections::{BTreeMap, BTreeSet};
use std::time::{Duration, Instant};

use radicle::Profile;
use radicle::crypto::PublicKey;
use radicle::git::{Oid, raw};
use radicle::identity::RepoId;
use radicle::node::policy::{Scope as PolicyScope, SeedingPolicy};
use radicle::node::seed::Store as _;
use radicle::node::{Address, FetchResult, Handle as _, Node, NodeId, Seeds, State};
use radicle::storage::ReadStorage as _;

use crate::config::Config;
use crate::error::{Context as _, Error};
use crate::rule;
use crate::service::Unit;
use crate::view;

/// The line rad carry logs, and says, whenever it would write with the node stopped.
const NOT_RUNNING: &str = "Not writing: the Radicle CLI's node is not running";

/// `NOT_RUNNING` with the command that starts the node under `unit`.
pub fn not_running(unit: Unit) -> String {
    match unit {
        Unit::System => format!("{NOT_RUNNING} ({})", view::node_fix(unit)),
        Unit::Missing | Unit::AtLogin | Unit::TiedToNode => {
            format!("{NOT_RUNNING} (rad node start)")
        }
    }
}

/// How long one fetch before the push may take per node.
const FETCH_TIMEOUT: Duration = Duration::from_secs(15);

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
    /// One of your preferred seeds that seeds it did not answer, whatever else did, so a stop
    /// request or a Merge sitting only there was not read. Each such seed, with why.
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
    /// have or blocks. A stop request lives in the repo's refs, so a seed without the repo
    /// holds none. One that keeps the repo but turns it away serves none, so waiting on it
    /// waits for good.
    Refused,
    /// It did not answer, with why, so it may hold what this node has not read.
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
const REFUSED: &str = "an I/O error occurred during the fetch handshake (connection reset)";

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
    "it turned the fetch away, as a seed does for a repository it no longer keeps";

/// When each seed began turning away every fetch of each repo and when it last did, kept by a
/// caller that fetches again. Any other answer from that seed forgets it.
#[derive(Debug, Default)]
pub struct Refusals(BTreeMap<(RepoId, NodeId), (Instant, Instant)>);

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
/// not, since a stop request may sit only there.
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
    let answers = ask(node, profile, rid, &seeds, &asked, refusals)?;
    Ok(fetched(&preferred, &known, &answers))
}

/// Fetches `rid` from each of `asked`, one after the other. `seeds` was read just before.
fn ask(
    node: &mut Node,
    profile: &Profile,
    rid: RepoId,
    seeds: &Seeds,
    asked: &BTreeSet<NodeId>,
    refusals: &mut Refusals,
) -> Result<BTreeMap<NodeId, Answer>, Error> {
    let mut replies = BTreeMap::new();
    for nid in asked {
        let reply = match node.fetch(rid, *nid, FETCH_TIMEOUT, None) {
            Ok(FetchResult::Success { .. }) => Ok(()),
            Ok(FetchResult::Failed { reason }) => Err(reason),
            Err(err) => Err(err.to_string()),
        };
        replies.insert(*nid, reply);
    }
    // Our own node closes a fetch's stream the same way when it drops the session, so a
    // refusal counts only over the session that was up before the fetch and still is
    let after = if replies
        .values()
        .any(|r| r.as_ref().err().is_some_and(|w| w == REFUSED))
    {
        Some(
            node.seeds_for(rid, [*profile.id()])
                .context("asking the node for seeds")?,
        )
    } else {
        None
    };
    let now = Instant::now();
    Ok(replies
        .into_iter()
        .map(|(nid, reply)| {
            let same_session = after.as_ref().is_some_and(|after| {
                session(seeds, &nid).is_some_and(|before| session(after, &nid) == Some(before))
            });
            let refusing_for = if same_session && reply.as_ref().err().is_some_and(|w| w == REFUSED)
            {
                let (first, last) = refusal_window(refusals.0.get(&(rid, nid)).copied(), now);
                refusals.0.insert((rid, nid), (first, last));
                Some(now.saturating_duration_since(first))
            } else {
                refusals.0.remove(&(rid, nid));
                None
            };
            (nid, answer(reply, refusing_for))
        })
        .collect())
}

/// When the node's session with `nid` began, if it is connected now.
fn session(seeds: &Seeds, nid: &NodeId) -> Option<impl PartialEq + use<>> {
    seeds
        .iter()
        .find(|seed| seed.nid == *nid)
        .and_then(|seed| match seed.state {
            Some(State::Connected { since, .. }) => Some(since),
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
                    "{nid}: it turns every fetch away, as a seed does for a repository it no longer keeps"
                )),
                Answer::Fetched => None,
            })
            .next_back(),
    }
}

/// Where the README says what to do about newer signed refs elsewhere, by full URL, as a user who
/// installed from a package has no README.
const RESTORED: &str = "https://github.com/maninak/radicle-carry#after-you-restore-a-backup";

/// What to do about a seed that does not answer, for one that may be gone for good.
const SEED_GONE: &str = "https://github.com/maninak/radicle-carry#if-you-lose-a-phone";

/// Why a report waits in a repo only this computer has, as a private one can be. See
/// `is_quiet` in `src/main.rs` for when it needs the user.
pub const NO_HOLDER: &str = "no other node is known to have this repository yet, so the report waits until one does. If a seed of yours has it, check that the seed is running";

/// What rad carry is about to sign in a repo.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Signing {
    /// A merge or a copy.
    Work,
    Report,
}

/// Whether what a node says of your signed refs counts before `signing`. One you reported or
/// blocked never counts, or a stolen node could hold back its own report. One you added counts
/// only for a report, as a report signed over newer work of yours costs more than one that waits.
fn is_counted(signing: Signing, standing: rule::Standing, is_blocked: bool) -> bool {
    use rule::Standing;
    !is_blocked
        && match standing {
            Standing::Reported => false,
            Standing::Live | Standing::Held => signing == Signing::Report,
            Standing::NotAdded | Standing::Forgotten => true,
        }
}

/// Those of `nids` that count before `signing`, as `is_counted` says, without this node, whose
/// own row says nothing its storage does not.
fn counted(
    profile: &Profile,
    config: &Config,
    signing: Signing,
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
        if nid != *profile.id() && is_counted(signing, config.standing(&nid), is_blocked) {
            counted.insert(nid);
        }
    }
    Ok(counted)
}

/// The seeds your config names. Only these count for a push, as anyone can announce refs of
/// yours that never existed, and what a seed says ends when you take it out of the config.
fn configured(profile: &Profile) -> BTreeSet<NodeId> {
    let connect = &profile.config.node.connect;
    preferred(profile)
        .into_iter()
        .chain(
            connect
                .iter()
                .map(|peer| <(NodeId, Address)>::from(peer.clone()).0),
        )
        .collect()
}

/// Refuses to sign in `rid` while one of your seeds announces signed refs of yours that yours
/// here do not build on, as after a restored backup or with a second Radicle CLI's node running
/// as you. A pass is not proof. The node asks seeds only for what came after the newest
/// announcement in its own `node.db` when it started, its own included, or in the last day
/// without one, so a restored home that has started before can miss what a seed announced
/// earlier.
pub fn refuse_fork(profile: &Profile, config: &Config, rid: RepoId) -> Result<(), Error> {
    let seeds = counted(profile, config, Signing::Work, configured(profile))?;
    refuse_behind(profile, rid, &seeds)
}

/// Refuses to publish a report in `rid` as `refuse_fork` does a push, and until the nodes that
/// may hold newer work of yours answered a fetch of it, which a push and a copy follow anyway.
/// Those are each seed in your config known to hold it, and at least one node. Where none of
/// your seeds is known to hold it, what every node that answered says counts too. Without
/// `refusals`, as for `status`, nothing is fetched, so it always says what the report waits for.
pub fn refuse_report(
    profile: &Profile,
    config: &Config,
    rid: RepoId,
    refusals: Option<&mut Refusals>,
) -> Result<(), Error> {
    let mut node = Node::new(profile.home.socket_from_env());
    let seeds = node
        .seeds_for(rid, [*profile.id()])
        .context("asking the node for seeds")?;
    let mut compared = counted(profile, config, Signing::Report, configured(profile))?;
    let known = seeds.iter().map(|seed| seed.nid);
    let holders = counted(profile, config, Signing::Report, known)?;
    if holders.is_empty() {
        return Err(Error::refusal(NO_HOLDER));
    }
    let awaited: BTreeSet<NodeId> = compared.intersection(&holders).copied().collect();
    let connected: BTreeSet<NodeId> = holders
        .into_iter()
        .filter(|nid| seeds.is_connected(nid))
        .collect();
    if awaited.is_empty() {
        compared.extend(&connected);
    }
    // Before the fetch too, so that a repo that is behind is not fetched on every try
    refuse_behind(profile, rid, &compared)?;
    let answers = match refusals {
        // Nothing is fetched while a seed to wait for is not connected, as it cannot answer
        Some(refusals) if awaited.is_subset(&connected) => {
            let answers = ask(&mut node, profile, rid, &seeds, &connected, refusals)?;
            refuse_behind(profile, rid, &compared)?;
            answers
        }
        _ => BTreeMap::new(),
    };
    match unanswered(&awaited, &answers) {
        Some(why) => Err(Error::refusal(why)),
        None => Ok(()),
    }
}

/// Why a report still waits for an answer, if it does. A seed that turned the fetch away for
/// long enough to count as not having the repo has answered for itself only.
fn unanswered(awaited: &BTreeSet<NodeId>, answers: &BTreeMap<NodeId, Answer>) -> Option<String> {
    let silent: Vec<String> = awaited
        .iter()
        .filter(|nid| !matches!(answers.get(*nid), Some(Answer::Fetched | Answer::Refused)))
        .map(ToString::to_string)
        .collect();
    if !silent.is_empty() {
        return Some(format!(
            "waiting for an answer from {}, which may have newer work of yours. See {SEED_GONE}",
            silent.join(" and ")
        ));
    }
    let is_answered = answers.values().any(|answer| *answer == Answer::Fetched);
    (!is_answered).then(|| "no node that has this repository answered. If your config names no seed, add one you use to preferredSeeds and restart the node".to_owned())
}

/// Refuses while one of `seeds` announces signed refs of yours that yours in `rid` do not build
/// on. Signing over them forks your history for good, and seeds then refuse it. heartwood never
/// fetches a node's own refs into a repo it holds, so no fetch catches up.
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
    Err(Error::refusal(format!(
        "seed {seed} has newer work of yours than this computer, so nothing is written here yet. This happens after restoring a backup, when two computers run a node with the same private key, or when a stolen node has your Radicle CLI's private key. See {RESTORED}"
    )))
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
        let is_held = match (own, repo.find_commit(head)) {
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
        if !is_held {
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
    }

    /// A report signed over newer work of yours splits your history for good, so a seed that did
    /// not answer holds it back, and one that dropped the repo speaks for itself only.
    #[test]
    fn a_report_waits_for_each_awaited_seed_and_for_one_node_that_has_the_repo() {
        let awaited: BTreeSet<NodeId> = [nid(1)].into();
        let waits = |answers: &[(NodeId, Answer)]| {
            unanswered(&awaited, &answers.iter().cloned().collect()).is_some()
        };
        assert!(waits(&[
            (nid(1), failed("timed out")),
            (nid(2), Answer::Fetched)
        ]));
        assert!(!waits(&[
            (nid(1), Answer::Refused),
            (nid(2), Answer::Fetched)
        ]));
        assert!(waits(&[(nid(1), Answer::Refused)]));
    }

    /// A stolen node must not hold back the report of it, but one you added can be the only
    /// seed that has your newer work.
    #[test]
    fn a_seed_you_added_counts_for_a_report_only_and_a_reported_or_blocked_one_never() {
        use rule::Standing;
        assert!(is_counted(Signing::Work, Standing::NotAdded, false));
        assert!(!is_counted(Signing::Work, Standing::Live, false));
        assert!(is_counted(Signing::Report, Standing::Live, false));
        for signing in [Signing::Work, Signing::Report] {
            assert!(!is_counted(signing, Standing::Reported, false));
            assert!(!is_counted(signing, Standing::NotAdded, true));
        }
    }

    /// A stop request may sit only at one of your preferred seeds, so one that seeds the repo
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
    /// that stayed up, holds no stop request it will give, so it stops counting as a seed of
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
                    "{}: it turns every fetch away, as a seed does for a repository it no longer keeps",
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

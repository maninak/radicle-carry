//! What rad carry asks of the Radicle CLI's node: whether it runs, its seeding scope, a fetch.

use std::collections::{BTreeMap, BTreeSet};
use std::time::{Duration, Instant};

use radicle::Profile;
use radicle::identity::RepoId;
use radicle::node::policy::{Scope as PolicyScope, SeedingPolicy};
use radicle::node::{FetchResult, Handle as _, Node, NodeId, Seeds, State};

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
    "it turned the fetch away, as a node does for a repository it no longer seeds";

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
    let mut replies = BTreeMap::new();
    for nid in &asked {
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
    let answers = replies
        .into_iter()
        .map(|(nid, reply)| {
            let same_session = after.as_ref().is_some_and(|after| {
                session(&seeds, &nid).is_some_and(|before| session(after, &nid) == Some(before))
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
        .collect();
    Ok(fetched(&preferred, &known, &answers))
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
                    "{nid}: it turns every fetch away, as a node does for a repository it no longer seeds"
                )),
                Answer::Fetched => None,
            })
            .next_back(),
    }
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

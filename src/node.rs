//! What rad carry asks of the Radicle CLI's node: whether it runs, its seeding scope, a fetch.

use std::collections::{BTreeMap, BTreeSet};
use std::time::Duration;

use radicle::Profile;
use radicle::identity::RepoId;
use radicle::node::policy::{Scope as PolicyScope, SeedingPolicy};
use radicle::node::{FetchResult, Handle as _, Node, NodeId};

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
    /// The node knows no seed of it other than itself, connected or not, as for a repo
    /// `rad init` made that was never published.
    Unpublished,
    /// No seed answered, and none of them is a preferred seed of it.
    NoNode {
        asked: usize,
        last_error: Option<String>,
    },
}

/// Fetches `rid` from every connected node that seeds it, as `rad sync --fetch` does from the
/// connected ones, and from each of your preferred seeds the node knows seeds it, connected or
/// not, since a stop request may sit only there.
pub fn fetch(node: &mut Node, profile: &Profile, rid: RepoId) -> Result<Fetched, Error> {
    let seeds = node
        .seeds_for(rid, [*profile.id()])
        .context("asking the node for seeds")?;
    if !seeds.iter().any(|seed| seed.nid != *profile.id()) {
        return Ok(Fetched::Unpublished);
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
    let mut answers = BTreeMap::new();
    let mut last_error = None;
    for nid in &asked {
        let answer = match node.fetch(rid, *nid, FETCH_TIMEOUT, None) {
            Ok(FetchResult::Success { .. }) => Ok(()),
            Ok(FetchResult::Failed { reason }) => Err(crate::state::printable(&reason)),
            Err(err) => Err(err.to_string()),
        };
        if let Err(why) = &answer {
            last_error = Some(format!("{nid}: {why}"));
        }
        answers.insert(*nid, answer);
    }
    Ok(fetched(&preferred, &known, &answers, last_error))
}

/// What a fetch reached, from each seed's answer. A preferred seed of the repo that did not
/// answer makes it `Missed` whatever else answered, which every caller must then wait on.
pub fn fetched(
    preferred: &BTreeSet<NodeId>,
    known: &[NodeId],
    answers: &BTreeMap<NodeId, Result<(), String>>,
    last_error: Option<String>,
) -> Fetched {
    let seeds = missed(preferred, known, answers);
    if !seeds.is_empty() {
        Fetched::Missed { seeds }
    } else if answers.values().any(Result::is_ok) {
        Fetched::Reached
    } else {
        Fetched::NoNode {
            asked: answers.len(),
            last_error,
        }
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
/// `answers`, with why, sorted. One no fetch was asked of counts as not answering.
fn missed(
    preferred: &BTreeSet<NodeId>,
    known: &[NodeId],
    answers: &BTreeMap<NodeId, Result<(), String>>,
) -> Vec<(NodeId, String)> {
    let mut missed: Vec<(NodeId, String)> = known
        .iter()
        .filter(|nid| preferred.contains(*nid))
        .filter_map(|nid| match answers.get(nid) {
            Some(Ok(())) => None,
            Some(Err(why)) => Some((*nid, why.clone())),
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

    /// A stop request may sit only at one of your preferred seeds, so one that seeds the repo
    /// and did not answer, or was never asked as it is not connected, is missed though another
    /// seed answered. A preferred seed the node does not know seeds the repo is not.
    #[test]
    fn a_preferred_seed_of_the_repo_that_did_not_answer_is_missed() {
        let preferred: BTreeSet<NodeId> = [nid(1), nid(2), nid(3), nid(4)].into();
        let known = [nid(1), nid(2), nid(3), nid(5)];
        let answers: BTreeMap<NodeId, Result<(), String>> = [
            (nid(1), Ok(())),
            (nid(2), Err("peer is not connected".to_owned())),
            (nid(5), Ok(())),
        ]
        .into();
        assert_eq!(
            fetched(&preferred, &known, &answers, None),
            Fetched::Missed {
                seeds: vec![
                    (nid(2), "peer is not connected".to_owned()),
                    (nid(3), "it was not asked".to_owned()),
                ]
            }
        );
        // No seed answered at all, and the preferred one is still named
        let none: BTreeMap<NodeId, Result<(), String>> =
            [(nid(1), Err("timed out".to_owned()))].into();
        assert_eq!(
            fetched(&preferred, &[nid(1)], &none, None),
            Fetched::Missed {
                seeds: vec![(nid(1), "timed out".to_owned())]
            }
        );
        let answered: BTreeMap<NodeId, Result<(), String>> = [(nid(1), Ok(()))].into();
        assert_eq!(
            fetched(&preferred, &[nid(1), nid(5)], &answered, None),
            Fetched::Reached
        );
    }
}

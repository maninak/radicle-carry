//! What rad carry asks of the Radicle CLI's node: whether it runs, its seeding scope, a fetch.

use std::time::Duration;

use radicle::Profile;
use radicle::identity::RepoId;
use radicle::node::policy::{Scope as PolicyScope, SeedingPolicy};
use radicle::node::{FetchResult, Handle as _, Node};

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
    /// At least one connected seed answered.
    Reached,
    /// The node knows no seed of it other than itself, connected or not, as for a repo
    /// `rad init` made that was never published.
    Unpublished,
    NoNode {
        asked: usize,
        last_error: Option<String>,
    },
}

/// Fetches `rid` from every connected node that seeds it, as `rad sync --fetch` does from the
/// connected ones.
pub fn fetch(node: &mut Node, profile: &Profile, rid: RepoId) -> Result<Fetched, Error> {
    let seeds = node
        .seeds_for(rid, [*profile.id()])
        .context("asking the node for seeds")?;
    if !seeds.iter().any(|seed| seed.nid != *profile.id()) {
        return Ok(Fetched::Unpublished);
    }
    let connected: Vec<_> = seeds
        .connected()
        .map(|seed| seed.nid)
        .filter(|nid| nid != profile.id())
        .collect();
    let asked = connected.len();
    let mut answered = 0;
    let mut last_error = None;
    for nid in connected {
        match node.fetch(rid, nid, FETCH_TIMEOUT, None) {
            Ok(FetchResult::Success { .. }) => answered += 1,
            Ok(FetchResult::Failed { reason }) => {
                last_error = Some(format!("{nid}: {}", crate::state::printable(&reason)));
            }
            Err(err) => last_error = Some(format!("{nid}: {err}")),
        }
    }
    Ok(if answered > 0 {
        Fetched::Reached
    } else {
        Fetched::NoNode { asked, last_error }
    })
}

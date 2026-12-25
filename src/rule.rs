//! The carrier merge rule: the one pure function that decides whether a carried merge is pushed,
//! waits or is refused.

use std::collections::{BTreeMap, BTreeSet};

/// A patch's lifecycle as the rule reads it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Status {
    Draft,
    Open,
    Archived,
    Merged,
    /// Merged by the delegates, and the branch lacks the carried commit.
    MergedElsewhere,
    /// Merged, but not verified by the delegates of the accepted identity.
    MergedUnverified,
}

/// Whether a patch targets the repo's default branch.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Target {
    Default,
    Other,
}

/// Whether a revision is still live or its author withdrew it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Liveness {
    Live,
    // heartwood's `Patch::revisions` leaves a redacted revision out, which the rule reads as
    // redacted too, so only the shared cases build this
    Redacted,
}

/// Where one of the user's nodes stands at the writing node, by the Node ID a stamp names.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Standing {
    /// Added and not paused.
    Live,
    /// Paused by a report, so what it stamped waits.
    Paused,
    /// Never added, so what it stamped waits until it is.
    NotAdded,
    /// Removed by the user, so what it stamped is refused.
    Forgotten,
    /// Reported stolen, which is final, so what it stamped is refused.
    Reported,
}

/// A change's node stamp as the rule reads it. A change with none, or with one that fails, has
/// no `Stamp`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Stamp<N> {
    /// A stamp that verifies, naming the node that made the change.
    Node(N),
    /// A stamp of a version above 1, which this build cannot judge.
    Newer,
}

/// A revision as the rule reads it, in the patch's revision order.
#[derive(Debug, Clone)]
pub struct Revision<P, O, N> {
    pub id: O,
    pub author: P,
    /// The revision's head commit.
    pub head: O,
    pub liveness: Liveness,
    /// The stamp of the change that opened it, read only for the user's revisions.
    pub stamp: Option<Stamp<N>>,
    /// Whether the change that opened it is in the user's own namespace's history of the
    /// patch, which rule 7 reads for an unstamped revision of the user's.
    pub is_in_user_history: bool,
}

/// The signed intent: merge `revision` at `commit`, signed by `signer`, in a change `stamp`
/// names the node of.
#[derive(Debug, Clone)]
pub struct Merge<P, O, N> {
    pub revision: O,
    pub commit: O,
    pub signer: P,
    pub stamp: Option<Stamp<N>>,
}

/// The public facts one carried merge is judged on.
#[derive(Debug, Clone)]
pub struct Facts<P, O, N: Ord> {
    pub status: Status,
    pub target: Target,
    pub patch_author: P,
    /// The merging user, whose branch the merge is pushed to.
    pub user: P,
    /// Every revision in the patch's order, a redacted one marked.
    pub revisions: Vec<Revision<P, O, N>>,
    pub merge: Merge<P, O, N>,
    /// Where each of the user's nodes stands. A node it leaves out is not added.
    pub standing: BTreeMap<N, Standing>,
    /// The nodes stamping the user's Merges of the merged revision. Rule 7 lets a merge through
    /// once two of them are live.
    pub merge_nodes: Vec<N>,
    /// Whether the merged revision's author is no delegate and the writing node has yet to
    /// push code of that author's in this repo that rule 7 made wait.
    pub is_author_new: bool,
    /// Whether the writing node stamps its own changes, so an unstamped revision of the user's
    /// came from no node of theirs. The Radicle CLI cannot stamp, so rad carry passes false.
    pub does_writer_stamp: bool,
    /// Whether the Merge has waited a day for a second node, by the writing node's own clock.
    pub is_second_node_wait_over: bool,
    /// The default branch rule's allowed set.
    pub allowed: Vec<P>,
    /// The user's default branch, `None` when the user has none.
    pub branch_tip: Option<O>,
    /// The canonical head of the default branch, the old side when the user has no branch.
    pub canonical_tip: Option<O>,
}

/// The object reads the rule needs, over local storage.
pub trait Objects<O> {
    type Error;

    fn has_commit(&self, oid: &O) -> Result<bool, Self::Error>;

    /// Whether `ancestor` is `head` or in its history. Storage has both.
    fn is_ancestor(&self, ancestor: &O, head: &O) -> Result<bool, Self::Error>;
}

/// Why a carried merge can never be pushed as signed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Refusal<O> {
    NotUser,
    /// The Merge's change names no node, or a stamp that fails.
    NoStamp,
    /// The Merge's node was removed.
    ForgottenCarrier,
    /// The Merge's node was reported stolen.
    ReportedCarrier,
    /// The merged revision came from a node that was removed or reported.
    DisownedRevision,
    /// The merged revision is the user's and names no node, while the writing node stamps.
    UnstampedRevision,
    Archived,
    Merged,
    /// The delegates merged the patch, and the branch lacks the carried commit.
    MergedElsewhere,
    /// The patch is merged, but not verified by the delegates of the accepted identity.
    MergedUnverified,
    NotDefaultTarget,
    Redacted,
    NewerRevision(O),
    NotHead,
    NotAllowed,
    NotFastForward,
}

/// Why a carried merge that may be pushed cannot be pushed yet.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Wait {
    MissingCommit,
    /// The user has no default branch and the repo no canonical head, so there is no old side
    /// to fast-forward from.
    NoBase,
    /// A stamp of a version this build cannot read, on the Merge or the merged revision.
    NewerStamp,
    /// The Merge's node was never added.
    NotAdded,
    /// The Merge's node is paused.
    PausedNode,
    /// The merged revision's node is paused.
    PausedRevision,
    /// The merged revision's node was never added.
    NotAddedRevision,
    /// Rule 7: code that needs a Merge from a second live node, or a day.
    SecondNode,
    ScopeFollowed,
    NoFetch,
}

/// What the rule says of a carried merge.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Verdict<O> {
    Push,
    /// The user's branch already has the commit, so the merge counts with nothing to push.
    UpToDate,
    Wait(Wait),
    Refuse(Refusal<O>),
}

/// The seeding scope the writing node applies to the repo.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Scope {
    All,
    Followed,
}

/// The fetch before the push: the revisions it brought, or that it reached no node.
#[derive(Debug, Clone)]
pub enum Fetch<P, O, N> {
    Reached(Vec<Revision<P, O, N>>),
    NoNode,
}

/// The executor's own condition, judged before any fetch.
pub fn judge_before_fetch(scope: Scope) -> Option<Wait> {
    (scope == Scope::Followed).then_some(Wait::ScopeFollowed)
}

/// Judges a carried merge as an executor does: its own condition, then the fetch, then the rule
/// on the facts with the fetched revisions appended.
pub fn judge_carried<P, O, N, X>(
    scope: Scope,
    fetch: Fetch<P, O, N>,
    mut facts: Facts<P, O, N>,
    objects: &X,
) -> Result<Verdict<O>, X::Error>
where
    P: PartialEq,
    O: PartialEq + Clone,
    N: Ord,
    X: Objects<O>,
{
    if let Some(wait) = judge_before_fetch(scope) {
        return Ok(Verdict::Wait(wait));
    }
    match fetch {
        Fetch::NoNode => Ok(Verdict::Wait(Wait::NoFetch)),
        Fetch::Reached(revisions) => {
            facts.revisions.extend(revisions);
            judge(&facts, objects)
        }
    }
}

/// The standing `standing` gives `nid`, not added when it names none.
pub fn standing_of<N: Ord>(standing: &BTreeMap<N, Standing>, nid: &N) -> Standing {
    standing.get(nid).copied().unwrap_or(Standing::NotAdded)
}

/// Where the node that pushed `revision` stands, for a revision of the user's (rule 3): live
/// when it counts, the stamped node's standing otherwise, and forgotten for an unstamped one
/// while the writing node stamps its own. A newer stamp counts, since skipping it could let an
/// older revision reach the branch. A revision by anyone else counts: its stamp is never read,
/// since that node is not the user's to stop.
pub fn revision_standing<P: PartialEq, O, N: Ord>(
    revision: &Revision<P, O, N>,
    user: &P,
    standing: &BTreeMap<N, Standing>,
    does_writer_stamp: bool,
) -> Standing {
    if revision.author != *user {
        return Standing::Live;
    }
    match &revision.stamp {
        Some(Stamp::Newer) => Standing::Live,
        None if does_writer_stamp => Standing::Forgotten,
        None => Standing::Live,
        Some(Stamp::Node(nid)) => standing_of(standing, nid),
    }
}

/// The only revision whose carried merge may be pushed: the newest live one by the patch's
/// author or by the merging user, as heartwood's `Patch::latest_by` for either key, whichever
/// comes later, skipping a revision of the user's whose node does not count (rule 3), so a
/// revision a stopped node stamped cannot cancel the user's merge. An unstamped one counts.
pub fn latest_revision<'a, P: PartialEq, O, N: Ord>(
    revisions: &'a [Revision<P, O, N>],
    patch_author: &P,
    user: &P,
    standing: &BTreeMap<N, Standing>,
    does_writer_stamp: bool,
) -> Option<&'a Revision<P, O, N>> {
    revisions.iter().rev().find(|revision| {
        revision.liveness == Liveness::Live
            && (revision.author == *patch_author || revision.author == *user)
            && revision_standing(revision, user, standing, does_writer_stamp) == Standing::Live
    })
}

/// Rule 1's clauses on the Merge's own stamp.
fn judge_merge_stamp<P, O, N: Ord>(facts: &Facts<P, O, N>) -> Option<Verdict<O>> {
    let nid = match &facts.merge.stamp {
        None => return Some(Verdict::Refuse(Refusal::NoStamp)),
        Some(Stamp::Newer) => return Some(Verdict::Wait(Wait::NewerStamp)),
        Some(Stamp::Node(nid)) => nid,
    };
    match standing_of(&facts.standing, nid) {
        Standing::Live => None,
        Standing::NotAdded => Some(Verdict::Wait(Wait::NotAdded)),
        Standing::Paused => Some(Verdict::Wait(Wait::PausedNode)),
        Standing::Forgotten => Some(Verdict::Refuse(Refusal::ForgottenCarrier)),
        Standing::Reported => Some(Verdict::Refuse(Refusal::ReportedCarrier)),
    }
}

/// Rule 3's clause on the revision the Merge names.
fn judge_revision_standing<P: PartialEq, O, N: Ord>(
    revision: &Revision<P, O, N>,
    facts: &Facts<P, O, N>,
) -> Option<Verdict<O>> {
    if revision.author == facts.user {
        match revision.stamp {
            Some(Stamp::Newer) => return Some(Verdict::Wait(Wait::NewerStamp)),
            // No node of the user's pushed it, which names no node to report or add
            None if facts.does_writer_stamp => {
                return Some(Verdict::Refuse(Refusal::UnstampedRevision));
            }
            _ => {}
        }
    }
    match revision_standing(
        revision,
        &facts.user,
        &facts.standing,
        facts.does_writer_stamp,
    ) {
        Standing::Live => None,
        Standing::Paused => Some(Verdict::Wait(Wait::PausedRevision)),
        Standing::NotAdded => Some(Verdict::Wait(Wait::NotAddedRevision)),
        Standing::Forgotten | Standing::Reported => {
            Some(Verdict::Refuse(Refusal::DisownedRevision))
        }
    }
}

/// Whether rule 7 makes a Merge of `revision` that would otherwise be pushed wait for a second
/// node: code the Merge's own node pushed, code of the user's that came from no node of theirs,
/// or a newcomer's patch, until two live nodes merged it or the writing node's day is over.
fn needs_second_node<P: PartialEq, O, N: Ord>(
    revision: &Revision<P, O, N>,
    facts: &Facts<P, O, N>,
) -> bool {
    let merge_nid = match &facts.merge.stamp {
        Some(Stamp::Node(nid)) => Some(nid),
        _ => None,
    };
    let is_risky = if revision.author == facts.user {
        match &revision.stamp {
            Some(Stamp::Node(nid)) => Some(nid) == merge_nid,
            Some(Stamp::Newer) => false,
            None => !revision.is_in_user_history,
        }
    } else {
        facts.is_author_new
    };
    if !is_risky || facts.is_second_node_wait_over {
        return false;
    }
    let live: BTreeSet<&N> = facts
        .merge_nodes
        .iter()
        .chain(merge_nid)
        .filter(|nid| standing_of(&facts.standing, nid) == Standing::Live)
        .collect();
    live.len() < 2
}

/// Judges one carried merge by the carrier merge rule, clause by clause in the shared case
/// list's order (signer, status, target, allowed, Merge stamp, revision live, newer revision,
/// the revision's node, head, commit present, base present, up to date, fast-forward, second
/// node), the first failing clause deciding. Every fact about the patch and the user comes
/// before the stamp, since none depends on how the merge was signed, and a stamp wait in front
/// of one would hide a refusal that never clears. Rule 7 asks last, since it only delays a
/// merge that would otherwise be pushed.
pub fn judge<P, O, N, X>(facts: &Facts<P, O, N>, objects: &X) -> Result<Verdict<O>, X::Error>
where
    P: PartialEq,
    O: PartialEq + Clone,
    N: Ord,
    X: Objects<O>,
{
    let merge = &facts.merge;
    if merge.signer != facts.user {
        return Ok(Verdict::Refuse(Refusal::NotUser));
    }
    match facts.status {
        Status::Archived => return Ok(Verdict::Refuse(Refusal::Archived)),
        Status::Merged => return Ok(Verdict::Refuse(Refusal::Merged)),
        Status::MergedElsewhere => return Ok(Verdict::Refuse(Refusal::MergedElsewhere)),
        Status::MergedUnverified => return Ok(Verdict::Refuse(Refusal::MergedUnverified)),
        Status::Draft | Status::Open => {}
    }
    if facts.target == Target::Other {
        return Ok(Verdict::Refuse(Refusal::NotDefaultTarget));
    }
    if !facts.allowed.contains(&facts.user) {
        return Ok(Verdict::Refuse(Refusal::NotAllowed));
    }
    if let Some(verdict) = judge_merge_stamp(facts) {
        return Ok(verdict);
    }
    let Some((signed_at, signed)) = facts
        .revisions
        .iter()
        .enumerate()
        .find(|(_, revision)| revision.id == merge.revision)
    else {
        return Ok(Verdict::Refuse(Refusal::Redacted));
    };
    if signed.liveness == Liveness::Redacted {
        return Ok(Verdict::Refuse(Refusal::Redacted));
    }
    let latest = latest_revision(
        &facts.revisions,
        &facts.patch_author,
        &facts.user,
        &facts.standing,
        facts.does_writer_stamp,
    );
    // A newer revision refuses first only when it comes after the signed one, since a skipped
    // signed revision leaves an older one the newest that counts
    if let Some(latest) = latest
        && facts
            .revisions
            .iter()
            .position(|revision| std::ptr::eq(revision, latest))
            .is_some_and(|at| at > signed_at)
    {
        return Ok(Verdict::Refuse(Refusal::NewerRevision(latest.id.clone())));
    }
    if let Some(verdict) = judge_revision_standing(signed, facts) {
        return Ok(verdict);
    }
    if let Some(latest) = latest
        && latest.id != signed.id
    {
        return Ok(Verdict::Refuse(Refusal::NewerRevision(latest.id.clone())));
    }
    if merge.commit != signed.head {
        return Ok(Verdict::Refuse(Refusal::NotHead));
    }
    if !objects.has_commit(&merge.commit)? {
        return Ok(Verdict::Wait(Wait::MissingCommit));
    }
    // heartwood's push takes the user's branch as the old side, else the canonical head
    // (radicle-remote-helper push.rs, `old`)
    let base = facts.branch_tip.as_ref().or(facts.canonical_tip.as_ref());
    let Some(base) = base else {
        return Ok(Verdict::Wait(Wait::NoBase));
    };
    // Up to date is asked first and only of the user's branch, so a branch already at the commit is
    // not pushed again, which would advance nothing and retry forever
    if let Some(tip) = &facts.branch_tip
        && objects.is_ancestor(&merge.commit, tip)?
    {
        return Ok(Verdict::UpToDate);
    }
    // With no branch, a push creates it with no fast-forward check (radicle-remote-helper push.rs,
    // `push_ref`), so a merge whose commit the canonical head already has is pushed too
    let is_fast_forward = objects.is_ancestor(base, &merge.commit)?
        || (facts.branch_tip.is_none() && objects.is_ancestor(&merge.commit, base)?);
    if !is_fast_forward {
        return Ok(Verdict::Refuse(Refusal::NotFastForward));
    }
    if needs_second_node(signed, facts) {
        return Ok(Verdict::Wait(Wait::SecondNode));
    }
    Ok(Verdict::Push)
}

impl<O> Refusal<O> {
    /// The reason as the shared case list and the log spell it.
    pub fn name(&self) -> &'static str {
        match self {
            Refusal::NotUser => "not-user",
            Refusal::NoStamp => "no-stamp",
            Refusal::ForgottenCarrier => "forgotten-carrier",
            Refusal::ReportedCarrier => "reported-carrier",
            Refusal::DisownedRevision => "disowned-revision",
            Refusal::UnstampedRevision => "unstamped-revision",
            Refusal::Archived => "archived",
            Refusal::Merged => "merged",
            Refusal::MergedElsewhere => "merged-elsewhere",
            Refusal::MergedUnverified => "merged-unverified",
            Refusal::NotDefaultTarget => "not-default-target",
            Refusal::Redacted => "redacted",
            Refusal::NewerRevision(_) => "newer-revision",
            Refusal::NotHead => "not-head",
            Refusal::NotAllowed => "not-allowed",
            Refusal::NotFastForward => "non-fast-forward",
        }
    }
}

impl Wait {
    /// The reason as the shared case list spells it.
    #[cfg(test)]
    pub fn name(self) -> &'static str {
        match self {
            Wait::MissingCommit => "missing-commit",
            Wait::NoBase => "no-base",
            Wait::NewerStamp => "newer-stamp",
            Wait::NotAdded => "not-added",
            Wait::PausedNode => "paused-node",
            Wait::PausedRevision => "paused-revision",
            Wait::NotAddedRevision => "not-added-revision",
            Wait::SecondNode => "second-node",
            Wait::ScopeFollowed => "scope-followed",
            Wait::NoFetch => "no-fetch",
        }
    }
}

/// Splits a vendored Grove fixture into its header lines and the fixture's exact bytes.
#[cfg(test)]
pub fn vendored_body(vendored: &str) -> (&str, &str) {
    vendored
        .split_once("\n\n")
        .expect("the vendored file has a header, a blank line, then the fixture")
}

#[cfg(test)]
mod case_list {
    use std::collections::BTreeMap;

    use serde::Deserialize;
    use sha2::{Digest as _, Sha256};

    use super::*;

    const VENDORED: &str = include_str!("../tests/fixtures/carrier-merge-cases.vendored");

    #[derive(Deserialize)]
    struct CaseList {
        version: u32,
        cases: Vec<Case>,
    }

    #[derive(Deserialize)]
    #[serde(rename_all = "camelCase")]
    struct Case {
        name: String,
        facts: CaseFacts,
        expect: Expect,
    }

    #[derive(Deserialize)]
    #[serde(rename_all = "camelCase")]
    struct CaseFacts {
        status: String,
        is_default_target: bool,
        patch_author: String,
        user: String,
        revisions: Vec<CaseRevision>,
        merge: CaseMerge,
        allowed: Vec<String>,
        branch_tip: Option<String>,
        canonical_tip: Option<String>,
        commits: BTreeMap<String, Vec<String>>,
        #[serde(default)]
        missing: Vec<String>,
        fetched: Option<CaseFetched>,
        scope: Option<String>,
        #[serde(default)]
        standing: BTreeMap<String, String>,
        #[serde(default)]
        merge_nodes: Vec<String>,
        #[serde(default)]
        is_author_new: bool,
        #[serde(default, rename = "writerStamps")]
        does_writer_stamp: bool,
        #[serde(default, rename = "secondNodeWaitOver")]
        is_second_node_wait_over: bool,
    }

    #[derive(Deserialize)]
    #[serde(untagged)]
    enum CaseStamp {
        Node { nid: String },
        Newer(String),
    }

    #[derive(Deserialize)]
    #[serde(rename_all = "camelCase")]
    struct CaseRevision {
        id: String,
        author: String,
        head: String,
        #[serde(default)]
        is_redacted: bool,
        stamp: Option<CaseStamp>,
        #[serde(default)]
        is_in_user_history: bool,
    }

    #[derive(Deserialize)]
    struct CaseMerge {
        revision: String,
        commit: String,
        signer: String,
        stamp: Option<CaseStamp>,
    }

    #[derive(Deserialize)]
    #[serde(rename_all = "camelCase")]
    struct CaseFetched {
        #[serde(default)]
        revisions: Vec<CaseRevision>,
        reached_node: Option<bool>,
    }

    #[derive(Deserialize, Debug, PartialEq)]
    #[serde(rename_all = "camelCase")]
    struct Expect {
        verdict: String,
        reason: Option<String>,
        newer_revision: Option<String>,
    }

    struct Graph<'a> {
        commits: &'a BTreeMap<String, Vec<String>>,
        missing: &'a [String],
    }

    impl Objects<String> for Graph<'_> {
        type Error = std::convert::Infallible;

        fn has_commit(&self, oid: &String) -> Result<bool, Self::Error> {
            Ok(!self.missing.contains(oid))
        }

        fn is_ancestor(&self, ancestor: &String, head: &String) -> Result<bool, Self::Error> {
            let mut queue = vec![head.clone()];
            while let Some(oid) = queue.pop() {
                if oid == *ancestor {
                    return Ok(true);
                }
                queue.extend(self.commits.get(&oid).into_iter().flatten().cloned());
            }
            Ok(false)
        }
    }

    fn stamp(case: Option<&CaseStamp>) -> Option<Stamp<String>> {
        match case? {
            CaseStamp::Node { nid } => Some(Stamp::Node(nid.clone())),
            CaseStamp::Newer(word) if word == "newer" => Some(Stamp::Newer),
            CaseStamp::Newer(other) => panic!("unknown stamp {other}"),
        }
    }

    fn revision(case: &CaseRevision) -> Revision<String, String, String> {
        Revision {
            id: case.id.clone(),
            author: case.author.clone(),
            head: case.head.clone(),
            liveness: if case.is_redacted {
                Liveness::Redacted
            } else {
                Liveness::Live
            },
            stamp: stamp(case.stamp.as_ref()),
            is_in_user_history: case.is_in_user_history,
        }
    }

    fn split(vendored: &str) -> (&str, &str) {
        vendored_body(vendored)
    }

    fn header_sha256(header: &str) -> &str {
        header
            .lines()
            .find_map(|line| line.strip_prefix("sha256: "))
            .expect("the header names the case list's sha256")
    }

    fn run(case: &Case) -> Expect {
        let facts = &case.facts;
        let status = match facts.status.as_str() {
            "draft" => Status::Draft,
            "open" => Status::Open,
            "archived" => Status::Archived,
            "merged" => Status::Merged,
            other => panic!("{}: unknown status {other}", case.name),
        };
        let judged = Facts {
            status,
            target: if facts.is_default_target {
                Target::Default
            } else {
                Target::Other
            },
            patch_author: facts.patch_author.clone(),
            user: facts.user.clone(),
            revisions: facts.revisions.iter().map(revision).collect(),
            merge: Merge {
                revision: facts.merge.revision.clone(),
                commit: facts.merge.commit.clone(),
                signer: facts.merge.signer.clone(),
                stamp: stamp(facts.merge.stamp.as_ref()),
            },
            standing: facts
                .standing
                .iter()
                .map(|(nid, standing)| {
                    let standing = match standing.as_str() {
                        "live" => Standing::Live,
                        "paused" => Standing::Paused,
                        "not-added" => Standing::NotAdded,
                        "forgotten" => Standing::Forgotten,
                        "reported" => Standing::Reported,
                        other => panic!("{}: unknown standing {other}", case.name),
                    };
                    (nid.clone(), standing)
                })
                .collect(),
            merge_nodes: facts.merge_nodes.clone(),
            is_author_new: facts.is_author_new,
            does_writer_stamp: facts.does_writer_stamp,
            is_second_node_wait_over: facts.is_second_node_wait_over,
            allowed: facts.allowed.clone(),
            branch_tip: facts.branch_tip.clone(),
            canonical_tip: facts.canonical_tip.clone(),
        };
        let scope = match facts.scope.as_deref() {
            None | Some("all") => Scope::All,
            Some("followed") => Scope::Followed,
            Some(other) => panic!("{}: unknown scope {other}", case.name),
        };
        let fetch = match &facts.fetched {
            Some(CaseFetched {
                reached_node: Some(false),
                ..
            }) => Fetch::NoNode,
            Some(fetched) => Fetch::Reached(fetched.revisions.iter().map(revision).collect()),
            None => Fetch::Reached(Vec::new()),
        };
        let graph = Graph {
            commits: &facts.commits,
            missing: &facts.missing,
        };
        let verdict = match judge_carried(scope, fetch, judged, &graph) {
            Ok(verdict) => verdict,
            Err(never) => match never {},
        };
        match verdict {
            Verdict::Push => expect("push", None, None),
            Verdict::UpToDate => expect("up-to-date", None, None),
            Verdict::Wait(wait) => expect("wait", Some(wait.name()), None),
            Verdict::Refuse(refusal) => {
                let newer = match &refusal {
                    Refusal::NewerRevision(id) => Some(id.clone()),
                    _ => None,
                };
                expect("refuse", Some(refusal.name()), newer)
            }
        }
    }

    fn expect(verdict: &str, reason: Option<&str>, newer_revision: Option<String>) -> Expect {
        Expect {
            verdict: verdict.to_owned(),
            reason: reason.map(str::to_owned),
            newer_revision,
        }
    }

    #[test]
    fn every_vendored_fixture_matches_the_sha256_its_header_names() {
        for vendored in [
            VENDORED,
            include_str!("../tests/fixtures/node-stamp-vectors.vendored"),
            include_str!("../tests/fixtures/report-vectors.vendored"),
        ] {
            let (header, body) = split(vendored);
            let actual = format!("{:x}", Sha256::digest(body.as_bytes()));
            assert_eq!(
                header_sha256(header),
                actual,
                "{header}: changed without its header, so re-vendor it with `just vendor-cases`"
            );
        }
    }

    #[test]
    fn every_shared_case_gets_the_verdict_the_case_list_expects() {
        let (_, body) = split(VENDORED);
        let list: CaseList = serde_json::from_str(body).expect("the case list is valid JSON");
        assert_eq!(list.version, 1);
        let failures: Vec<String> = list
            .cases
            .iter()
            .filter_map(|case| {
                let got = run(case);
                (got != case.expect)
                    .then(|| format!("{}: expected {:?}, got {got:?}", case.name, case.expect))
            })
            .collect();
        assert!(failures.is_empty(), "{}", failures.join("\n"));
        assert_eq!(
            list.cases.len(),
            71,
            "a case was added or lost: check the run above"
        );
    }
}

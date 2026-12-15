//! The carrier merge rule (carrier merge spec, CM-3), the same rule Grove's `carrierMerge.ts`
//! runs.

/// A patch's lifecycle as the rule reads it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Status {
    Draft,
    Open,
    Archived,
    Merged,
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
    #[cfg_attr(
        not(test),
        expect(
            dead_code,
            reason = "heartwood's Patch::revisions leaves a redacted revision out, which the rule reads as withdrawn too"
        )
    )]
    Redacted,
}

/// A revision as the rule reads it, in the patch's revision order.
#[derive(Debug, Clone)]
pub struct Revision<P, O> {
    pub id: O,
    pub author: P,
    /// The revision's head commit.
    pub head: O,
    pub liveness: Liveness,
}

/// The signed intent: merge `revision` at `commit`, signed by `signer`.
#[derive(Debug, Clone)]
pub struct Merge<P, O> {
    pub revision: O,
    pub commit: O,
    pub signer: P,
}

/// The public facts one carried merge is judged on.
#[derive(Debug, Clone)]
pub struct Facts<P, O> {
    pub status: Status,
    pub target: Target,
    pub patch_author: P,
    /// The merging user, whose branch the merge is pushed to.
    pub user: P,
    /// Every revision in the patch's order, a redacted one marked.
    pub revisions: Vec<Revision<P, O>>,
    pub merge: Merge<P, O>,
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

    /// Whether `ancestor` is `head` or in its history. Both are held.
    fn is_ancestor(&self, ancestor: &O, head: &O) -> Result<bool, Self::Error>;
}

/// Why a carried merge can never be pushed as signed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Refusal<O> {
    NotUser,
    Archived,
    Merged,
    NotDefaultTarget,
    Withdrawn,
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
    UnlistedCarrier,
    ScopeFollowed,
    NoFetch,
}

/// What the rule says of a carried merge.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Verdict<O> {
    Push,
    /// The user's branch already holds the commit, so the merge counts with nothing to push.
    Held,
    Wait(Wait),
    Refuse(Refusal<O>),
}

/// Whether the writing node lists the carrier whose namespace published the merge.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Listing {
    Listed,
    Unlisted,
}

/// The seeding scope the writing node applies to the repo.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Scope {
    All,
    Followed,
}

/// The fetch before the push: the revisions it brought, or that it reached no node.
#[derive(Debug, Clone)]
pub enum Fetch<P, O> {
    Reached(Vec<Revision<P, O>>),
    NoNode,
}

/// The executor's own conditions, judged before any fetch, the first failing one deciding.
pub fn judge_before_fetch(listing: Listing, scope: Scope) -> Option<Wait> {
    if listing == Listing::Unlisted {
        return Some(Wait::UnlistedCarrier);
    }
    if scope == Scope::Followed {
        return Some(Wait::ScopeFollowed);
    }
    None
}

/// Judges a carried merge as an executor does: its own conditions, then the fetch, then CM-3
/// on the facts with the fetched revisions appended.
pub fn judge_carried<P, O, X>(
    listing: Listing,
    scope: Scope,
    fetch: Fetch<P, O>,
    mut facts: Facts<P, O>,
    objects: &X,
) -> Result<Verdict<O>, X::Error>
where
    P: PartialEq,
    O: PartialEq + Clone,
    X: Objects<O>,
{
    if let Some(wait) = judge_before_fetch(listing, scope) {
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

/// The only revision whose carried merge may be pushed: the newest live one by the patch's
/// author or by the merging user, as heartwood's `Patch::latest_by` for either key, whichever
/// comes later.
pub fn latest_revision<'a, P: PartialEq, O>(
    revisions: &'a [Revision<P, O>],
    patch_author: &P,
    user: &P,
) -> Option<&'a Revision<P, O>> {
    revisions.iter().rev().find(|revision| {
        revision.liveness == Liveness::Live
            && (revision.author == *patch_author || revision.author == *user)
    })
}

/// Judges one carried merge by CM-3, rule by rule, the first failing rule deciding.
pub fn judge<P, O, X>(facts: &Facts<P, O>, objects: &X) -> Result<Verdict<O>, X::Error>
where
    P: PartialEq,
    O: PartialEq + Clone,
    X: Objects<O>,
{
    let merge = &facts.merge;
    // `carried::find` already keeps only the user's Merges, so this answers only the shared
    // case list, which Grove's prediction also runs
    if merge.signer != facts.user {
        return Ok(Verdict::Refuse(Refusal::NotUser));
    }
    match facts.status {
        Status::Archived => return Ok(Verdict::Refuse(Refusal::Archived)),
        Status::Merged => return Ok(Verdict::Refuse(Refusal::Merged)),
        Status::Draft | Status::Open => {}
    }
    if facts.target == Target::Other {
        return Ok(Verdict::Refuse(Refusal::NotDefaultTarget));
    }
    let Some(signed) = facts
        .revisions
        .iter()
        .find(|revision| revision.id == merge.revision && revision.liveness == Liveness::Live)
    else {
        return Ok(Verdict::Refuse(Refusal::Withdrawn));
    };
    if let Some(latest) = latest_revision(&facts.revisions, &facts.patch_author, &facts.user)
        && latest.id != signed.id
    {
        return Ok(Verdict::Refuse(Refusal::NewerRevision(latest.id.clone())));
    }
    if merge.commit != signed.head {
        return Ok(Verdict::Refuse(Refusal::NotHead));
    }
    if !facts.allowed.contains(&facts.user) {
        return Ok(Verdict::Refuse(Refusal::NotAllowed));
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
    // Held is asked first and only of the user's branch, so a branch already at the commit is
    // not pushed again, which would move nothing and retry forever
    if let Some(tip) = &facts.branch_tip
        && objects.is_ancestor(&merge.commit, tip)?
    {
        return Ok(Verdict::Held);
    }
    if objects.is_ancestor(base, &merge.commit)? {
        return Ok(Verdict::Push);
    }
    // With no branch, a push creates it with no fast-forward check (radicle-remote-helper push.rs,
    // `push_ref`), so a merge whose commit the canonical head already holds is pushed too
    if facts.branch_tip.is_none() && objects.is_ancestor(&merge.commit, base)? {
        return Ok(Verdict::Push);
    }
    Ok(Verdict::Refuse(Refusal::NotFastForward))
}

impl<O> Refusal<O> {
    /// The reason as the shared case list and the log spell it.
    pub fn name(&self) -> &'static str {
        match self {
            Refusal::NotUser => "not-user",
            Refusal::Archived => "archived",
            Refusal::Merged => "merged",
            Refusal::NotDefaultTarget => "not-default-target",
            Refusal::Withdrawn => "withdrawn",
            Refusal::NewerRevision(_) => "newer-revision",
            Refusal::NotHead => "not-head",
            Refusal::NotAllowed => "not-allowed",
            Refusal::NotFastForward => "not-fast-forward",
        }
    }
}

impl Wait {
    /// The reason as the shared case list and the log spell it.
    pub fn name(self) -> &'static str {
        match self {
            Wait::MissingCommit => "missing-commit",
            Wait::NoBase => "no-base",
            Wait::UnlistedCarrier => "unlisted-carrier",
            Wait::ScopeFollowed => "scope-followed",
            Wait::NoFetch => "no-fetch",
        }
    }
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
        carrier: Option<String>,
    }

    #[derive(Deserialize)]
    #[serde(rename_all = "camelCase")]
    struct CaseRevision {
        id: String,
        author: String,
        head: String,
        #[serde(default)]
        is_redacted: bool,
    }

    #[derive(Deserialize)]
    struct CaseMerge {
        revision: String,
        commit: String,
        signer: String,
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

    fn revision(case: &CaseRevision) -> Revision<String, String> {
        Revision {
            id: case.id.clone(),
            author: case.author.clone(),
            head: case.head.clone(),
            liveness: if case.is_redacted {
                Liveness::Redacted
            } else {
                Liveness::Live
            },
        }
    }

    /// Splits the vendored file into its header lines and the case list's exact bytes.
    fn split(vendored: &str) -> (&str, &str) {
        vendored
            .split_once("\n\n")
            .expect("the vendored file has a header, a blank line, then the case list")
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
            },
            allowed: facts.allowed.clone(),
            branch_tip: facts.branch_tip.clone(),
            canonical_tip: facts.canonical_tip.clone(),
        };
        let listing = match facts.carrier.as_deref() {
            None | Some("listed") => Listing::Listed,
            Some("unlisted") => Listing::Unlisted,
            Some(other) => panic!("{}: unknown carrier {other}", case.name),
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
        let verdict = match judge_carried(listing, scope, fetch, judged, &graph) {
            Ok(verdict) => verdict,
            Err(never) => match never {},
        };
        match verdict {
            // Grove's vendored case list still names this verdict by Grove's word, kept until
            // Grove renames it. ci/messages.sh allows this one line and that file.
            Verdict::Push => expect("land", None, None),
            Verdict::Held => expect("held", None, None),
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
    fn the_vendored_case_list_matches_the_sha256_its_header_names() {
        let (header, body) = split(VENDORED);
        let actual = format!("{:x}", Sha256::digest(body.as_bytes()));
        assert_eq!(
            header_sha256(header),
            actual,
            "the case list changed without its header: re-vendor it with `just vendor-cases`"
        );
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
            33,
            "a case was added or lost: check the run above"
        );
    }
}

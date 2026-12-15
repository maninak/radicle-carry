//! Finding carried merges in storage and reading the facts the rule judges them on.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};

use radicle::cob::change::Storage as _;
use radicle::cob::patch::{self, PatchId, RevisionId};
use radicle::cob::store::access::ReadOnly;
use radicle::cob::{EntryId, Op};
use radicle::crypto::PublicKey;
use radicle::git::Oid;
use radicle::git::fmt::Qualified;
use radicle::node::NodeId;
use radicle::storage::ReadRepository as _;
use radicle::storage::git::Repository;

use crate::error::{Context as _, Error};
use crate::rule;

const PATCH_REFS: &str = "refs/cobs/xyz.radicle.patch";

/// A patch Merge signed with the user's key, found in a listed carrier's namespace.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Carried {
    pub patch: PatchId,
    pub carrier: NodeId,
    /// The change that carries the Merge.
    pub entry: EntryId,
    pub revision: RevisionId,
    pub commit: Oid,
    pub signer: PublicKey,
    /// The change's commit time, in seconds since the epoch.
    pub timestamp: u64,
}

/// The patch ref a namespace holds for `patch`.
pub fn patch_ref(namespace: &PublicKey, patch: &PatchId) -> String {
    format!("refs/namespaces/{namespace}/{PATCH_REFS}/{patch}")
}

/// The patch refs `namespace` holds, by patch.
fn patch_refs(repo: &Repository, namespace: &PublicKey) -> Result<Vec<(PatchId, Oid)>, Error> {
    let glob = format!("refs/namespaces/{namespace}/{PATCH_REFS}/*");
    let mut refs = Vec::new();
    for reference in repo
        .backend
        .references_glob(&glob)
        .context("listing patch refs")?
    {
        let reference = reference.context("reading a patch ref")?;
        let (Ok(name), Some(target)) = (reference.name(), reference.target()) else {
            continue;
        };
        let Some(Ok(patch)) = name.rsplit('/').next().map(str::parse::<PatchId>) else {
            continue;
        };
        refs.push((patch, target.into()));
    }
    Ok(refs)
}

/// The changes reachable from `tip`, stopping at any in `stop`. A change that fails to load or
/// whose signature does not verify is skipped with its history, as heartwood prunes it.
fn walk(
    repo: &Repository,
    tip: Oid,
    stop: &HashSet<Oid>,
) -> Result<Vec<radicle::cob::Entry>, Error> {
    Ok(walk_unseen(repo, tip, stop, &mut HashSet::new()))
}

/// `walk`, also skipping every change in `seen` and adding the ones it visits to it.
fn walk_unseen(
    repo: &Repository,
    tip: Oid,
    stop: &HashSet<Oid>,
    seen: &mut HashSet<Oid>,
) -> Vec<radicle::cob::Entry> {
    let mut queue = vec![tip];
    let mut entries = Vec::new();
    while let Some(oid) = queue.pop() {
        if stop.contains(&oid) || !seen.insert(oid) {
            continue;
        }
        let Ok(entry) = repo.load(oid) else {
            continue;
        };
        if !entry.valid_signatures() || entry.type_name() != &*patch::TYPENAME {
            continue;
        }
        queue.extend(entry.parents.iter().copied());
        entries.push(entry);
    }
    entries
}

/// The change ids reachable from `tip`, for excluding what a ref held before a write.
pub fn reachable(repo: &Repository, tip: Option<Oid>) -> Result<HashSet<Oid>, Error> {
    let Some(tip) = tip else {
        return Ok(HashSet::new());
    };
    Ok(walk(repo, tip, &HashSet::new())?
        .into_iter()
        .map(|entry| *entry.id())
        .collect())
}

/// The Merges signed by `user` among `entries`, as (entry, revision, commit, timestamp).
fn merges_by(
    entries: &[radicle::cob::Entry],
    user: &PublicKey,
) -> Vec<(EntryId, RevisionId, Oid, u64)> {
    let mut merges = Vec::new();
    for entry in entries.iter().filter(|entry| entry.author() == user) {
        let Ok(op) = Op::<patch::Action>::try_from(entry) else {
            continue;
        };
        for action in op.actions.iter() {
            if let patch::Action::Merge { revision, commit } = action {
                merges.push((*entry.id(), *revision, *commit, entry.timestamp));
            }
        }
    }
    merges
}

/// The user's newest Merge of each patch in `carrier`'s namespace, as heartwood keeps one
/// Merge per author. The history of every `forgotten` carrier's ref of that patch is not looked
/// at, so a Merge a forgotten carrier published is not pushed through a listed one's history.
///
/// Also returns the Merges that only the forgotten history kept out, so a Merge the user
/// signed on a listed carrier that a forgotten one had already seen does not drop out without a
/// word. `stops` caches each patch's forgotten history across the carriers of one pass.
pub fn find(
    repo: &Repository,
    carrier: &NodeId,
    user: &PublicKey,
    forgotten: &[NodeId],
    stops: &mut HashMap<PatchId, HashSet<Oid>>,
) -> Result<Found, Error> {
    let mut newest: BTreeMap<PatchId, Carried> = BTreeMap::new();
    let mut held_back = Vec::new();
    for (patch, tip) in patch_refs(repo, carrier)? {
        let stop = match stops.get(&patch) {
            Some(stop) => stop,
            None => {
                let stop = forgotten_changes(repo, &patch, forgotten)?;
                stops.entry(patch).or_insert(stop)
            }
        };
        let entries = walk(repo, tip, stop)?;
        let merges = merges_by(&entries, user);
        if !stop.is_empty() {
            let kept: HashSet<EntryId> = merges.iter().map(|merge| merge.0).collect();
            let all = walk(repo, tip, &HashSet::new())?;
            held_back.extend(
                merges_by(&all, user)
                    .into_iter()
                    .filter(|merge| !kept.contains(&merge.0))
                    .map(|(entry, revision, commit, timestamp)| Carried {
                        patch,
                        carrier: *carrier,
                        entry,
                        revision,
                        commit,
                        signer: *user,
                        timestamp,
                    }),
            );
        }
        for (entry, revision, commit, timestamp) in merges {
            let carried = Carried {
                patch,
                carrier: *carrier,
                entry,
                revision,
                commit,
                signer: *user,
                timestamp,
            };
            let is_newest = match newest.get(&patch) {
                Some(known) => is_newer(repo, &carried, known)?,
                None => true,
            };
            if is_newest {
                newest.insert(patch, carried);
            }
        }
    }
    Ok(Found {
        merges: newest.into_values().collect(),
        held_back,
    })
}

/// What `find` read from one carrier's namespace.
pub struct Found {
    /// The newest Merge of each patch.
    pub merges: Vec<Carried>,
    /// Merges reachable only through a forgotten carrier's history.
    pub held_back: Vec<Carried>,
}

/// Every namespace's patch refs in the repo, by patch.
fn every_patch_ref(repo: &Repository) -> Result<BTreeMap<PatchId, Vec<(NodeId, Oid)>>, Error> {
    let mut refs: BTreeMap<PatchId, Vec<(NodeId, Oid)>> = BTreeMap::new();
    for reference in repo
        .backend
        .references_glob(&format!("refs/namespaces/*/{PATCH_REFS}/*"))
        .context("listing patch refs")?
    {
        let reference = reference.context("reading a patch ref")?;
        let (Ok(name), Some(target)) = (reference.name(), reference.target()) else {
            continue;
        };
        let mut parts = name.trim_start_matches("refs/namespaces/").splitn(2, '/');
        let (Some(Ok(namespace)), Some(Ok(patch))) = (
            parts.next().map(str::parse::<NodeId>),
            name.rsplit('/').next().map(str::parse::<PatchId>),
        ) else {
            continue;
        };
        refs.entry(patch)
            .or_default()
            .push((namespace, target.into()));
    }
    Ok(refs)
}

/// What `find_unlisted` read last time, so a patch whose refs did not move is not walked again
/// on every pass.
#[derive(Default)]
pub struct UnlistedMemo {
    known: BTreeSet<NodeId>,
    patches: HashMap<PatchId, Read>,
}

/// One patch's refs as read, and the unlisted Merge found behind them.
type Read = (Vec<(NodeId, Oid)>, Option<Carried>);

/// The user's newest Merge of each patch that only namespaces in no list hold, never pushed and
/// read only for `rad carry status` (CM-12). `known` is every listed and forgotten carrier. The
/// history the user's own patch ref or a forgotten carrier's holds is not looked at.
///
/// A Merge's `carrier` is a namespace holding it: one whose patch ref points at the Merge
/// itself when there is one, as that is the node that published it, else the first that
/// reaches it, since every later change takes it as a parent wherever it was written.
pub fn find_unlisted(
    repo: &Repository,
    user: &PublicKey,
    known: &BTreeSet<NodeId>,
    forgotten: &[NodeId],
    memo: &mut UnlistedMemo,
) -> Result<Vec<Carried>, Error> {
    if memo.known != *known {
        memo.known = known.clone();
        memo.patches.clear();
    }
    let mut patches = HashMap::new();
    for (patch, tips) in every_patch_ref(repo)? {
        let merge = match memo.patches.remove(&patch) {
            Some((read, merge)) if read == tips => merge,
            _ => unlisted_merge(repo, user, &patch, &tips, known, forgotten)?,
        };
        patches.insert(patch, (tips, merge));
    }
    memo.patches = patches;
    Ok(memo
        .patches
        .values()
        .filter_map(|(_, merge)| merge.clone())
        .collect())
}

fn unlisted_merge(
    repo: &Repository,
    user: &PublicKey,
    patch: &PatchId,
    tips: &[(NodeId, Oid)],
    known: &BTreeSet<NodeId>,
    forgotten: &[NodeId],
) -> Result<Option<Carried>, Error> {
    let mut carriers: Vec<(NodeId, Oid)> = tips
        .iter()
        .filter(|(nid, _)| nid != user && !known.contains(nid))
        .copied()
        .collect();
    if carriers.is_empty() {
        return Ok(None);
    }
    let own = tips
        .iter()
        .find(|(nid, _)| nid == user)
        .map(|(_, tip)| *tip);
    let mut stop = reachable(repo, own)?;
    stop.extend(forgotten_changes(repo, patch, forgotten)?);
    // A namespace whose tip is the user's Merge published it, so it walks first and is named
    let publishes = |tip: Oid| {
        repo.load(tip)
            .is_ok_and(|entry| !merges_by(std::slice::from_ref(&entry), user).is_empty())
    };
    carriers.sort_by_cached_key(|(nid, tip)| (!publishes(*tip), *nid));
    let mut seen = HashSet::new();
    let mut newest: Option<Carried> = None;
    for (nid, tip) in carriers {
        let entries = walk_unseen(repo, tip, &stop, &mut seen);
        for (entry, revision, commit, timestamp) in merges_by(&entries, user) {
            let carried = Carried {
                patch: *patch,
                carrier: nid,
                entry,
                revision,
                commit,
                signer: *user,
                timestamp,
            };
            let is_newest = match &newest {
                Some(known) => is_newer(repo, &carried, known)?,
                None => true,
            };
            if is_newest {
                newest = Some(carried);
            }
        }
    }
    Ok(newest)
}

/// The changes reachable from any `forgotten` carrier's ref of `patch`.
fn forgotten_changes(
    repo: &Repository,
    patch: &PatchId,
    forgotten: &[NodeId],
) -> Result<HashSet<Oid>, Error> {
    let mut changes = HashSet::new();
    for nid in forgotten {
        let tip = match repo.backend.refname_to_id(&patch_ref(nid, patch)) {
            Ok(oid) => Some(oid.into()),
            Err(err) if err.code() == radicle::git::raw::ErrorCode::NotFound => None,
            Err(err) => return Err(err).context("reading a forgotten carrier's patch ref"),
        };
        changes.extend(reachable(repo, tip)?);
    }
    Ok(changes)
}

/// Whether Merge `a` came after Merge `b`: `b` is in `a`'s history, or neither is in the
/// other's and `a` sorts later by (timestamp, change id). The timestamp is unsigned, so it
/// only orders two changes that did not see each other.
pub fn is_newer(repo: &Repository, a: &Carried, b: &Carried) -> Result<bool, Error> {
    if a.entry == b.entry {
        return Ok(false);
    }
    if reachable(repo, Some(a.entry))?.contains(&b.entry) {
        return Ok(true);
    }
    if reachable(repo, Some(b.entry))?.contains(&a.entry) {
        return Ok(false);
    }
    Ok((a.timestamp, a.entry) > (b.timestamp, b.entry))
}

/// Whether the changes `user`'s patch ref gained since `before` hold a Merge by `user` of
/// `revision` (CM-10's second check).
pub fn wrote_merge(
    repo: &Repository,
    user: &PublicKey,
    patch: &PatchId,
    revision: &RevisionId,
    before: &HashSet<Oid>,
) -> Result<bool, Error> {
    let Ok(tip) = repo.backend.refname_to_id(&patch_ref(user, patch)) else {
        return Ok(false);
    };
    let gained = walk(repo, tip.into(), before)?;
    Ok(merges_by(&gained, user)
        .iter()
        .any(|(_, merged, _, _)| merged == revision))
}

/// How the log names a carried merge: the patch title and the revision's number in it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct About {
    pub title: String,
    /// The repository's name, `None` when its identity carries none.
    pub repo: Option<String>,
    /// The signed revision's 1-based place in the patch, `None` once it is gone.
    pub revision: Option<usize>,
    /// Why the repo's canonical head could not be computed, when it could not.
    pub canonical_error: Option<String>,
    /// The repo's default branch without `refs/heads/`, as its identity names it.
    pub branch: String,
}

/// The facts the rule judges a carried merge on, and how the log names it.
pub type Judged = (rule::Facts<PublicKey, Oid>, About);

/// The facts the rule judges `carried` on, or `None` when the patch no longer evaluates.
pub fn facts(repo: &Repository, carried: &Carried) -> Result<Option<Judged>, Error> {
    let doc = repo.identity_doc().context("reading the identity")?.doc;
    let branch = doc
        .default_branch()
        .context("reading the default branch")?
        .to_owned();
    let patches = patch::Patches::open(repo, ReadOnly).context("opening patches")?;
    let Some(patch) = patches.get(&carried.patch).context("reading the patch")? else {
        return Ok(None);
    };
    let status = match patch.state() {
        patch::State::Draft => rule::Status::Draft,
        patch::State::Open { .. } => rule::Status::Open,
        patch::State::Archived => rule::Status::Archived,
        patch::State::Merged { .. } => rule::Status::Merged,
    };
    let target = if patch
        .is_targeted_by(&doc, &branch)
        .context("reading the patch target")?
    {
        rule::Target::Default
    } else {
        rule::Target::Other
    };
    // heartwood's Merge authorization: the default branch rule's allowed set, if readable
    let allowed = doc
        .canonical_refs()
        .ok()
        .and_then(|crefs| {
            crefs
                .rules()
                .matches(&branch)
                .next()
                .map(|(_, rule)| rule.allowed().iter().map(|did| *did.as_key()).collect())
        })
        .unwrap_or_default();
    let revisions = patch
        .revisions()
        .map(|(id, revision)| rule::Revision {
            id: id.into_inner(),
            author: *revision.author().id().as_key(),
            head: revision.head(),
            liveness: rule::Liveness::Live,
        })
        .collect();
    let (canonical_tip, canonical_error) = match repo.canonical_head() {
        Ok((_, oid)) => (Some(oid), None),
        Err(err) => (None, Some(err.to_string())),
    };
    let about = About {
        canonical_error,
        branch: branch
            .as_str()
            .strip_prefix("refs/heads/")
            .unwrap_or(branch.as_str())
            .to_owned(),
        title: patch.title().to_owned(),
        repo: doc.project().ok().map(|project| project.name().to_owned()),
        revision: patch
            .revisions()
            .position(|(id, _)| id == carried.revision)
            .map(|index| index + 1),
    };
    let facts = rule::Facts {
        status,
        target,
        patch_author: *patch.author().id().as_key(),
        user: carried.signer,
        revisions,
        merge: rule::Merge {
            revision: carried.revision.into_inner(),
            commit: carried.commit,
            signer: carried.signer,
        },
        allowed,
        branch_tip: branch_tip(repo, &carried.signer, &branch)?,
        canonical_tip,
    };
    Ok(Some((facts, about)))
}

/// The user's default branch, peeled to its commit as heartwood's push reads it.
pub fn branch_tip(
    repo: &Repository,
    user: &PublicKey,
    branch: &Qualified,
) -> Result<Option<Oid>, Error> {
    let name = format!("refs/namespaces/{user}/{branch}");
    match repo.backend.find_reference(&name) {
        Ok(reference) => Ok(Some(
            reference
                .peel_to_commit()
                .context("peeling the user's branch")?
                .id()
                .into(),
        )),
        Err(err) if err.code() == radicle::git::raw::ErrorCode::NotFound => Ok(None),
        Err(err) => Err(err).context("reading the user's branch"),
    }
}

/// Storage as the rule's object reads.
pub struct Objects<'a>(pub &'a Repository);

impl rule::Objects<Oid> for Objects<'_> {
    type Error = Error;

    fn has_commit(&self, oid: &Oid) -> Result<bool, Error> {
        match self.0.backend.find_commit((*oid).into()) {
            Ok(_) => Ok(true),
            Err(err) if err.code() == radicle::git::raw::ErrorCode::NotFound => Ok(false),
            Err(err) => Err(err).context("reading a commit"),
        }
    }

    fn is_ancestor(&self, ancestor: &Oid, head: &Oid) -> Result<bool, Error> {
        if ancestor == head {
            return Ok(true);
        }
        self.0
            .backend
            .graph_descendant_of((*head).into(), (*ancestor).into())
            .context("walking the commit graph")
    }
}

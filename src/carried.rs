//! Finding carried merges in storage and reading the facts the rule judges them on.

use std::collections::{BTreeMap, BTreeSet, HashSet};

use radicle::cob::change::Storage as _;
use radicle::cob::patch::{self, PatchId, RevisionId};
use radicle::cob::store::access::ReadOnly;
use radicle::cob::{EntryId, Op};
use radicle::crypto::PublicKey;
use radicle::git::Oid;
use radicle::git::fmt::Qualified;
use radicle::identity::RepoId;
use radicle::node::NodeId;
use radicle::storage::ReadRepository as _;
use radicle::storage::git::Repository;

use crate::error::{Context as _, Error};
use crate::rule;
use crate::stamp;

const PATCH_REFS: &str = "refs/cobs/xyz.radicle.patch";

/// A patch Merge signed with the user's key, found in any namespace's history of the patch.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Carried {
    pub patch: PatchId,
    /// The change that carries the Merge. Of identical Merges, the first by change id.
    pub entry: EntryId,
    pub revision: RevisionId,
    pub commit: Oid,
    pub signer: PublicKey,
    /// The change's commit time, in seconds since the epoch.
    pub timestamp: u64,
    /// The node the change's stamp names, `None` when it has none that verifies.
    pub stamp: Option<rule::Stamp<NodeId>>,
    /// Why a stamp the change carries does not count, for the log.
    pub bad_stamp: Option<String>,
    /// Whether `add` set this change aside when it lifted its node's pause, so it is never
    /// pushed. Merging again writes a new change, which is judged as usual.
    pub is_set_aside: bool,
}

impl Carried {
    /// The node the Merge's stamp names, when one verifies.
    pub fn node(&self) -> Option<NodeId> {
        match self.stamp {
            Some(rule::Stamp::Node(nid)) => Some(nid),
            _ => None,
        }
    }

    /// What the Merge asks, by which the executor tracks it: the revision, the commit and the
    /// node. Two changes asking the same are one merge, so a replay of one is not a second.
    pub fn intent(&self) -> String {
        let node = match &self.stamp {
            Some(rule::Stamp::Node(nid)) => nid.to_human(),
            Some(rule::Stamp::Newer) => "newer".to_owned(),
            None => "none".to_owned(),
        };
        format!("{}/{}/{node}", self.revision, self.commit)
    }

    /// `<RID>/<patch>/<revision>/<commit>/<node>`, the key `firstSeen` and the set-aside list
    /// use. Every change asking the same shares it, so a re-commit of a set-aside Merge (the
    /// stamp binds the content, not the parents) is set aside too.
    pub fn key(&self, rid: RepoId) -> String {
        format!("{rid}/{}/{}", self.patch, self.intent())
    }
}

/// The patch ref a namespace holds for `patch`.
pub fn patch_ref(namespace: &PublicKey, patch: &PatchId) -> String {
    format!("refs/namespaces/{namespace}/{PATCH_REFS}/{patch}")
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

/// Every namespace's patch refs in the repo, by patch.
pub fn every_patch_ref(repo: &Repository) -> Result<BTreeMap<PatchId, Vec<(NodeId, Oid)>>, Error> {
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

/// Every Merge `user` signed in the repo, from every namespace's tips of every patch, each
/// with the stamp of its change. None is folded per author or per node, because the stamp binds
/// a change's content and not its parents or time, so a holder of the user's key can replay a
/// live node's older Merge with a later time and hide that node's newer one behind it.
///
/// An unstamped Merge the user's own history holds is left out, because the Radicle CLI on
/// this node wrote it, being unable to stamp, or this node already took it in.
///
/// A stamp that cannot be read yet, its object not arrived, is an error for that Merge alone,
/// pushed to `errors`, and the Merge is left out of this pass, never read as unstamped.
pub fn find_all(
    repo: &Repository,
    user: &PublicKey,
    set_aside: &BTreeSet<String>,
    errors: &mut Vec<String>,
) -> Result<Vec<Carried>, Error> {
    let rid = repo.id;
    let mut found = BTreeMap::new();
    for (patch, tips) in every_patch_ref(repo)? {
        let own = tips
            .iter()
            .find(|(nid, _)| nid == user)
            .map(|(_, tip)| *tip);
        let own = reachable(repo, own)?;
        let mut seen = HashSet::new();
        for (_, tip) in &tips {
            let entries = walk_unseen(repo, *tip, &HashSet::new(), &mut seen);
            for (entry, revision, commit, timestamp) in merges_by(&entries, user) {
                let read = stamp::read(&repo.backend, rid, patch::TYPENAME.as_str(), *patch, entry);
                let (stamp, bad_stamp) = match read {
                    Ok(stamp::Read::Node(nid)) => (Some(rule::Stamp::Node(nid)), None),
                    Ok(stamp::Read::Newer) => (Some(rule::Stamp::Newer), None),
                    Ok(stamp::Read::Unstamped) => (None, None),
                    Ok(stamp::Read::Bad { reason, claims }) => {
                        let claims = claims
                            .map(|nid| format!(", claiming node {nid}"))
                            .unwrap_or_default();
                        (None, Some(format!("{reason}{claims}")))
                    }
                    Err(err) => {
                        errors.push(format!(
                            "{rid}: the stamp of Merge {entry} of patch {patch} cannot be read yet, so it waits: {err}"
                        ));
                        continue;
                    }
                };
                if stamp.is_none() && own.contains(&entry) {
                    continue;
                }
                let mut carried = Carried {
                    patch,
                    entry,
                    revision,
                    commit,
                    signer: *user,
                    timestamp,
                    stamp,
                    bad_stamp,
                    is_set_aside: false,
                };
                carried.is_set_aside = set_aside.contains(&carried.key(rid));
                // The first change by id stands for every change asking the same
                found
                    .entry((patch, carried.intent()))
                    .and_modify(|known: &mut Carried| {
                        if carried.entry < known.entry {
                            *known = carried.clone();
                        }
                    })
                    .or_insert(carried);
            }
        }
    }
    Ok(found.into_values().collect())
}

/// Whether the changes `user`'s patch ref gained since `before` hold a Merge by `user` of
/// `revision`, the second check after a push.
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
    /// Reads that fell back to the stricter answer, for the log.
    pub notes: Vec<String>,
}

/// What the executor knows of a Merge beyond storage.
pub struct Context {
    /// Where each of the user's nodes stands.
    pub standing: BTreeMap<NodeId, rule::Standing>,
    /// The nodes stamping the user's Merges of the same revision.
    pub merge_nodes: Vec<NodeId>,
    /// Whether this node has held the Merge a day by its own clock.
    pub is_second_node_wait_over: bool,
}

/// The facts the rule judges a carried merge on, and how the log names it.
pub type Judged = (rule::Facts<PublicKey, Oid, NodeId>, About);

/// The facts the rule judges `carried` on, or `None` when the patch no longer evaluates.
pub fn facts(
    repo: &Repository,
    carried: &Carried,
    context: Context,
) -> Result<Option<Judged>, Error> {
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
    let user = carried.signer;
    let user_history = reachable(repo, ref_oid(repo, &patch_ref(&user, &carried.patch))?)?;
    let mut notes = Vec::new();
    let mut revisions = Vec::new();
    for (id, revision) in patch.revisions() {
        let author = *revision.author().id().as_key();
        let change = id.into_inner();
        // Only the user's revisions are judged by their node, since another author's node is
        // not the user's to stop. A revision's id is the change that opened it
        let stamp = if author == user {
            let read = stamp::read(
                &repo.backend,
                repo.id,
                patch::TYPENAME.as_str(),
                *carried.patch,
                change,
            )
            .context("reading a revision's node stamp")?;
            match read {
                stamp::Read::Node(nid) => Some(rule::Stamp::Node(nid)),
                stamp::Read::Newer => Some(rule::Stamp::Newer),
                stamp::Read::Unstamped => None,
                stamp::Read::Bad { reason, claims } => {
                    notes.push(format!(
                        "the stamp of revision {change} does not count: {reason}{}",
                        claims
                            .map(|nid| format!(", claiming node {nid}"))
                            .unwrap_or_default()
                    ));
                    None
                }
            }
        } else {
            None
        };
        revisions.push(rule::Revision {
            id: change,
            author,
            head: revision.head(),
            liveness: rule::Liveness::Live,
            stamp,
            is_in_user_history: author == user && user_history.contains(&change),
        });
    }
    let signed_author = revisions
        .iter()
        .find(|revision| revision.id == carried.revision.into_inner())
        .map(|revision| revision.author);
    let is_author_new = match signed_author {
        Some(author) if author != user => is_author_new(&doc, &patches, &author, &mut notes),
        _ => false,
    };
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
        notes,
    };
    let facts = rule::Facts {
        status,
        target,
        patch_author: *patch.author().id().as_key(),
        user,
        revisions,
        merge: rule::Merge {
            revision: carried.revision.into_inner(),
            commit: carried.commit,
            signer: carried.signer,
            stamp: carried.stamp.clone(),
        },
        standing: context.standing,
        merge_nodes: context.merge_nodes,
        is_author_new,
        // The Radicle CLI cannot stamp the changes this node writes
        does_writer_stamp: false,
        is_second_node_wait_over: context.is_second_node_wait_over,
        allowed,
        branch_tip: branch_tip(repo, &carried.signer, &branch)?,
        canonical_tip,
    };
    Ok(Some((facts, about)))
}

/// Whether `patch` is open or a draft, so a Merge of it can still be pushed.
pub fn is_open(repo: &Repository, patch: &PatchId) -> Result<bool, Error> {
    let patches = patch::Patches::open(repo, ReadOnly).context("opening patches")?;
    Ok(patches
        .get(patch)
        .context("reading a patch")?
        .is_some_and(|patch| {
            matches!(
                patch.state(),
                patch::State::Draft | patch::State::Open { .. }
            )
        }))
}

/// The user's revisions of open and draft patches that `node` stamped, as `R<n> "<title>"`, for
/// `report` and `status` to name what that node signed and nobody merged yet.
pub fn open_revisions_on(
    repo: &Repository,
    user: &PublicKey,
    node: &NodeId,
) -> Result<Vec<String>, Error> {
    let patches = patch::Patches::open(repo, ReadOnly).context("opening patches")?;
    let mut lines = Vec::new();
    for read in patches.all().context("listing patches")? {
        let (id, patch) = read.context("reading a patch")?;
        if !matches!(
            patch.state(),
            patch::State::Draft | patch::State::Open { .. }
        ) {
            continue;
        }
        for (number, (revision, read)) in patch.revisions().enumerate() {
            if read.author().id().as_key() != user {
                continue;
            }
            let stamp = stamp::read(
                &repo.backend,
                repo.id,
                patch::TYPENAME.as_str(),
                *id,
                revision.into_inner(),
            )
            .context("reading a revision's node stamp")?;
            if stamp == stamp::Read::Node(*node) {
                lines.push(format!(
                    "R{} \"{}\"",
                    number + 1,
                    crate::state::printable(patch.title())
                ));
            }
        }
    }
    Ok(lines)
}

/// Whether `author` is no delegate and has no patch the repo shows as merged (rule 7). A list
/// that cannot be read says yes, noted, so the merge waits for a second node and does not reach
/// the branch unasked.
fn is_author_new(
    doc: &radicle::identity::Doc,
    patches: &patch::Patches<'_, Repository, ReadOnly>,
    author: &PublicKey,
    notes: &mut Vec<String>,
) -> bool {
    if doc.is_delegate(&(*author).into()) {
        return false;
    }
    let all = match patches.all() {
        Ok(all) => all,
        Err(err) => {
            notes.push(format!(
                "cannot list the patches to tell whether {author} had one merged, so a merge of theirs needs a second node: {err}"
            ));
            return true;
        }
    };
    for read in all {
        match read {
            Ok((_, patch)) => {
                if patch.author().id().as_key() == author && patch.is_merged() {
                    return false;
                }
            }
            Err(err) => {
                notes.push(format!(
                    "cannot read a patch to tell whether {author} had one merged, so a merge of theirs needs a second node: {err}"
                ));
                return true;
            }
        }
    }
    true
}

fn ref_oid(repo: &Repository, name: &str) -> Result<Option<Oid>, Error> {
    match repo.backend.refname_to_id(name) {
        Ok(oid) => Ok(Some(oid.into())),
        Err(err) if err.code() == radicle::git::raw::ErrorCode::NotFound => Ok(None),
        Err(err) => Err(err).context("reading a ref"),
    }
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

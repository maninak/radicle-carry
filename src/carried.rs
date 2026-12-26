//! Finding carried merges in storage and reading the facts the rule judges them on.

use std::collections::{BTreeMap, BTreeSet, HashSet};

use radicle::cob::change::Storage as _;
use radicle::cob::object::{Commit, Reference, Storage as _, collaboration};
use radicle::cob::patch::{self, PatchId, RevisionId};
use radicle::cob::{self, CollaborativeObject, EntryId, ObjectId, Op, TypeName};
use radicle::crypto::PublicKey;
use radicle::git::Oid;
use radicle::git::fmt::{Qualified, RefString};
use radicle::identity::doc::DocAt;
use radicle::identity::doc::GetPayload as _;
use radicle::identity::{Doc, RepoId};
use radicle::node::NodeId;
use radicle::storage::ReadRepository as _;
use radicle::storage::git::Repository;

use crate::error::{Context as _, Error};
use crate::rule;
use crate::stamp;

const PATCH_REFS: &str = "refs/cobs/xyz.radicle.patch";

/// A patch Merge signed with the profile's private key, found in any namespace's history of the patch.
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
    /// pushed. Only a Merge from another node pushes that revision.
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

    /// `<RID>/<patch>/<revision>/<commit>/<node>`, the key `waitingSince` and the set-aside
    /// list use. Every change asking the same shares it, so a re-commit of a set-aside Merge
    /// (the stamp binds the content, not the parents) is set aside too.
    pub fn key(&self, rid: RepoId) -> String {
        format!("{rid}/{}/{}", self.patch, self.intent())
    }
}

/// The patch ref a namespace has for `patch`.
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

/// The change ids reachable from `tip`, for excluding what a ref had before a write.
pub fn reachable(repo: &Repository, tip: Option<Oid>) -> Result<HashSet<Oid>, Error> {
    let Some(tip) = tip else {
        return Ok(HashSet::new());
    };
    Ok(walk(repo, tip, &HashSet::new())?
        .into_iter()
        .map(|entry| *entry.id())
        .collect())
}

/// The Merges signed by `user` among `entries`, as (entry, revision, commit, timestamp, the
/// tree the entry's signature covers).
fn merges_by(
    entries: &[radicle::cob::Entry],
    user: &PublicKey,
) -> Vec<(EntryId, RevisionId, Oid, u64, Oid)> {
    let mut merges = Vec::new();
    for entry in entries.iter().filter(|entry| entry.author() == user) {
        let Ok(op) = Op::<patch::Action>::try_from(entry) else {
            continue;
        };
        for action in op.actions.iter() {
            if let patch::Action::Merge { revision, commit } = action {
                merges.push((
                    *entry.id(),
                    *revision,
                    *commit,
                    entry.timestamp,
                    entry.revision,
                ));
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
/// a change's content and not its parents or time, so anyone with the profile's private key
/// can replay a live node's older Merge with a later time and hide that node's newer one
/// behind it.
///
/// A Merge the user's own history has is left out when it is unstamped, because the Radicle
/// CLI on this node wrote it, being unable to stamp, or this node already took it in. So is
/// one stamped with the user's own Node ID, which Grove wrote while it was the user's writing
/// node.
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
            for (entry, revision, commit, timestamp, tree) in merges_by(&entries, user) {
                let read = stamp::read(
                    &repo.backend,
                    rid,
                    patch::TYPENAME.as_str(),
                    *patch,
                    entry,
                    tree,
                );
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
                let is_by_carrier = stamp.is_some() && stamp != Some(rule::Stamp::Node(*user));
                if !is_by_carrier && own.contains(&entry) {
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

/// Whether the changes `user`'s patch ref gained since `before` include a Merge by `user` of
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
        .any(|(_, merged, _, _, _)| merged == revision))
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
    /// Whether the user's own ref has the Merge, as once the push of a later Merge on the
    /// patch published both. It then keeps no later change of the patch out.
    pub is_merge_published: bool,
}

/// What the executor knows of a Merge beyond storage.
pub struct Context<'a> {
    /// Where each of the user's nodes stands.
    pub standing: BTreeMap<NodeId, rule::Standing>,
    /// The nodes stamping the user's Merges of the same revision.
    pub merge_nodes: Vec<NodeId>,
    /// Whether the Merge has waited a day for a second node, by this node's own clock.
    pub is_second_node_wait_over: bool,
    /// The authors whose code this node pushed after rule 7 made it wait, by `author_key`.
    pub known_authors: &'a BTreeSet<String>,
}

/// `<RID>/<your NID>/<author's NID>`, the key `knownAuthors` uses. Your own Node ID is in it,
/// so a new identity in the same home starts with none.
pub fn author_key(rid: RepoId, user: &PublicKey, author: &PublicKey) -> String {
    format!("{rid}/{}/{}", user.to_human(), author.to_human())
}

/// The object `id` with every change any namespace's tip reaches, whether or not its author's
/// own ref does, or `None` when there is none.
///
/// Before Radicle 1.11.0 a change was signed over its tree alone. The `radicle` crate now
/// drops such a change, and all built on it, until its author's own ref reaches it. A
/// carrier's change is in your history only once it is copied, and a peer on 1.10.3 still sees
/// and signs such changes, so a merge, a copy or a report judged without them would miss what
/// is there. So each author of such a change is taken to have every tip. What a stamp has to
/// prove is judged after.
pub fn evaluate<T>(
    repo: &Repository,
    kind: &TypeName,
    id: &ObjectId,
) -> Result<Option<CollaborativeObject<T>>, Error>
where
    T: cob::Evaluate<Repository>,
{
    let mut refs = repo.objects(kind, id).context("reading the refs")?;
    // An error counts as dropped changes too: with the object's first change dropped, any peer
    // makes the read fail by having its ref name another object
    if let Ok(read) = collaboration::get_from_objects_with_reachability(repo, kind, id, &refs)
        && read.unreachable_authors.is_empty()
    {
        return Ok(read.object);
    }
    // Each author is paired only with the tip that first reached a change of its own, as any
    // peer can publish many tips with changes by many keys
    let tips: BTreeSet<Oid> = refs.iter().map(|found| found.target.id).collect();
    let mut seen = HashSet::new();
    for tip in tips {
        let mut queue = vec![tip];
        let mut authors = BTreeSet::new();
        while let Some(oid) = queue.pop() {
            if !seen.insert(oid) {
                continue;
            }
            let Ok(entry) = repo.load(oid) else {
                continue;
            };
            if entry.type_name() != kind {
                continue;
            }
            if !entry.has_commit_signature() {
                authors.insert(*entry.author());
            }
            queue.extend(entry.parents);
        }
        for author in authors {
            let name = format!("refs/namespaces/{author}/refs/cobs/{kind}/{id}");
            refs.push(Reference {
                name: RefString::try_from(name).context("naming a ref")?,
                target: Commit { id: tip },
            });
        }
    }
    collaboration::get_from_objects(repo, kind, id, &refs).context("evaluating the object")
}

/// `evaluate` for a patch.
pub fn read_patch(repo: &Repository, id: &PatchId) -> Result<Option<patch::Patch>, Error> {
    let read = evaluate(repo, &patch::TYPENAME, id).context("reading the patch")?;
    Ok(read.map(|cob| cob.object))
}

/// The identity document at the head the Radicle CLI's node set for the repo.
///
/// `identity_doc` of the `radicle` crate first asks whether that head is accepted, by votes
/// that may be signed over their tree alone, and drops one whose author's own ref this node
/// lacks, such as a delegate's who left. That would fail for a repo a 1.10.3 node reads, and
/// one repo whose identity cannot be read stops the pushes in all.
pub fn identity_doc(repo: &Repository) -> Result<DocAt, Error> {
    let head = repo.identity_head().context("reading the identity")?;
    Doc::load_at(head, repo).context("reading the identity")
}

/// An error when a change that could decide a merge of the patch `read` is missing from it: a
/// revision, an edit, an archiving or a redaction by the user, the patch's author or a
/// delegate, or a delegate's Merge. Not the user's Merge of what `judged` names, which is the
/// merge under judgment or the Radicle CLI's copy of it.
///
/// The `radicle` crate drops a change it cannot verify in full, and all built on it, and says
/// nothing. A change citing a document that is not part of the repo's identity is enough, and
/// Radicle 1.10.3 applies it and builds the user's next change on it, whoever wrote it.
fn check_complete(
    repo: &Repository,
    read: &CollaborativeObject<patch::Patch>,
    user: &PublicKey,
    doc: &Doc,
    judged: Option<&Carried>,
) -> Result<(), Error> {
    let applied = read.history().graph();
    let patch_author = *read.object().author().id().as_key();
    let refs = repo
        .objects(&patch::TYPENAME, read.id())
        .context("reading the refs")?;
    let mut seen = HashSet::new();
    for found in refs.iter() {
        for entry in walk_unseen(repo, found.target.id, &HashSet::new(), &mut seen) {
            let author = *entry.author();
            let is_delegate = author == *user || doc.is_delegate(&author.into());
            if applied.contains(entry.id()) || !(is_delegate || author == patch_author) {
                continue;
            }
            let could_decide = Op::<patch::Action>::try_from(&entry).map_or(true, |op| {
                op.actions.iter().any(|action| match action {
                    patch::Action::Merge { revision, commit } => {
                        let is_judged = author == *user
                            && judged.is_some_and(|merge| {
                                merge.revision == *revision && merge.commit == *commit
                            });
                        is_delegate && !is_judged
                    }
                    patch::Action::Edit { .. }
                    | patch::Action::Lifecycle { .. }
                    | patch::Action::Revision { .. }
                    | patch::Action::RevisionRedact { .. } => true,
                    _ => false,
                })
            });
            if could_decide {
                return Err(Error::refusal(format!(
                    "the Radicle library leaves out change {} by {author}, which could be a newer revision or have closed the patch",
                    entry.id()
                )));
            }
        }
    }
    Ok(())
}

/// The facts the rule judges a carried merge on, and how the log names it.
pub type Judged = (rule::Facts<PublicKey, Oid, NodeId>, About);

/// The facts the rule judges `carried` on, or `None` when the patch no longer evaluates.
pub fn facts(
    repo: &Repository,
    carried: &Carried,
    context: Context<'_>,
) -> Result<Option<Judged>, Error> {
    let doc = identity_doc(repo)?.doc;
    let branch = branch_of(&doc)?;
    let read = evaluate(repo, &patch::TYPENAME, &carried.patch).context("reading the patch")?;
    let Some(read) = read else {
        return Ok(None);
    };
    // Nothing left out can get a commit pushed that the user's branch already has
    if !is_on_default_branch(repo, &carried.signer, carried.commit) {
        check_complete(repo, &read, &carried.signer, &doc, Some(carried))?;
    }
    let patch = read.object;
    let status = match patch.state() {
        patch::State::Draft => rule::Status::Draft,
        patch::State::Open { .. } => rule::Status::Open,
        patch::State::Archived => rule::Status::Archived,
        patch::State::Merged { .. } if has_commit(repo, &carried.signer, carried.commit) => {
            rule::Status::Merged
        }
        patch::State::Merged { .. } if is_merged_by_delegates(&doc, &branch, &patch) => {
            rule::Status::MergedElsewhere
        }
        patch::State::Merged { .. } => rule::Status::MergedUnverified,
    };
    let target = if patch
        .is_targeted_by(&doc, &branch)
        .context("reading the patch target")?
    {
        rule::Target::Default
    } else {
        rule::Target::Other
    };
    let allowed = allowed_on(&doc, &branch);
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
            match revision_stamp(repo, &carried.patch, change)? {
                // Grove stamps with the user's own Node ID while it is the user's writing
                // node. `add` refuses that node, so its revisions count as the Radicle CLI's.
                // Never a Merge: every node of the user's has the Radicle CLI's private key,
                // so a stolen one could stamp a Merge this way and vouch for itself
                stamp::Read::Node(nid) if nid == user => None,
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
    // Only this node's own pushes make an author known, never what the repo shows as merged
    let is_author_new = revisions
        .iter()
        .find(|revision| revision.id == carried.revision.into_inner())
        .is_some_and(|revision| {
            let author = revision.author;
            author != user
                && !doc.is_delegate(&author.into())
                && !context
                    .known_authors
                    .contains(&author_key(repo.id, &user, &author))
        });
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
        repo: doc
            .project()
            .and_then(Result::ok)
            .map(|project| project.name().to_owned()),
        revision: patch
            .revisions()
            .position(|(id, _)| id == carried.revision)
            .map(|index| index + 1),
        notes,
        is_merge_published: user_history.contains(&carried.entry),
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

/// Who may merge into `branch`: the allowed set of its canonical rule, as heartwood's Merge
/// authorization reads it, and nobody when it cannot be read.
fn allowed_on(doc: &Doc, branch: &Qualified<'_>) -> Vec<PublicKey> {
    doc.canonical_refs()
        .ok()
        .and_then(|crefs| {
            crefs
                .rules()
                .matches(branch)
                .next()
                .map(|(_, rule)| rule.allowed().iter().map(|did| *did.as_key()).collect())
        })
        .unwrap_or_default()
}

/// Whether the user's branch or the canonical head has `commit`, so that a Merge of it is
/// done.
fn has_commit(repo: &Repository, user: &PublicKey, commit: Oid) -> bool {
    is_on_default_branch(repo, user, commit)
        || repo
            .canonical_head()
            .is_ok_and(|(_, head)| branch_has(repo, head, commit))
}

/// The Merges of `patch` by `allowed` that name the head of the revision they merge, as every
/// Merge heartwood's push writes does (radicle-remote-helper push.rs, `patch_merge`). One of
/// another commit says nothing of the revision's code.
fn merges_of_heads<'a>(
    patch: &'a patch::Patch,
    allowed: &'a [PublicKey],
) -> impl Iterator<Item = (&'a PublicKey, RevisionId)> {
    patch
        .merges()
        .filter(|(author, merge)| {
            allowed.contains(author)
                && patch
                    .revision(&merge.revision)
                    .is_some_and(|revision| revision.head() == merge.commit)
        })
        .map(|(author, merge)| (author, merge.revision))
}

/// Whether a threshold of the accepted identity's delegates merged one revision of `patch`.
/// heartwood judges each change by the identity document that change cites, which need not be
/// an accepted one before Radicle 1.11.0, so the patch's state alone does not say.
fn is_merged_by_delegates(doc: &Doc, branch: &Qualified<'_>, patch: &patch::Patch) -> bool {
    let allowed = allowed_on(doc, branch);
    let mut counts = BTreeMap::new();
    for (_, revision) in merges_of_heads(patch, &allowed) {
        *counts.entry(revision).or_insert(0) += 1;
    }
    counts.values().any(|count| *count >= doc.threshold())
}

/// The node stamp of `change`, a revision of `patch` heartwood loaded, read from the tree its
/// signature covers.
fn revision_stamp(repo: &Repository, patch: &PatchId, change: Oid) -> Result<stamp::Read, Error> {
    let entry = repo.load(change).context("loading a revision")?;
    stamp::read(
        &repo.backend,
        repo.id,
        patch::TYPENAME.as_str(),
        **patch,
        change,
        entry.revision,
    )
    .context("reading a revision's node stamp")
}

/// The repo's default branch, by its accepted identity document.
pub fn default_branch(repo: &Repository) -> Result<Qualified<'static>, Error> {
    branch_of(&identity_doc(repo)?.doc)
}

fn branch_of(doc: &Doc) -> Result<Qualified<'static>, Error> {
    let branch = doc
        .default_branch()
        .context("reading the default branch")?
        .to_owned();
    Ok(branch)
}

/// Whether `user`'s default branch already has `commit`, so a Merge of it has nothing left
/// to push. Unlike the patch's merged state, which follows every delegate's branch, this
/// is true of a patch that waits for another delegate, and not of a branch moved back below
/// `commit` by the time it is asked. A branch that cannot be read has nothing.
pub fn is_on_default_branch(repo: &Repository, user: &PublicKey, commit: Oid) -> bool {
    let Ok(branch) = default_branch(repo) else {
        return false;
    };
    let Ok(main) = repo
        .backend
        .refname_to_id(&format!("refs/namespaces/{user}/{branch}"))
    else {
        return false;
    };
    branch_has(repo, main.into(), commit)
}

/// Whether the branch at `main` has `commit`, as its tip or an ancestor. A graph that
/// cannot be walked has nothing.
pub fn branch_has(repo: &Repository, main: Oid, commit: Oid) -> bool {
    main == commit
        || repo
            .backend
            .graph_descendant_of(main.into(), commit.into())
            .unwrap_or(false)
}

/// Whether `carried` could still be pushed: `false` only when its patch is archived, or merged
/// with the carried commit. A patch that cannot be read says yes, with why in `notes`, because
/// treating a closed patch as open costs nothing.
pub fn may_be_open(repo: &Repository, carried: &Carried, notes: &mut Vec<String>) -> bool {
    let patch = &carried.patch;
    match read_patch(repo, patch) {
        Ok(found) => found.is_some_and(|patch| match patch.state() {
            patch::State::Draft | patch::State::Open { .. } => true,
            patch::State::Merged { .. } => !has_commit(repo, &carried.signer, carried.commit),
            patch::State::Archived => false,
        }),
        Err(err) => {
            notes.push(format!(
                "cannot tell whether patch {patch} is still open, so it counts as open: {err}"
            ));
            true
        }
    }
}

/// The user's revisions of open and draft patches that `node` stamped, as `R<n> "<title>"`, for
/// `report` and `status` to name what that node signed and nobody merged yet.
pub fn open_revisions_on(
    repo: &Repository,
    user: &PublicKey,
    node: &NodeId,
) -> Result<Vec<String>, Error> {
    let doc = identity_doc(repo)?.doc;
    let branch = branch_of(&doc)?;
    let allowed = allowed_on(&doc, &branch);
    let mut lines = Vec::new();
    let mut unreadable = None;
    for (id, tips) in every_patch_ref(repo)? {
        // Evaluating a patch costs far more than reading its changes, and any peer can publish
        // one that cannot be evaluated, so only a patch that node wrote on is
        let mut seen = HashSet::new();
        let has_its_change = tips.iter().any(|(_, tip)| {
            walk_unseen(repo, *tip, &HashSet::new(), &mut seen)
                .iter()
                .filter(|entry| entry.author() == user)
                .any(|entry| match revision_stamp(repo, &id, *entry.id()) {
                    Ok(read) => read == stamp::Read::Node(*node),
                    Err(_) => true,
                })
        });
        if !has_its_change {
            continue;
        }
        let mut note = |err: Error| {
            unreadable.get_or_insert_with(|| {
                format!("Couldn't read all of patch {id}, so this list may be wrong: {err}")
            });
        };
        let patch = match evaluate(repo, &patch::TYPENAME, &id) {
            Ok(Some(read)) => {
                check_complete(repo, &read, user, &doc, None).unwrap_or_else(&mut note);
                read.object
            }
            Ok(None) => continue,
            Err(err) => {
                note(err);
                continue;
            }
        };
        for (number, revision) in unmerged_revisions(repo, user, &allowed, &patch) {
            if revision_stamp(repo, &id, revision.into_inner())? == stamp::Read::Node(*node) {
                lines.push(format!(
                    "R{number} \"{}\"",
                    crate::state::printable(patch.title())
                ));
            }
        }
    }
    Ok(unreadable.into_iter().chain(lines).collect())
}

/// The user's revisions of `patch` nobody merged, by number. A holder of the user's private
/// key can mark a patch as merged by a Merge of any commit the branch has. So the user's
/// latest revision of a merged patch is one too, if the branch lacks its head and no other
/// delegate merged a revision of it at its head.
fn unmerged_revisions(
    repo: &Repository,
    user: &PublicKey,
    allowed: &[PublicKey],
    patch: &patch::Patch,
) -> Vec<(usize, RevisionId)> {
    let mut revisions: Vec<_> = patch
        .revisions()
        .enumerate()
        .filter(|(_, (_, read))| read.author().id().as_key() == user)
        .map(|(index, (revision, read))| (index + 1, revision, read.head()))
        .collect();
    match patch.state() {
        patch::State::Draft | patch::State::Open { .. } => {}
        patch::State::Archived => revisions.clear(),
        patch::State::Merged { .. } => {
            let is_merged_by_another =
                merges_of_heads(patch, allowed).any(|(author, _)| author != user);
            let latest = revisions.pop();
            revisions = latest
                .filter(|(_, _, head)| !is_merged_by_another && !has_commit(repo, user, *head))
                .into_iter()
                .collect();
        }
    }
    revisions
        .into_iter()
        .map(|(number, revision, _)| (number, revision))
        .collect()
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

#[cfg(test)]
mod tests {
    use super::*;
    use radicle::cob::store::access::ReadOnly;

    use radicle::crypto::ExtendedSignature;
    use radicle::git::{ObjectFormat, raw};

    const RID: &str = "rad:z2vj8AW1HqtMjqPBxTT85NJHKys1P";
    const STRANGER: &str = "z6MknSLrJoTcukLrE435hVNQT4JUhbvWLX4kUzqkEStBU8Vi";

    fn storage() -> (tempfile::TempDir, Repository) {
        let dir = tempfile::tempdir().expect("a temp dir");
        let backend = raw::Repository::init_bare(dir.path()).expect("a repo");
        // heartwood commits a COB as the repo's git user, which CI does not configure
        let mut config = backend.config().expect("the config");
        config.set_str("user.name", "x").expect("a name");
        config.set_str("user.email", "x@x").expect("an email");
        let id = RID.parse().expect("a RID");
        let repo = Repository::open(dir.path(), id).expect("the repo");
        (dir, repo)
    }

    /// The repo with an identity whose one delegate is the user, which heartwood needs before
    /// it opens any patch. Its RID is the doc's blob, as heartwood's own init makes it.
    fn identity(repo: Repository) -> Repository {
        use radicle::identity::{doc::Visibility, project::Project};
        let project = Project::new(
            "x".parse().expect("a name"),
            String::new(),
            radicle::git::fmt::RefString::try_from("master").expect("a branch"),
        )
        .expect("a project");
        let user = PublicKey::from(key().verifying_key().to_bytes());
        let doc = Doc::initial(project, user.into(), Visibility::Public);
        let (blob, bytes) = doc.encode(ObjectFormat::Sha1).expect("the doc");
        repo.backend.blob(&bytes).expect("a blob");
        let repo = Repository::open(repo.backend.path(), blob.into()).expect("the repo");
        let head = doc
            .init(&repo, &radicle::crypto::SigningKey::from(key()))
            .expect("an identity");
        radicle::storage::WriteRepository::set_identity_head_to(&repo, head)
            .expect("the identity head");
        repo
    }

    fn key() -> ed25519_dalek::SigningKey {
        ed25519_dalek::SigningKey::from_bytes(&[7; 32])
    }

    fn oid(byte: u8) -> Oid {
        Oid::from(raw::Oid::from_bytes(&[byte; 20]).expect("20 bytes"))
    }

    /// A Merge change of `patch` that `node` stamps and `key` signs over its tree, committed as
    /// `headers` (with `{tree}` and `{sig}` filled in) say, so a test can order them as a
    /// stranger may.
    fn merge_change(
        repo: &raw::Repository,
        key: &ed25519_dalek::SigningKey,
        node: &ed25519_dalek::SigningKey,
        patch: &PatchId,
        headers: &str,
    ) -> Oid {
        use ed25519_dalek::Signer as _;
        let manifest = radicle::cob::Manifest::new(patch::TYPENAME.clone(), Default::default());
        let action = patch::Action::Merge {
            revision: RevisionId::from(oid(1)),
            commit: oid(2),
        };
        let mut tree = repo.treebuilder(None).expect("a tree");
        let manifest = repo
            .blob(&serde_json::to_vec(&manifest).expect("json"))
            .expect("a blob");
        let action = repo
            .blob(&serde_json::to_vec(&action).expect("json"))
            .expect("a blob");
        tree.insert("manifest", manifest, 0o100644)
            .expect("an entry");
        tree.insert("0", action, 0o100644).expect("an entry");
        let scope = stamp::Scope {
            rid: RID.parse().expect("a RID"),
            type_name: patch::TYPENAME.as_str(),
            object: Some(**patch),
        };
        let content = stamp::Content {
            manifest: manifest.into(),
            actions: vec![action.into()],
        };
        let sig = node.sign(&stamp::payload(&scope, &content)).to_bytes();
        let blob = format!(
            "{{\"nid\":\"{}\",\"sig\":\"{}\",\"v\":1}}",
            PublicKey::from(node.verifying_key().to_bytes()).to_human(),
            multibase::encode(multibase::Base::Base58Btc, sig)
        );
        let blob = repo.blob(blob.as_bytes()).expect("a blob");
        tree.insert(stamp::ENTRY, blob, 0o100644).expect("an entry");
        let tree = tree.write().expect("the tree");
        let public = PublicKey::from(key.verifying_key().to_bytes());
        let sig = radicle::crypto::Signature::from(key.sign(tree.as_bytes()).to_bytes());
        let pem = crate::report::signature_text(&ExtendedSignature::new(public, sig)).expect("pem");
        let sig = pem.replace('\n', "\n ");
        let bytes = headers
            .replace("{tree}", &tree.to_string())
            .replace("{sig}", &sig);
        repo.odb()
            .expect("odb")
            .write(raw::ObjectType::Commit, bytes.as_bytes())
            .expect("a commit")
            .into()
    }

    fn set(repo: &raw::Repository, patch: &PatchId, target: raw::Oid) {
        let stranger: NodeId = STRANGER.parse().expect("nid");
        repo.reference(&patch_ref(&stranger, patch), target, true, "test")
            .expect("a ref");
    }

    /// heartwood reads a commit's headers in any order and the signature binds only the tree, so
    /// a stranger can commit a Merge the user signed again with `committer` before `author`,
    /// which libgit2 refuses. Reading the stamp through libgit2 made that an error, and `add`
    /// refuses on any.
    #[test]
    fn a_merge_committed_again_with_headers_libgit2_refuses_is_still_read() {
        let (_dir, repo) = storage();
        let key = key();
        let user = PublicKey::from(key.verifying_key().to_bytes());
        let node = ed25519_dalek::SigningKey::from_bytes(&[8; 32]);
        let nid = PublicKey::from(node.verifying_key().to_bytes());
        let who = "kostis <did:key:z> 1 +0000";
        let patch = PatchId::from(oid(9));
        let change = merge_change(
            &repo.backend,
            &key,
            &node,
            &patch,
            &format!("tree {{tree}}\ncommitter {who}\nauthor {who}\ngpgsig {{sig}}\n\nMerge\n"),
        );
        set(&repo.backend, &patch, change.into());
        let mut errors = Vec::new();
        let found = find_all(&repo, &user, &BTreeSet::new(), &mut errors).expect("read");
        assert_eq!(errors, Vec::<String>::new());
        assert_eq!(found.len(), 1);
        assert_eq!(found[0].entry, change);
        assert_eq!(found[0].stamp, Some(rule::Stamp::Node(nid)));
    }

    /// A patch by `author` whose first change opens no patch, which any peer can publish and
    /// heartwood cannot read. Its id sorts before `below`.
    fn unreadable_patch(repo: &Repository, author: u8, below: Oid) -> PatchId {
        use radicle::cob::change::Storage as _;
        let signer =
            radicle::crypto::SigningKey::from(ed25519_dalek::SigningKey::from_bytes(&[author; 32]));
        let action = |label: u32| patch::Action::Label {
            labels: [label.to_string().parse().expect("a label")].into(),
        };
        let id = (0..)
            .map(|label| {
                let template = radicle::cob::change::Template {
                    version: Default::default(),
                    type_name: patch::TYPENAME.clone(),
                    tips: Vec::new(),
                    message: "no patch".to_owned(),
                    embeds: Vec::new(),
                    contents: radicle::cob::Contents::new(
                        radicle::cob::store::encoding::encode(action(label)).expect("json"),
                    ),
                };
                let identity = repo.identity_head().expect("the identity");
                repo.backend
                    .store(Some(identity), Vec::new(), &signer, template)
                    .expect("a change")
                    .id
            })
            .find(|id| *id < below)
            .expect("a lower id");
        let patch = PatchId::from(id);
        set(&repo.backend, &patch, id.into());
        patch
    }

    /// A change a stranger publishes as a patch can fail heartwood's read of the whole
    /// patch. `add` sets aside a Merge of a patch it cannot read, and does not refuse.
    #[test]
    fn a_patch_a_strangers_ref_makes_unreadable_may_still_be_open() {
        let (_dir, repo) = storage();
        let repo = identity(repo);
        let patch = unreadable_patch(&repo, 9, oid(0xff));
        let mut notes = Vec::new();
        let merge = merge_of(patch, RevisionId::from(oid(1)), oid(2));
        assert!(may_be_open(&repo, &merge, &mut notes));
        assert_eq!(notes.len(), 1, "{notes:?}");
        assert!(notes[0].contains(&patch.to_string()), "{notes:?}");
    }

    /// A patch `author` opens on an empty commit, which the user merges when `merged` is set.
    fn patch_by(repo: &Repository, author: u8, merged: bool) -> PatchId {
        let tree = repo.backend.treebuilder(None).expect("a tree");
        let tree = repo
            .backend
            .find_tree(tree.write().expect("the tree"))
            .expect("the tree");
        let who = raw::Signature::new("x", "x", &raw::Time::new(1, 0)).expect("a signature");
        let base = repo
            .backend
            .commit(None, &who, &who, "base", &tree, &[])
            .expect("a commit");
        let signer =
            radicle::crypto::SigningKey::from(ed25519_dalek::SigningKey::from_bytes(&[author; 32]));
        let mut patches = patch::Cache::no_cache(repo, &signer).expect("patches");
        let patch = patches
            .create(
                radicle::cob::Title::new("a patch").expect("a title"),
                "",
                patch::MergeTarget::Delegates,
                base,
                base,
                &[],
            )
            .expect("a patch");
        let id = *patch.id();
        if merged {
            // heartwood counts a merge only once the merger's default branch has the commit
            let user = radicle::crypto::SigningKey::from(key());
            let branch = format!(
                "refs/namespaces/{}/refs/heads/master",
                PublicKey::from(key().verifying_key().to_bytes())
            );
            repo.backend
                .reference(&branch, base, true, "test")
                .expect("the branch");
            let mut patches = patch::Cache::no_cache(repo, &user).expect("patches");
            let mut patch = patches.get_mut(&id).expect("the patch");
            let (revision, _) = patch.latest();
            drop(patch.merge(revision, base.into()).expect("merged"));
        }
        id
    }

    /// A report lists what that node opened, whatever strangers publish, and says when it
    /// cannot read a patch the node wrote on.
    #[test]
    fn a_report_reads_every_patch_the_node_wrote_on_and_no_other() {
        use crate::copy::{Kind, tests::stamped_as};
        let (_dir, repo) = storage();
        let repo = identity(repo);
        let phones = |patch: PatchId| {
            let patch = stamped_as(&repo, Kind::Patch, *patch, *patch, 8);
            set(&repo.backend, &patch.into(), patch.into());
            patch
        };
        let good = phones(patch_by(&repo, 7, false));
        unreadable_patch(&repo, 9, good);
        let open = || open_revisions_on(&repo, &public(7), &public(8)).expect("listed");
        assert_eq!(open(), ["R1 \"a patch\""]);
        let bad = phones(unreadable_patch(&repo, 7, good));
        let lines = open();
        assert_eq!(lines.len(), 2, "{lines:?}");
        assert!(lines[0].contains(&bad.to_string()), "{lines:?}");
    }

    /// The node set this head, and the `radicle` crate no longer takes it, as when a delegate
    /// whose vote it rests on left and this node lacks its refs. One such repo stopped the
    /// pushes in all.
    #[test]
    fn an_identity_the_crate_does_not_accept_is_still_read() {
        let (_dir, repo) = storage();
        let repo = identity(repo);
        let head = strangers_identity(&repo);
        radicle::storage::WriteRepository::set_identity_head_to(&repo, head.into())
            .expect("the identity head");
        assert!(repo.identity_doc().is_err());
        let doc = identity_doc(&repo).expect("read").doc;
        assert!(doc.is_delegate(&public(9).into()));
    }

    /// The `radicle` crate drops a change that cites an identity it does not accept, and all
    /// built on it. Radicle 1.10.3 applies one and builds the user's next change on it, so any
    /// peer's comment could hide that the user archived the patch, and a stolen node's waiting
    /// merge was pushed.
    #[test]
    fn a_merge_waits_while_the_crate_leaves_out_what_could_stop_it() {
        let (_dir, repo) = storage();
        let repo = identity(repo);
        let accepted = repo.identity_head().expect("the identity");
        let unknown = strangers_identity(&repo).into();
        let patch = patch_by(&repo, 7, false);
        let opened = RevisionId::from(*patch);
        let archive = || patch::Action::Lifecycle {
            state: patch::Lifecycle::Archived,
        };
        let comment = || patch::Action::RevisionComment {
            revision: opened,
            location: None,
            body: "a comment".to_owned(),
            reply_to: None,
            embeds: Vec::new(),
        };
        let merge = |commit| patch::Action::Merge {
            revision: opened,
            commit,
        };
        // Whether the crate reads the patch as open, and whether a merge of it can be judged
        let read_for = |signer| {
            let read = read_patch(&repo, &patch).expect("read").expect("the patch");
            let context = Context {
                standing: BTreeMap::new(),
                merge_nodes: Vec::new(),
                is_second_node_wait_over: false,
                known_authors: &Default::default(),
            };
            let merge = Carried {
                signer,
                ..merge_of(patch, opened, *patch)
            };
            let judged = facts(&repo, &merge, context);
            (*read.state() != patch::State::Archived, judged.is_ok())
        };
        let read = || read_for(public(7));
        let strangers = change(&repo, patch, 9, unknown, *patch, comment());
        assert_eq!(read(), (true, true));
        change(&repo, patch, 9, unknown, *patch, archive());
        assert_eq!(read(), (true, true));
        // The merge under judgment is no reason to wait for itself, whoever signed it
        change(&repo, patch, 5, accepted, strangers, merge(*patch));
        assert_eq!(read_for(public(5)), (true, true));
        change(&repo, patch, 7, accepted, strangers, merge(*patch));
        assert_eq!(read(), (true, true));
        change(&repo, patch, 7, accepted, strangers, merge(oid(2)));
        assert_eq!(read(), (true, false));
        change(&repo, patch, 7, unknown, *patch, archive());
        assert_eq!(read(), (true, false));
        change(&repo, patch, 7, accepted, strangers, archive());
        assert_eq!(read(), (true, false));
        // Once pushed, nothing is left to wait for
        let main = format!(
            "refs/namespaces/{}/{}",
            public(7),
            default_branch(&repo).expect("the branch")
        );
        let mut pushed = repo
            .backend
            .reference(&main, (*patch).into(), true, "test")
            .expect("the branch");
        assert_eq!(read(), (true, true));
        pushed.delete().expect("the branch");
        change(&repo, patch, 7, accepted, *patch, archive());
        assert_eq!(read(), (false, true));
    }

    /// Commits `action` on `parent` as a change of `patch` by `author` that cites `identity`,
    /// and points the author's ref at it.
    fn change(
        repo: &Repository,
        patch: PatchId,
        author: u8,
        identity: Oid,
        parent: Oid,
        action: patch::Action,
    ) -> Oid {
        let signer =
            radicle::crypto::SigningKey::from(ed25519_dalek::SigningKey::from_bytes(&[author; 32]));
        let template = radicle::cob::change::Template {
            version: Default::default(),
            type_name: patch::TYPENAME.clone(),
            tips: vec![parent],
            message: "a change".to_owned(),
            embeds: Vec::new(),
            contents: radicle::cob::Contents::new(
                radicle::cob::store::encoding::encode(action).expect("json"),
            ),
        };
        let change = repo
            .backend
            .store(Some(identity), Vec::new(), &signer, template)
            .expect("a change")
            .id;
        repo.backend
            .reference(
                &patch_ref(&public(author), &patch),
                change.into(),
                true,
                "test",
            )
            .expect("the ref");
        change
    }

    fn public(seed: u8) -> PublicKey {
        PublicKey::from(
            ed25519_dalek::SigningKey::from_bytes(&[seed; 32])
                .verifying_key()
                .to_bytes(),
        )
    }

    /// The user's Merge of `revision`, by no node.
    fn merge_of(patch: PatchId, revision: RevisionId, commit: Oid) -> Carried {
        Carried {
            patch,
            entry: *patch,
            revision,
            commit,
            signer: public(7),
            timestamp: 0,
            stamp: None,
            bad_stamp: None,
            is_set_aside: false,
        }
    }

    /// The facts of the user's Merge of `revision` on a node that has `known`.
    fn facts_of(
        repo: &Repository,
        patch: PatchId,
        revision: RevisionId,
        known: &[String],
    ) -> rule::Facts<PublicKey, Oid, NodeId> {
        let known = known.iter().cloned().collect();
        let patches = patch::Patches::open(repo, ReadOnly).expect("patches");
        let read = patches.get(&patch).expect("read").expect("the patch");
        let commit = read.revision(&revision).expect("the revision").head();
        let carried = merge_of(patch, revision, commit);
        let context = Context {
            standing: BTreeMap::new(),
            merge_nodes: Vec::new(),
            is_second_node_wait_over: false,
            known_authors: &known,
        };
        let (facts, _) = facts(repo, &carried, context)
            .expect("read")
            .expect("the patch evaluates");
        facts
    }

    fn is_new(repo: &Repository, patch: PatchId, revision: RevisionId, known: &[String]) -> bool {
        facts_of(repo, patch, revision, known).is_author_new
    }

    /// A commit with an identity document of the stranger's, which nobody accepted.
    fn strangers_identity(repo: &Repository) -> raw::Oid {
        let project = repo.identity_doc().expect("the identity").doc.project();
        let project = project.expect("a payload").expect("the project");
        let doc = Doc::initial(
            project,
            public(9).into(),
            radicle::identity::doc::Visibility::Public,
        );
        let (_, bytes) = doc.encode(ObjectFormat::Sha1).expect("the doc");
        let blob = repo.backend.blob(&bytes).expect("a blob");
        let tree = |name: &str, entry: raw::Oid, mode: i32| {
            let mut tree = repo.backend.treebuilder(None).expect("a tree");
            tree.insert(name, entry, mode).expect("an entry");
            tree.write().expect("the tree")
        };
        let embeds = tree("radicle.json", blob, 0o100644);
        let tree = repo
            .backend
            .find_tree(tree("embeds", embeds, 0o040000))
            .expect("the tree");
        let who = raw::Signature::now("x", "x").expect("a signature");
        let parent = repo.identity_head().expect("the identity");
        let parent = repo.backend.find_commit(parent.into()).expect("a commit");
        repo.backend
            .commit(
                None,
                &who,
                &who,
                "a document of the stranger's",
                &tree,
                &[&parent],
            )
            .expect("a commit")
    }

    /// heartwood 1.10 judged a change by the identity document it cites, accepted or not, so a
    /// patch merged that way read as merged and the user's own waiting merge was dropped.
    /// Since 1.11.0 only an accepted document counts, which this program relies on for either
    /// node.
    #[test]
    fn a_patch_merged_under_an_identity_nobody_accepted_is_not_taken_as_merged() {
        let (_dir, repo) = storage();
        let repo = identity(repo);
        let patch = patch_by(&repo, 9, false);
        let opened = RevisionId::from(*patch);
        let head = facts_of(&repo, patch, opened, &[]).revisions[0].head;
        let forged = strangers_identity(&repo);
        let branch = |peer: u8| format!("refs/namespaces/{}/refs/heads/master", public(peer));
        let set_branch = |peer: u8| {
            repo.backend
                .reference(&branch(peer), head.into(), true, "test")
                .expect("the branch")
        };
        set_branch(9);
        let action = patch::Action::Merge {
            revision: opened,
            commit: head,
        };
        change(&repo, patch, 9, forged.into(), *patch, action);
        let status = || facts_of(&repo, patch, opened, &[]).status;
        let merge = merge_of(patch, opened, head);
        assert_eq!(status(), rule::Status::Open);
        assert!(may_be_open(&repo, &merge, &mut Vec::new()));
    }

    /// Anyone with the user's private key can sign a Merge of a commit the branch already
    /// has, and the patch is then marked as merged though no code was ever judged. That made
    /// its author known at once, so the author's next patch skipped the day.
    #[test]
    fn an_author_is_new_until_this_node_pushed_that_authors_code_whatever_reads_as_merged() {
        let (_dir, repo) = storage();
        let repo = identity(repo);
        let patch = patch_by(&repo, 9, true);
        let opened = RevisionId::from(*patch);
        assert!(is_new(&repo, patch, opened, &[]));
        let other_repo = author_key(RID.parse().expect("a RID"), &public(7), &public(9));
        let other_identity = author_key(repo.id, &public(8), &public(9));
        assert!(is_new(&repo, patch, opened, &[other_repo, other_identity]));
        let known = author_key(repo.id, &public(7), &public(9));
        assert!(!is_new(&repo, patch, opened, &[known]));
    }

    /// A Merge of a commit the branch already has marked the patch as merged, and `report`
    /// then left out a revision nobody had merged.
    #[test]
    fn a_revision_the_branch_lacks_is_unmerged_whatever_the_patch_reads() {
        let (_dir, repo) = storage();
        let repo = identity(repo);
        let patch = patch_by(&repo, 7, true);
        let signer = radicle::crypto::SigningKey::from(key());
        let mut patches = patch::Cache::no_cache(&repo, &signer).expect("patches");
        let mut opened = patches.get_mut(&patch).expect("the patch");
        let base = opened.latest().1.head();
        let parent = repo.backend.find_commit(base.into()).expect("the base");
        let who = parent.author();
        let tree = parent.tree().expect("the tree");
        let head = repo
            .backend
            .commit(None, &who, &who, "more", &tree, &[&parent])
            .expect("a commit");
        opened.update("more", base, head).expect("a revision");
        assert!(opened.is_merged());
        let user = public(7);
        let unmerged = || unmerged_revisions(&repo, &user, &[user], &opened).len();
        assert_eq!(unmerged(), 1);
        let branch = format!("refs/namespaces/{user}/refs/heads/master");
        repo.backend
            .reference(&branch, head, true, "test")
            .expect("the branch");
        assert_eq!(unmerged(), 0);
    }

    /// Every Merge heartwood writes names its revision's head, so one of another commit does not
    /// make the revision merged, and the user's own waiting merge of it is not dropped.
    #[test]
    fn a_merge_counts_only_when_it_names_its_revisions_head() {
        let (_dir, repo) = storage();
        let repo = identity(repo);
        let patch = patch_by(&repo, 9, false);
        let signer = |seed: u8| {
            radicle::crypto::SigningKey::from(ed25519_dalek::SigningKey::from_bytes(&[seed; 32]))
        };
        let author = signer(9);
        let mut patches = patch::Cache::no_cache(&repo, &author).expect("patches");
        let mut opened = patches.get_mut(&patch).expect("the patch");
        let base = opened.latest().1.head();
        let parent = repo.backend.find_commit(base.into()).expect("the base");
        let who = parent.author();
        let tree = parent.tree().expect("the tree");
        let head = repo
            .backend
            .commit(None, &who, &who, "more", &tree, &[&parent])
            .expect("a commit");
        let second = opened.update("more", base, head).expect("a revision");
        let merged_at = |commit: Oid| {
            let branch = format!("refs/namespaces/{}/refs/heads/master", public(7));
            repo.backend
                .reference(&branch, commit.into(), true, "test")
                .expect("the branch");
            let user = signer(7);
            let mut patches = patch::Cache::no_cache(&repo, &user).expect("patches");
            let mut mine = patches.get_mut(&patch).expect("the patch");
            drop(mine.merge(second, commit).expect("merged"));
            let doc = repo.identity_doc().expect("the doc");
            let branch = default_branch(&repo).expect("the branch");
            let patches = patch::Patches::open(&repo, ReadOnly).expect("patches");
            let read = patches.get(&patch).expect("read").expect("the patch");
            is_merged_by_delegates(&doc.doc, &branch, &read)
        };
        assert!(!merged_at(base));
        let status = facts_of(&repo, patch, second, &[]).status;
        assert_eq!(status, rule::Status::MergedUnverified);
        assert!(merged_at(head.into()));
    }

    /// Grove, as the user's writing node, stamps what it pushes with the user's own Node ID.
    /// `add` refuses that node, so a merge of such a revision waited forever, and a newer one
    /// did not stop a merge of an older one.
    #[test]
    fn a_revision_your_own_node_stamped_counts_as_one_the_radicle_cli_pushed() {
        let (_dir, repo) = storage();
        let repo = identity(repo);
        let patch = patch_by(&repo, 7, false);
        let user = radicle::crypto::SigningKey::from(key());
        let mut patches = patch::Cache::no_cache(&repo, &user).expect("patches");
        let mut opened = patches.get_mut(&patch).expect("the patch");
        let head = opened.latest().1.head();
        let unstamped = opened.update("more", head, head).expect("a revision");
        let pushed_by = |node: u8| {
            let kind = crate::copy::Kind::Patch;
            let change = unstamped.into_inner();
            let change = crate::copy::tests::stamped_as(&repo, kind, *patch, change, node);
            repo.backend
                .reference(&patch_ref(&public(7), &patch), change.into(), true, "test")
                .expect("a ref");
            let facts = facts_of(&repo, patch, RevisionId::from(change), &[]);
            let revision = facts.revisions.last().expect("a revision");
            assert_eq!(revision.id, change);
            assert!(revision.is_in_user_history);
            let (author, user) = (&facts.patch_author, &facts.user);
            let latest = rule::latest_revision(
                &facts.revisions,
                author,
                user,
                &facts.standing,
                facts.does_writer_stamp,
            );
            latest.expect("a revision that counts").id == change
        };
        assert!(!pushed_by(8), "a node never added");
        assert!(pushed_by(7), "the user's own node");
    }

    /// A Merge Grove signed as the user's writing node has the user's own Node ID. With the
    /// patch still open, as while a second delegate has yet to merge, status asked for good to
    /// add that node. Outside the user's own history anyone with the Radicle CLI's private key
    /// may have stamped it, so there it still waits.
    #[test]
    fn a_merge_your_own_node_stamped_is_left_out_once_your_own_history_has_it() {
        let (_dir, repo) = storage();
        let (user, patch) = (public(7), PatchId::from(oid(9)));
        let who = "x <x> 1 +0000";
        let headers =
            format!("tree {{tree}}\nauthor {who}\ncommitter {who}\ngpgsig {{sig}}\n\nMerge\n");
        let change = merge_change(&repo.backend, &key(), &key(), &patch, &headers);
        let find = || {
            let mut errors = Vec::new();
            let found = find_all(&repo, &user, &BTreeSet::new(), &mut errors).expect("read");
            assert_eq!(errors, Vec::<String>::new());
            found.len()
        };
        set(&repo.backend, &patch, change.into());
        assert_eq!(find(), 1);
        repo.backend
            .reference(&patch_ref(&user, &patch), change.into(), true, "test")
            .expect("a ref");
        assert_eq!(find(), 0);
    }

    #[test]
    fn a_strangers_revision_on_a_known_authors_patch_is_a_newcomers() {
        let (_dir, repo) = storage();
        let repo = identity(repo);
        let patch = patch_by(&repo, 9, false);
        let known = [author_key(repo.id, &public(7), &public(9))];
        let stranger =
            radicle::crypto::SigningKey::from(ed25519_dalek::SigningKey::from_bytes(&[10; 32]));
        let mut patches = patch::Cache::no_cache(&repo, &stranger).expect("patches");
        let mut opened = patches.get_mut(&patch).expect("the patch");
        let head = opened.latest().1.head();
        let added = opened.update("more", head, head).expect("a revision");
        assert!(!is_new(&repo, patch, RevisionId::from(*patch), &known));
        assert!(is_new(&repo, patch, added, &known));
    }
}

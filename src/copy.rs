//! The copy step: changes to issues and patches that a node you added signed with your Radicle
//! CLI's private key, and published in its own namespace, are copied into your namespace, so a
//! node that fetches only you and the nodes it follows sees them too.
//!
//! A change is judged by the node stamp of the change at the tip, never by the namespace that
//! has it, so a change a paused, removed or reported node made is not copied wherever it is
//! found. What a live node's change builds on comes along with it, as heartwood carries every
//! parent of a change.
//!
//! Each copy is a `git push rad` with no force, so git refuses any move that is not a
//! fast-forward and a ref the Radicle CLI wrote in between is never rewound. The copy signs
//! nothing, so where your ref and a tip each have changes the other lacks, it waits for your
//! next change from the Radicle CLI, which builds on every tip.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::path::Path;
use std::process::Stdio;

use radicle::Profile;
use radicle::cob::change::Storage as _;
use radicle::cob::{self, ObjectId, Op, TypeName, issue, patch};
use radicle::crypto::PublicKey;
use radicle::git::Oid;
use radicle::git::raw;
use radicle::identity::RepoId;
use radicle::node::NodeId;
use radicle::storage::git::Repository;
use radicle::storage::{ReadRepository as _, ReadStorage as _};

use crate::carried;
use crate::config::Config;
use crate::error::{Context as _, Error};
use crate::node::RESTORED;
use crate::rule::Standing;
use crate::stamp;

/// The kinds of object copied. Identity changes are left out, because a copy of one would
/// change who may push to the repository.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Kind {
    Issue,
    Patch,
}

impl Kind {
    const ALL: [Kind; 2] = [Kind::Issue, Kind::Patch];

    fn type_name(self) -> &'static TypeName {
        match self {
            Kind::Issue => &issue::TYPENAME,
            Kind::Patch => &patch::TYPENAME,
        }
    }

    pub fn noun(self) -> &'static str {
        match self {
            Kind::Issue => "issue",
            Kind::Patch => "patch",
        }
    }
}

/// What your ref of one object needs.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Step {
    /// Your ref advances to this tip, which has everything your ref had.
    Advance(Oid),
    /// No one tip has every other and your ref, so nothing is copied.
    Diverged,
}

/// One object's copy.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Copy {
    pub kind: Kind,
    pub object: Oid,
    /// The tip your ref advances to.
    pub to: Oid,
    /// The nodes whose stamps the copied tips carry.
    pub nodes: Vec<NodeId>,
    pub title: String,
}

/// Where the README says why a change is kept out and what a change from the Radicle CLI would
/// do, by full URL, as a user who installed from a package has no README.
pub const KEPT_OUT_URL: &str =
    "https://github.com/maninak/radicle-carry#comments-reviews-and-issues";

/// Where the README says why a merge waits on what pushing it would publish, by full URL.
pub const HOW: &str = "https://github.com/maninak/radicle-carry#how-it-works";

/// What `read` found, for the log.
#[derive(Debug, Default)]
pub struct Read {
    pub copies: Vec<Copy>,
    /// Tips not copied, each with why.
    pub skipped: Vec<String>,
    /// Tips kept out as they redact or edit your work their node did not make or repeat a
    /// change of yours, which `rad carry status` shows, as one may be a lost node erasing your
    /// work or anyone replaying it, objects kept out as they have diverged, and objects a
    /// reported node signed changes to as you.
    pub kept_out: Vec<KeptOut>,
    /// Patches whose carriers' changes wait on a Merge of yours your default branch lacks, by
    /// patch, with the subject a kept-out row names. Only the merge step knows whether it will
    /// push that merge.
    pub unpushed: Vec<(Oid, String)>,
}

/// A tip kept out as it redacts or edits your work its node did not make, or repeats a
/// change of yours, or an object kept out as your changes to it have diverged.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct KeptOut {
    /// Which object, such as `Issue "Crash on start"`.
    pub subject: String,
    pub why: String,
}

/// What your ref of one object needs, from the tips of live nodes it lacks. `contains(a, b)`
/// says whether `a`'s history contains `b`, `a` included. A tip your ref has needs nothing, a
/// tip that has your ref and every other tip is a fast-forward, and anything else has
/// diverged.
pub fn decide(own: Option<Oid>, tips: &[Oid], contains: impl Fn(Oid, Oid) -> bool) -> Option<Step> {
    let new: BTreeSet<Oid> = tips
        .iter()
        .copied()
        .filter(|tip| own.is_none_or(|own| !contains(own, *tip)))
        .collect();
    if new.is_empty() {
        return None;
    }
    let heads: BTreeSet<Oid> = new.iter().copied().chain(own).collect();
    let newest: Vec<Oid> = heads
        .iter()
        .copied()
        .filter(|head| {
            !heads
                .iter()
                .any(|other| other != head && contains(*other, *head))
        })
        .collect();
    match newest.as_slice() {
        [tip] => Some(Step::Advance(*tip)),
        _ => Some(Step::Diverged),
    }
}

/// Every namespace's ref of each object of `kind`, by object.
fn refs(repo: &Repository, kind: Kind) -> Result<BTreeMap<Oid, Vec<(NodeId, Oid)>>, Error> {
    let prefix = format!("refs/cobs/{}/", kind.type_name());
    let mut refs: BTreeMap<Oid, Vec<(NodeId, Oid)>> = BTreeMap::new();
    for reference in repo
        .backend
        .references_glob(&format!("refs/namespaces/*/{prefix}*"))
        .context(format!("listing the {} refs", kind.noun()))?
    {
        let reference = reference.context(format!("reading a {} ref", kind.noun()))?;
        let (Ok(name), Some(target)) = (reference.name(), reference.target()) else {
            continue;
        };
        let Some((namespace, object)) = name
            .strip_prefix("refs/namespaces/")
            .and_then(|rest| rest.split_once('/'))
            .and_then(|(namespace, rest)| Some((namespace, rest.strip_prefix(&prefix)?)))
        else {
            continue;
        };
        let (Ok(namespace), Ok(object)) = (namespace.parse::<NodeId>(), object.parse::<Oid>())
        else {
            continue;
        };
        refs.entry(object)
            .or_default()
            .push((namespace, target.into()));
    }
    Ok(refs)
}

/// The changes reachable from `tip`, `tip` among them, following change parents and never the
/// commits a change only refers to. Every change that loads is walked whatever object it
/// names, as heartwood walks it, and `ancestor_not_live` refuses one of another kind. A change
/// that does not load ends its branch and is kept, so `ancestor_not_live` refuses a tip over
/// it, since what is under it cannot be judged.
fn history(repo: &Repository, tip: Oid) -> HashSet<Oid> {
    let mut seen = HashSet::new();
    let mut queue = vec![tip];
    while let Some(oid) = queue.pop() {
        if seen.contains(&oid) {
            continue;
        }
        let Ok(entry) = repo.load(oid) else {
            seen.insert(oid);
            continue;
        };
        seen.insert(oid);
        queue.extend(entry.parents.iter().copied());
    }
    seen
}

/// How a node's standing reads in a skipped line.
fn standing_text(standing: Standing) -> &'static str {
    match standing {
        Standing::Live => "is added",
        Standing::Paused => "is paused",
        Standing::NotAdded => "is not added",
        Standing::Forgotten => "was removed",
        Standing::Reported => "was reported",
    }
}

/// What evaluating an object says, `None` when it does not evaluate.
struct Evaluated {
    title: String,
    /// The changes that survive evaluation.
    applied: HashSet<Oid>,
}

fn evaluate(repo: &Repository, kind: Kind, object: Oid) -> Option<Evaluated> {
    let id = ObjectId::from(object);
    let (title, history) = match kind {
        Kind::Issue => {
            let cob = carried::evaluate::<issue::Issue>(repo, kind.type_name(), &id).ok()??;
            (cob.object.title().to_owned(), cob.history)
        }
        Kind::Patch => {
            let cob = carried::evaluate::<patch::Patch>(repo, kind.type_name(), &id).ok()??;
            (cob.object.title().to_owned(), cob.history)
        }
    };
    let applied = history.graph().sorted().into_iter().collect();
    Some(Evaluated { title, applied })
}

/// Whether the changes `tip` adds to `own` include a Merge signed by `user` whose commit your
/// default branch does not have yet. The merge step alone decides what is merged, and a copy
/// would publish such a Merge as yours before it did.
fn has_unpushed_merge(
    repo: &Repository,
    user: &PublicKey,
    added: impl Iterator<Item = Oid>,
    main: Option<Oid>,
) -> bool {
    added.into_iter().any(|oid| {
        let Ok(entry) = repo.load(oid) else {
            return false;
        };
        if entry.author() != user {
            return false;
        }
        let Ok(op) = Op::<patch::Action>::try_from(&entry) else {
            return false;
        };
        op.actions.iter().any(|action| match action {
            patch::Action::Merge { commit, .. } => {
                !main.is_some_and(|main| carried::branch_has(repo, main, *commit))
            }
            _ => false,
        })
    })
}

fn stamp_of(
    repo: &Repository,
    kind: Kind,
    object: Oid,
    change: Oid,
    entry: &cob::Entry,
) -> Result<stamp::Read, raw::Error> {
    stamp::read(
        &repo.backend,
        repo.id,
        kind.type_name().as_str(),
        object,
        change,
        entry.revision,
    )
}

/// What a change does to another change it names.
#[derive(Clone, Copy)]
enum Rewrite {
    Redact,
    Edit,
    /// The title of an issue, or the title or target branch of a patch
    Title,
}

/// The title, comments, revisions and reviews `entry` redacts or edits, each by the change
/// that made it, `None` when its actions do not parse.
fn rewritten(kind: Kind, object: Oid, entry: &cob::Entry) -> Option<Vec<(Oid, Rewrite)>> {
    Some(match kind {
        Kind::Issue => Op::<issue::Action>::try_from(entry)
            .ok()?
            .actions
            .into_iter()
            .filter_map(|action| match action {
                issue::Action::CommentRedact { id } => Some((id, Rewrite::Redact)),
                issue::Action::CommentEdit { id, .. } => Some((id, Rewrite::Edit)),
                // A title belongs to whoever opened the object
                issue::Action::Edit { .. } => Some((object, Rewrite::Title)),
                _ => None,
            })
            .collect(),
        Kind::Patch => Op::<patch::Action>::try_from(entry)
            .ok()?
            .actions
            .into_iter()
            .filter_map(|action| match action {
                patch::Action::RevisionRedact { revision } => {
                    Some((revision.into_inner(), Rewrite::Redact))
                }
                patch::Action::ReviewRedact { review } => {
                    Some((review.into_inner(), Rewrite::Redact))
                }
                patch::Action::RevisionCommentRedact { comment, .. }
                | patch::Action::ReviewCommentRedact { comment, .. } => {
                    Some((comment, Rewrite::Redact))
                }
                patch::Action::Edit { .. } => Some((object, Rewrite::Title)),
                patch::Action::RevisionEdit { revision, .. } => {
                    Some((revision.into_inner(), Rewrite::Edit))
                }
                patch::Action::ReviewEdit(edit) => {
                    Some((edit.review_id().into_inner(), Rewrite::Edit))
                }
                patch::Action::RevisionCommentEdit { comment, .. }
                | patch::Action::ReviewCommentEdit { comment, .. } => {
                    Some((comment, Rewrite::Edit))
                }
                _ => None,
            })
            .collect(),
    })
}

/// Why a change of yours in `added` that a node stamped redacts or edits a change of yours
/// that node did not stamp itself, if one does. A copied redaction or edit of your own work is
/// published as yours and nothing copied later can bring that text back, so a node redacts or
/// edits only your work that it made. What others wrote it may change as any delegate may. The
/// bool says the change is also kept out and listed by `status`, not only skipped.
fn rewrites_your_work_its_node_did_not_make(
    repo: &Repository,
    user: &PublicKey,
    kind: Kind,
    object: Oid,
    config: &Config,
    added: &[Oid],
) -> Option<(String, bool)> {
    added.iter().find_map(|change| {
        // A change that cannot be read, or that no live node stamped, is refused before this
        let entry = repo.load(*change).ok()?;
        if entry.author() != user {
            return None;
        }
        let Ok(stamp::Read::Node(nid)) = stamp_of(repo, kind, object, *change, &entry) else {
            return None;
        };
        let Some(targets) = rewritten(kind, object, &entry) else {
            // Not known to be a redaction or an edit, so only logged, as any change that
            // cannot be read
            return Some((
                format!(
                    "the change {change} cannot be read as a {} change",
                    kind.noun()
                ),
                false,
            ));
        };
        targets.into_iter().find_map(|(target, rewrite)| {
            // Only your own work is guarded. A delegate's edit or redaction from that node of
            // what someone else wrote is moderation, like any other action the node signs
            let may_rewrite = repo.load(target).ok().is_some_and(|made| {
                made.author() != user
                    || matches!(
                        stamp_of(repo, kind, object, target, &made),
                        Ok(stamp::Read::Node(by)) if by == nid
                    )
            });
            (!may_rewrite).then(|| {
                let name = config
                    .name_of(&nid)
                    .map_or_else(|| format!("node {nid}"), str::to_owned);
                let noun = kind.noun();
                (
                    match rewrite {
                        Rewrite::Redact => format!(
                            "the change {change} from {name} deletes the comment, revision or review {target}, which {name} did not make. rad carry does not copy that change or any built on it, and a change to this {noun} from the Radicle CLI would take the deletion in as yours. See {KEPT_OUT_URL}"
                        ),
                        Rewrite::Title => {
                            let title = match kind {
                                Kind::Issue => "title",
                                Kind::Patch => "title or target branch",
                            };
                            format!(
                                "the change {change} from {name} edits the {title} of this {noun}, which you did not open from {name}. rad carry does not copy that change or any built on it, and a change to this {noun} from the Radicle CLI would take the edit in as yours. See {KEPT_OUT_URL}"
                            )
                        }
                        // The description is the object's first comment or revision
                        Rewrite::Edit if target == object => format!(
                            "the change {change} from {name} edits the description of this {noun}, which you did not write from {name}. rad carry does not copy that change or any built on it, and a change to this {noun} from the Radicle CLI would take the edit in as yours. See {KEPT_OUT_URL}"
                        ),
                        Rewrite::Edit => format!(
                            "the change {change} from {name} edits the comment, revision or review {target}, which {name} did not make. rad carry does not copy that change or any built on it, and a change to this {noun} from the Radicle CLI would take the edit in as yours. See {KEPT_OUT_URL}"
                        ),
                    },
                    true,
                )
            })
        })
    })
}

/// The node that stamped `change`, when its signature verifies and that node is added and not
/// paused, else why not.
fn live_node(
    repo: &Repository,
    config: &Config,
    kind: Kind,
    object: Oid,
    change: Oid,
    entry: &cob::Entry,
) -> Result<NodeId, String> {
    if !entry.valid_signatures() {
        return Err("its signature does not verify".to_owned());
    }
    let why = match stamp_of(repo, kind, object, change, entry) {
        // `add` refuses the user's own node, whose stamp the Radicle CLI's private key makes
        Ok(stamp::Read::Node(nid)) if nid == *entry.author() => {
            "it has your own Node ID, and your own history here lacks it".to_owned()
        }
        Ok(stamp::Read::Node(nid)) => match config.standing(&nid) {
            Standing::Live => return Ok(nid),
            standing => format!("node {nid} {}", standing_text(standing)),
        },
        Ok(stamp::Read::Newer) => "its node stamp is of a newer version".to_owned(),
        Ok(stamp::Read::Unstamped) => "it has no node stamp".to_owned(),
        Ok(stamp::Read::Bad { reason, .. }) => reason.to_owned(),
        Err(err) => format!("its node stamp cannot be read yet ({err})"),
    };
    Err(why)
}

/// Why a change of yours that `tip` would bring into your namespace is not one a live node
/// made, if one is not. Neither a change's signature nor its stamp covers its parents, so
/// anyone can commit a live node's change again on top of a reported node's, and the tip's own
/// stamp says nothing of what is under it.
fn ancestor_not_live(
    repo: &Repository,
    user: &PublicKey,
    config: &Config,
    kind: Kind,
    object: Oid,
    tip: Oid,
    added: &[Oid],
) -> Option<String> {
    added
        .iter()
        .filter(|change| **change != tip)
        .find_map(|change| {
            let Ok(entry) = repo.load(*change) else {
                return Some(format!("the change {change} under it cannot be read"));
            };
            if entry.type_name() != kind.type_name() {
                return Some(format!(
                    "the change {change} under it belongs to another kind of object"
                ));
            }
            if entry.author() != user {
                return None;
            }
            live_node(repo, config, kind, object, *change, &entry)
                .err()
                .map(|why| format!("the change {change} of yours under it is not copied: {why}"))
        })
}

/// Each change signed with your Radicle CLI's private key in the history of any of `tips`
/// whose signed tree another such change there carries too, with the first such other change.
/// Neither that signature nor the node stamp covers a change's parents, so anyone who has one
/// of your changes can commit it again under other parents, and it applies as a new action of
/// yours. One walk over every namespace's history finds the change it repeats.
fn repeats(
    repo: &Repository,
    user: &PublicKey,
    tips: impl IntoIterator<Item = Oid>,
) -> HashMap<Oid, Oid> {
    let mut by_tree: HashMap<Oid, Vec<Oid>> = HashMap::new();
    let mut seen = HashSet::new();
    let mut queue: Vec<Oid> = tips.into_iter().collect();
    while let Some(oid) = queue.pop() {
        if !seen.insert(oid) {
            continue;
        }
        let Ok(entry) = repo.load(oid) else {
            continue;
        };
        // heartwood drops a change whose signature fails, so such a copy repeats nothing
        if entry.author() == user && entry.valid_signatures() {
            by_tree.entry(entry.revision).or_default().push(oid);
        }
        queue.extend(entry.parents.iter().copied());
    }
    let mut twins = HashMap::new();
    for mut changes in by_tree.into_values().filter(|changes| changes.len() > 1) {
        changes.sort();
        for change in &changes {
            if let Some(other) = changes.iter().find(|other| *other != change) {
                twins.insert(*change, *other);
            }
        }
    }
    twins
}

/// A change a merge push would publish as yours on one patch, though no live node of yours
/// chose it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Unchosen {
    pub patch: Oid,
    /// What the patch has, as a clause, such as `a change of yours from phone, which you
    /// reported (1a2b3c4)`.
    pub what: String,
    pub publishes: Publishes,
    /// What the user can do, as a sentence with no full stop, when there is a step to take.
    pub next: Option<String>,
}

/// What a merge push would do with an unchosen change.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Publishes {
    /// It would publish a change of yours as yours.
    Yours,
    /// This node cannot read or verify what the Merge would take in.
    Unknown,
}

/// What heartwood's push of `commit` to your default branch would publish as yours that no
/// live node of yours chose. That push writes a Merge on each open or draft patch whose
/// revision head lies in the pushed range, and the Merge takes every namespace's tip of that
/// patch as a parent, a reported node's included, so whatever any namespace has there is
/// published as yours. Doubt means wait, so this is wider than heartwood: every patch
/// storage or heartwood's patch cache has, whatever its state or target, and with no branch
/// of yours the whole history of `commit`. An error means the push waits too.
pub fn merge_would_publish(
    profile: &Profile,
    repo: &Repository,
    config: &Config,
    commit: Oid,
) -> Result<Vec<Unchosen>, Error> {
    let user = *profile.id();
    let branch = carried::default_branch(repo)?;
    let main = carried::branch_tip(repo, &user, &branch)?;
    let mut walk = repo.backend.revwalk().context("walking the pushed range")?;
    walk.push(commit.into())
        .context("walking the pushed range")?;
    if let Some(main) = main {
        walk.hide(main.into()).context("walking the pushed range")?;
    }
    let range = walk
        .map(|oid| oid.map(Oid::from))
        .collect::<Result<HashSet<Oid>, _>>()
        .context("walking the pushed range")?;
    // heartwood picks the patches its push merges from its cache, which may differ from
    // what storage evaluates to now
    let cache = profile.home().cobs().join(cob::cache::COBS_DB_FILE);
    let cached = cached_heads(&cache, repo.id)
        .context("reading the patch cache of the Radicle CLI's node")?;
    unchosen(repo, &user, config, &range, &cached)
}

/// The revision heads of each of the repo's patches in heartwood's cache. It reads the cache's
/// own table, because the `radicle` crate refuses a cache from any Radicle release before its
/// own (1.10.3 has layout 3, 1.11.0 has layout 4) and these two columns are the same in both.
fn cached_heads(
    cache: &Path,
    rid: RepoId,
) -> Result<BTreeMap<Oid, BTreeSet<Oid>>, Box<dyn std::error::Error + Send + Sync>> {
    #[derive(serde::Deserialize)]
    struct Patch {
        revisions: BTreeMap<String, Option<Revision>>,
    }
    #[derive(serde::Deserialize)]
    struct Revision {
        oid: Oid,
    }

    let mut db =
        sqlite::Connection::open_with_flags(cache, sqlite::OpenFlags::new().with_read_only())?;
    // The node writes to it at any time, so a read waits as long as heartwood's own does
    db.set_busy_timeout(3000)?;
    let mut rows = db.prepare("SELECT id, patch FROM patches WHERE repo = ?1")?;
    rows.bind((1, rid.to_string().as_str()))?;
    let mut heads = BTreeMap::new();
    for row in rows {
        let row = row?;
        let id: Oid = row.try_read::<&str, _>("id")?.parse()?;
        // heartwood's push skips a patch its cache cannot load, so it merges nothing there
        let Some(patch) = row
            .try_read::<Option<&str>, _>("patch")?
            .and_then(|patch| serde_json::from_str::<Patch>(patch).ok())
        else {
            continue;
        };
        let revisions = patch.revisions.into_values().flatten();
        heads.insert(id, revisions.map(|revision| revision.oid).collect());
    }
    Ok(heads)
}

/// `merge_would_publish` past what it reads from the profile: the patches with a revision head
/// in `range`, by storage or by `cached`, and for each the first change any namespace's tip
/// has outside your history that no live node of yours chose.
fn unchosen(
    repo: &Repository,
    user: &PublicKey,
    config: &Config,
    range: &HashSet<Oid>,
    cached: &BTreeMap<Oid, BTreeSet<Oid>>,
) -> Result<Vec<Unchosen>, Error> {
    let mut heads: BTreeMap<Oid, BTreeSet<Oid>> = cached.clone();
    for patch in patch_ids(repo)? {
        // A patch storage cannot evaluate is one heartwood's push cannot write a Merge on
        let Ok(Some(read)) = carried::read_patch(repo, &patch::PatchId::from(patch)) else {
            continue;
        };
        heads
            .entry(patch)
            .or_default()
            .extend(read.revisions().map(|(_, revision)| revision.head()));
    }
    Ok(yours_first(
        heads
            .into_iter()
            .filter(|(_, heads)| heads.iter().any(|head| range.contains(head)))
            .filter_map(|(patch, _)| {
                unchosen_on(repo, user, config, patch).map(|(what, publishes, next)| Unchosen {
                    patch,
                    what,
                    publishes,
                    next,
                })
            })
            .collect(),
    ))
}

/// `found` with what is certainly published as yours first, as the status row names only the
/// first and a count of the rest. Stable, so each kind stays in patch order.
fn yours_first(mut found: Vec<Unchosen>) -> Vec<Unchosen> {
    found.sort_by_key(|unchosen| unchosen.publishes != Publishes::Yours);
    found
}

/// Your namespace's tip of each patch, by patch, which `published` compares after a push. A
/// ref that does not resolve fails the read, as the push then waits.
pub fn own_patch_tips(repo: &Repository, user: &PublicKey) -> Result<BTreeMap<Oid, Oid>, Error> {
    let (tips, unreadable) = patch_tips(repo, user)?;
    match unreadable.into_iter().next() {
        Some((_, name)) => Err(Error::msg("reading your patch ref", name)),
        None => Ok(tips),
    }
}

/// Your namespace's tip of each patch, and each patch whose ref does not resolve, with the
/// ref's name.
type Tips = (BTreeMap<Oid, Oid>, Vec<(Oid, String)>);

fn patch_tips(repo: &Repository, user: &PublicKey) -> Result<Tips, Error> {
    let glob = format!(
        "refs/namespaces/{user}/refs/cobs/{}/*",
        patch::TYPENAME.as_str()
    );
    let mut tips = BTreeMap::new();
    let mut unreadable = Vec::new();
    for reference in repo
        .backend
        .references_glob(&glob)
        .context("listing your patch refs")?
    {
        let reference = reference.context("reading your patch ref")?;
        let name = String::from_utf8_lossy(reference.name_bytes()).into_owned();
        let Some(patch) = name
            .rsplit_once('/')
            .and_then(|(_, id)| id.parse::<Oid>().ok())
        else {
            continue;
        };
        match reference
            .resolve()
            .ok()
            .and_then(|reference| reference.target())
        {
            Some(tip) => {
                tips.insert(patch, Oid::from(tip));
            }
            None => unreadable.push((patch, name)),
        }
    }
    Ok((tips, unreadable))
}

/// What a merge push published as yours that no live node of yours chose, on each patch whose
/// ref of yours advanced from `before`: the first change of yours your ref gained there that
/// another namespace has, as heartwood's Merge takes every namespace's tip in, or one this
/// node cannot read or verify. The Merge heartwood wrote is in your namespace alone, so it is
/// not judged. `merge_would_publish` stops the push before it, and this names what a
/// change the node fetched after that read took in, which nothing can take back.
pub fn published(
    repo: &Repository,
    user: &PublicKey,
    config: &Config,
    before: &BTreeMap<Oid, Oid>,
) -> Result<Vec<Unchosen>, Error> {
    let (tips, unreadable) = patch_tips(repo, user)?;
    // A ref of yours that a push left unreadable is named, and the rest are still read
    let mut found: Vec<Unchosen> = unreadable
        .into_iter()
        .map(|(patch, name)| Unchosen {
            patch,
            what: format!("your ref of it, which rad carry cannot read ({name})"),
            publishes: Publishes::Unknown,
            next: None,
        })
        .collect();
    for (patch, tip) in tips {
        let old = before.get(&patch).copied();
        if old == Some(tip) {
            continue;
        }
        // A tip that does not load has no history to read, so what it took in is unknown, and
        // never clean
        if let Err(unreadable) = repo.load(tip) {
            found.push(Unchosen {
                patch,
                what: format!("your ref of it, whose tip rad carry cannot read ({unreadable})"),
                publishes: Publishes::Unknown,
                next: None,
            });
            continue;
        }
        let had = old.map(|old| history(repo, old)).unwrap_or_default();
        // One patch whose refs cannot be read is named as such, and the rest are still read
        let others = match others_history(repo, user, patch) {
            Ok(others) => others,
            Err(err) => {
                found.push(Unchosen {
                    patch,
                    what: format!("another node's ref of it, which rad carry cannot read ({err})"),
                    publishes: Publishes::Unknown,
                    next: None,
                });
                continue;
            }
        };
        let gained: BTreeSet<Oid> = history(repo, tip)
            .into_iter()
            .filter(|change| !had.contains(change) && others.contains(change))
            .collect();
        if let Some((what, publishes, next)) = gained
            .iter()
            .find_map(|change| unchosen_change(repo, user, config, patch, *change))
        {
            found.push(Unchosen {
                patch,
                what,
                publishes,
                next,
            });
        }
    }
    Ok(yours_first(found))
}

/// Every change the history of any other namespace's tip of `patch` has.
fn others_history(repo: &Repository, user: &PublicKey, patch: Oid) -> Result<HashSet<Oid>, Error> {
    let own = format!(
        "refs/namespaces/{user}/refs/cobs/{}/{patch}",
        patch::TYPENAME.as_str()
    );
    let glob = format!(
        "refs/namespaces/*/refs/cobs/{}/{patch}",
        patch::TYPENAME.as_str()
    );
    let mut seen = HashSet::new();
    for reference in repo
        .backend
        .references_glob(&glob)
        .context("listing the patch refs")?
    {
        let reference = reference.context("reading a patch ref")?;
        let name = String::from_utf8_lossy(reference.name_bytes()).into_owned();
        if name == own {
            continue;
        }
        let tip = reference
            .resolve()
            .ok()
            .and_then(|reference| reference.target())
            .ok_or_else(|| Error::msg("reading a patch ref", name))?;
        seen.extend(history(repo, Oid::from(tip)));
    }
    Ok(seen)
}

/// Every patch id any namespace has a ref of.
fn patch_ids(repo: &Repository) -> Result<BTreeSet<Oid>, Error> {
    let prefix = format!("refs/cobs/{}/", patch::TYPENAME.as_str());
    let mut ids = BTreeSet::new();
    for reference in repo
        .backend
        .references_glob(&format!("refs/namespaces/*/{prefix}*"))
        .context("listing the patch refs")?
    {
        let reference = reference.context("reading a patch ref")?;
        if let Some(id) = reference
            .name()
            .ok()
            .and_then(|name| name.rsplit_once('/'))
            .and_then(|(_, id)| id.parse::<Oid>().ok())
        {
            ids.insert(id);
        }
    }
    Ok(ids)
}

/// What a change the Merge would take in is, what pushing does with it, and the step the user
/// can take, if any.
type Found = (String, Publishes, Option<String>);

/// The first change a Merge written now on `patch` would publish as yours that no live node
/// of yours chose, or that this node cannot read or verify. The Merge takes the tip of every
/// ref heartwood globs for the patch, whatever namespace has it. A change a live node of
/// yours stamped passes, whatever it does, as the copy step already keeps out of your own
/// namespace a redaction, edit or repeat, and making the merge wait too left it waiting for
/// good after ordinary actions such as the same comment made twice.
fn unchosen_on(repo: &Repository, user: &PublicKey, config: &Config, patch: Oid) -> Option<Found> {
    let unknown = |what: String| Some((what, Publishes::Unknown, None));
    let own_ref = format!(
        "refs/namespaces/{user}/refs/cobs/{}/{patch}",
        patch::TYPENAME.as_str()
    );
    let mut own = None;
    let mut tips = Vec::new();
    let glob = format!(
        "refs/namespaces/*/refs/cobs/{}/{patch}",
        patch::TYPENAME.as_str()
    );
    let Ok(references) = repo.backend.references_glob(&glob) else {
        return unknown("refs rad carry cannot list".to_owned());
    };
    for reference in references {
        let Ok(reference) = reference else {
            return unknown("a ref rad carry cannot read".to_owned());
        };
        let name = String::from_utf8_lossy(reference.name_bytes()).into_owned();
        let Some(tip) = reference
            .resolve()
            .ok()
            .and_then(|reference| reference.target())
            .map(Oid::from)
        else {
            return unknown(format!("a ref rad carry cannot read ({name})"));
        };
        if name == own_ref {
            own = Some(tip);
        }
        tips.push(tip);
    }
    let own_history = own.map(|own| history(repo, own)).unwrap_or_default();
    let added: BTreeSet<Oid> = tips
        .iter()
        .flat_map(|tip| history(repo, *tip))
        .filter(|change| !own_history.contains(change))
        .collect();
    added
        .iter()
        .find_map(|change| unchosen_change(repo, user, config, patch, *change))
}

fn short(oid: Oid) -> String {
    oid.to_string()[..7].to_owned()
}

/// What `change` on `patch` is, when a Merge written now must not take it in: one this node
/// cannot read or verify, or one of yours no live node of yours stamped.
fn unchosen_change(
    repo: &Repository,
    user: &PublicKey,
    config: &Config,
    patch: Oid,
    change: Oid,
) -> Option<Found> {
    let id = short(change);
    let unknown = |what: String| {
        Some((what, Publishes::Unknown, Some("The wait lasts as long as the Radicle CLI's node stores that change, which the peer that published it decides".to_owned())))
    };
    let Ok(entry) = repo.load(change) else {
        return unknown(format!("a change rad carry cannot read ({id})"));
    };
    if entry.type_name() != &*patch::TYPENAME {
        return unknown(format!("a change of another kind of object ({id})"));
    }
    if !entry.valid_signatures() {
        return unknown(format!("a change whose signature does not verify ({id})"));
    }
    if entry.author() != user {
        return None;
    }
    let (from, next) = match stamp_of(repo, Kind::Patch, patch, change, &entry) {
        // `add` refuses the user's own node, whose stamp the Radicle CLI's private key makes
        Ok(stamp::Read::Node(nid)) if nid == *user => (
            "a node using your own Node ID".to_owned(),
            Some(format!(
                "Your own history in this repository lacks it, so this computer's copy may be behind. See {RESTORED}"
            )),
        ),
        Ok(stamp::Read::Node(nid)) => {
            let name = config
                .name_of(&nid)
                .map_or_else(|| format!("node {nid}"), str::to_owned);
            let add_back = Some(format!(
                "If that node is yours and you have seen everything it signed, `rad carry add {nid}` would let this change through and copy into your namespace the other changes it signed that pass its checks"
            ));
            match config.standing(&nid) {
                Standing::Live => return None,
                Standing::Reported => (
                    format!("{name}, which you reported"),
                    Some("The wait lasts as long as the Radicle CLI's node stores that change".to_owned()),
                ),
                Standing::Paused => (format!("{name}, which is paused"), add_back),
                Standing::Forgotten => (format!("{name}, which you removed"), add_back),
                Standing::NotAdded => (format!("node {nid}, which you never added"), add_back),
            }
        }
        Ok(stamp::Read::Newer) => (
            "a node whose stamp has a newer format".to_owned(),
            Some("Updating rad carry would let it read that stamp".to_owned()),
        ),
        Ok(stamp::Read::Unstamped) => ("no named node".to_owned(), Some("The wait lasts as long as the Radicle CLI's node stores that change, which the peer that published it decides".to_owned())),
        Ok(stamp::Read::Bad { reason, .. }) => {
            (format!("a node whose stamp is bad ({reason})"), Some("The wait lasts as long as the Radicle CLI's node stores that change, which the peer that published it decides".to_owned()))
        }
        Err(err) => (
            format!("a node stamp rad carry cannot read yet ({err})"),
            None,
        ),
    };
    Some((
        format!("a change of yours from {from} ({id})"),
        Publishes::Yours,
        next,
    ))
}

/// Reads what the copy step would write in `repo` for `user`, with standing as `config` says.
/// `others` has tips known to be no candidate, as a change never changes, so each pass reads
/// only the tips it has not seen.
pub fn read(
    repo: &Repository,
    user: &PublicKey,
    config: &Config,
    others: &mut HashSet<Oid>,
) -> Result<Read, Error> {
    let main = carried::default_branch(repo).ok().and_then(|branch| {
        repo.backend
            .refname_to_id(&format!("refs/namespaces/{user}/{branch}"))
            .ok()
            .map(Oid::from)
    });
    let mut read = Read::default();
    for kind in Kind::ALL {
        for (object, tips) in refs(repo, kind)? {
            if let Some(copy) = plan(
                repo, user, config, kind, object, &tips, main, others, &mut read,
            ) {
                read.copies.push(copy);
            }
            reported_kept_out(repo, user, config, kind, object, &tips, &mut read.kept_out);
        }
    }
    Ok(read)
}

#[allow(clippy::too_many_arguments)]
fn plan(
    repo: &Repository,
    user: &PublicKey,
    config: &Config,
    kind: Kind,
    object: Oid,
    tips: &[(NodeId, Oid)],
    main: Option<Oid>,
    others: &mut HashSet<Oid>,
    read: &mut Read,
) -> Option<Copy> {
    let rid = repo.id;
    let Read {
        skipped,
        kept_out,
        unpushed,
        ..
    } = read;
    let own = tips
        .iter()
        .find(|(namespace, _)| namespace == user)
        .map(|(_, tip)| *tip);
    // Only a tip signed with your Radicle CLI's private key and not yet in your history is a
    // candidate, which git's ancestry and one read of the change tell, so a repo of other
    // peers' changes costs no walk
    // Each with the namespaces that have it, as a node publishes what it stamps only under its
    // own, which only it can write, and a copy anyone made sits elsewhere
    let mut signed: BTreeMap<Oid, (cob::Entry, BTreeSet<NodeId>)> = BTreeMap::new();
    for (namespace, tip) in tips {
        if namespace == user || others.contains(tip) {
            continue;
        }
        if let Some((_, namespaces)) = signed.get_mut(tip) {
            namespaces.insert(*namespace);
            continue;
        }
        if own.is_some_and(|own| {
            own == *tip
                || repo
                    .backend
                    .graph_descendant_of(own.into(), (*tip).into())
                    .unwrap_or(false)
        }) {
            continue;
        }
        let Ok(entry) = repo.load(*tip) else {
            continue;
        };
        // Only a change someone else signed is cached, as it is no candidate in any object. A
        // ref of another kind can name a change of yours anyone planted it at, and caching that
        // would hide the change from its own kind
        if entry.author() != user {
            others.insert(*tip);
        } else if entry.type_name() == kind.type_name() {
            signed.insert(*tip, (entry, BTreeSet::from([*namespace])));
        }
    }
    if signed.is_empty() {
        return None;
    }
    let mut histories: BTreeMap<Oid, HashSet<Oid>> = BTreeMap::new();
    if let Some(own) = own {
        histories.insert(own, history(repo, own));
    }
    let what = |tip: Oid| format!("{rid}: the change {tip} on {} {object}", kind.noun());
    let mut live: BTreeMap<Oid, NodeId> = BTreeMap::new();
    for (tip, (entry, namespaces)) in &signed {
        if own.is_some_and(|own| {
            histories
                .get(&own)
                .is_some_and(|history| history.contains(tip))
        }) {
            continue;
        }
        match live_node(repo, config, kind, object, *tip, entry) {
            Ok(nid) if namespaces.contains(&nid) => {
                live.insert(*tip, nid);
            }
            Ok(nid) => skipped.push(format!(
                "{} is not copied yet: node {nid} stamped it, and that node's own namespace does not have it here",
                what(*tip)
            )),
            Err(why) => skipped.push(format!("{} is not copied: {why}", what(*tip))),
        }
    }
    if live.is_empty() {
        return None;
    }
    // A tip heartwood prunes would put a change no peer applies under every later one of yours
    let Some(evaluated) = evaluate(repo, kind, object) else {
        skipped.push(format!(
            "{rid}: {} {object} is not copied: it does not evaluate",
            kind.noun()
        ));
        return None;
    };
    let own_history = own
        .and_then(|own| histories.get(&own))
        .cloned()
        .unwrap_or_default();
    // Only your namespace and the live nodes' own are read, so a copy in anyone else's keeps
    // nothing out
    let twins = repeats(
        repo,
        user,
        tips.iter()
            .filter(|(namespace, _)| {
                namespace == user || config.standing(namespace) == Standing::Live
            })
            .map(|(_, tip)| *tip),
    );
    let subject = subject(kind, object, Some(&evaluated.title));
    let mut copied = Vec::new();
    for (tip, nid) in &live {
        let tip_history = history(repo, *tip);
        let mut added: Vec<Oid> = tip_history.difference(&own_history).copied().collect();
        // Sorted, so the change a skipped line names is the same on every pass
        added.sort();
        let why = if !tip_history.contains(&object) {
            Some("its history does not reach the object's first change".to_owned())
        } else if !evaluated.applied.contains(tip) {
            Some("heartwood does not apply it".to_owned())
        } else if let Some(why) = ancestor_not_live(repo, user, config, kind, object, *tip, &added)
        {
            Some(why)
        } else if let Some((change, twin)) = added
            .iter()
            .find_map(|change| twins.get(change).map(|twin| (*change, *twin)))
        {
            let noun = kind.noun();
            let why = format!(
                "the change {change} has the same signed content as your change {twin} under other parents. rad carry does not copy the repeat or any change built on it, and a change to this {noun} from the Radicle CLI would take it in as yours. See {KEPT_OUT_URL}"
            );
            kept_out.push(KeptOut {
                subject: subject.clone(),
                why: why.clone(),
            });
            Some(why)
        } else if let Some((why, is_kept_out)) =
            rewrites_your_work_its_node_did_not_make(repo, user, kind, object, config, &added)
        {
            if is_kept_out {
                kept_out.push(KeptOut {
                    subject: subject.clone(),
                    why: why.clone(),
                });
            }
            Some(why)
        } else if kind == Kind::Patch && has_unpushed_merge(repo, user, added.iter().copied(), main)
        {
            if !unpushed.iter().any(|(patch, _)| *patch == object) {
                unpushed.push((object, subject.clone()));
            }
            Some("it has a Merge of yours that your default branch lacks, so it waits until rad carry pushes that merge".to_owned())
        } else {
            None
        };
        if let Some(why) = why {
            skipped.push(format!("{} is not copied: {why}", what(*tip)));
            continue;
        }
        histories.insert(*tip, tip_history);
        copied.push((*tip, *nid));
    }
    let copied_tips: Vec<Oid> = copied.iter().map(|(tip, _)| *tip).collect();
    let to = match decide(own, &copied_tips, |a, b| {
        histories
            .get(&a)
            .is_some_and(|history| history.contains(&b))
    })? {
        Step::Advance(to) => to,
        // A copy is only ever a fast-forward, as rad carry signs nothing of its own here
        Step::Diverged => {
            // Ahead only by merges your default branch has, the patch is merged, so it gets
            // a log line and no status row, which would otherwise stay for good when that node
            // never changes the patch again
            let (why, is_kept_out) = match only_pushed_merges_ahead(
                repo,
                user,
                kind,
                object,
                own,
                &copied_tips,
                &histories,
                main,
            ) {
                Some(newest) => {
                    let name = copied.iter().find(|(tip, _)| *tip == newest).map_or_else(
                        || "its node".to_owned(),
                        |(_, nid)| {
                            config
                                .name_of(nid)
                                .map_or_else(|| format!("node {nid}"), str::to_owned)
                        },
                    );
                    (
                        format!(
                            "your namespace has a merge of yours that {name} has not synced yet. It will be copied with {name}'s next change to it after {name} syncs"
                        ),
                        false,
                    )
                }
                None => (diverged_why(kind), true),
            };
            skipped.push(format!(
                "{rid}: {} {object} is not copied: {why}",
                kind.noun()
            ));
            if is_kept_out {
                kept_out.push(KeptOut { subject, why });
            }
            return None;
        }
    };
    let nodes: BTreeSet<NodeId> = copied
        .iter()
        .filter(|(tip, _)| {
            histories
                .get(&to)
                .is_some_and(|history| history.contains(tip))
        })
        .map(|(_, nid)| *nid)
        .collect();
    Some(Copy {
        kind,
        object,
        to,
        nodes: nodes.into_iter().collect(),
        title: evaluated.title,
    })
}

/// The newest copied tip when the copied tips agree and all your side has beyond it is Merges
/// signed with your Radicle CLI's private key of commits your default branch has, unstamped
/// or with your own Node ID. heartwood writes the first when rad carry pushes a merge, and
/// Grove wrote the second while it was your writing node, so the side waits for that node to
/// sync and write again. `None` for anything else, which is a real divergence.
#[allow(clippy::too_many_arguments)]
fn only_pushed_merges_ahead(
    repo: &Repository,
    user: &PublicKey,
    kind: Kind,
    object: Oid,
    own: Option<Oid>,
    copied: &[Oid],
    histories: &BTreeMap<Oid, HashSet<Oid>>,
    main: Option<Oid>,
) -> Option<Oid> {
    let main = main?;
    let own_history = histories.get(&own?)?;
    let Some(Step::Advance(newest)) = decide(None, copied, |a, b| {
        histories
            .get(&a)
            .is_some_and(|history| history.contains(&b))
    }) else {
        return None;
    };
    let newest_history = histories.get(&newest)?;
    let mut ahead = own_history.difference(newest_history).peekable();
    ahead.peek()?;
    ahead
        .all(|change| {
            let Ok(entry) = repo.load(*change) else {
                return false;
            };
            entry.author() == user
                && match stamp_of(repo, kind, object, *change, &entry) {
                    Ok(stamp::Read::Unstamped) => true,
                    Ok(stamp::Read::Node(nid)) => nid == *user,
                    _ => false,
                }
                && Op::<patch::Action>::try_from(&entry).is_ok_and(|op| {
                    !op.actions.is_empty()
                        && op.actions.iter().all(|action| {
                            matches!(action, patch::Action::Merge { commit, .. }
                                if carried::branch_has(repo, main, *commit))
                        })
                })
        })
        .then_some(newest)
}

/// How a kept-out row names an object, such as `Issue 1a2b3c4 "Crash on start"`.
fn subject(kind: Kind, object: Oid, title: Option<&str>) -> String {
    let noun = match kind {
        Kind::Issue => "Issue",
        Kind::Patch => "Patch",
    };
    let short = &object.to_string()[..7];
    match title {
        Some(title) => format!("{noun} {short} \"{title}\""),
        None => format!("{noun} {short}"),
    }
}

/// Whether `tip`'s history has, outside `own_history`, a change signed with your Radicle
/// CLI's private key or one this node cannot read.
fn has_yours_outside(
    repo: &Repository,
    user: &PublicKey,
    own: Option<Oid>,
    own_history: &HashSet<Oid>,
    tip: Oid,
) -> bool {
    if own.is_some_and(|own| {
        own == tip
            || repo
                .backend
                .graph_descendant_of(own.into(), tip.into())
                .unwrap_or(false)
    }) {
        return false;
    }
    history(repo, tip)
        .difference(own_history)
        .any(|change| !repo.load(*change).is_ok_and(|entry| entry.author() != user))
}

/// A `!` row for each reported node whose namespace has a change to this object signed with
/// your Radicle CLI's private key that yours lacks, as nothing else would show it once that
/// node's tips stop being read, and a change to it from the Radicle CLI would publish it as
/// yours.
fn reported_kept_out(
    repo: &Repository,
    user: &PublicKey,
    config: &Config,
    kind: Kind,
    object: Oid,
    tips: &[(NodeId, Oid)],
    kept_out: &mut Vec<KeptOut>,
) {
    let reported: Vec<&(NodeId, Oid)> = tips
        .iter()
        .filter(|(namespace, _)| config.standing(namespace) == Standing::Reported)
        .collect();
    if reported.is_empty() {
        return;
    }
    let own = tips
        .iter()
        .find(|(namespace, _)| namespace == user)
        .map(|(_, tip)| *tip);
    let own_history = own.map(|own| history(repo, own)).unwrap_or_default();
    let mut title = None;
    for (nid, tip) in reported {
        if !has_yours_outside(repo, user, own, &own_history, *tip) {
            continue;
        }
        let title =
            title.get_or_insert_with(|| evaluate(repo, kind, object).map(|found| found.title));
        let name = config
            .name_of(nid)
            .map_or_else(|| format!("node {nid}"), str::to_owned);
        let noun = kind.noun();
        kept_out.push(KeptOut {
            subject: subject(kind, object, title.as_deref()),
            why: format!(
                "{name}, which you reported, signed changes to it as you that your namespace lacks. A change to this {noun} from the Radicle CLI would publish them as yours. See {KEPT_OUT_URL}"
            ),
        });
    }
}

/// Each issue and patch where `nid`'s namespace has a change signed with your Radicle CLI's
/// private key, or one this node cannot read, that your namespace lacks, by kind and object,
/// with its title when it evaluates.
pub fn signed_in(
    repo: &Repository,
    user: &PublicKey,
    nid: &NodeId,
) -> Result<Vec<(Kind, Oid, Option<String>)>, Error> {
    let mut found = Vec::new();
    for kind in Kind::ALL {
        for (object, tips) in refs(repo, kind)? {
            let Some((_, tip)) = tips.iter().find(|(namespace, _)| namespace == nid) else {
                continue;
            };
            let own = tips
                .iter()
                .find(|(namespace, _)| namespace == user)
                .map(|(_, tip)| *tip);
            let own_history = own.map(|own| history(repo, own)).unwrap_or_default();
            if has_yours_outside(repo, user, own, &own_history, *tip) {
                found.push((
                    kind,
                    object,
                    evaluate(repo, kind, object).map(|found| found.title),
                ));
            }
        }
    }
    Ok(found)
}

/// Why an object whose copied tips have diverged waits. A change from the Radicle CLI takes in
/// every side, and publishes as yours every change of yours among them, so nothing here tells
/// the user to make one, as no check could name each change it would take in.
fn diverged_why(kind: Kind) -> String {
    format!(
        "its histories from your nodes have diverged. rad carry does not copy it while they stay diverged, and a change to this {} from the Radicle CLI would take in every side as yours. See {KEPT_OUT_URL}",
        kind.noun()
    )
}

/// The ref a copy advances, as the push names it.
fn copy_ref(kind: Kind, object: Oid) -> String {
    format!("refs/cobs/{}/{object}", kind.type_name())
}

/// The refspec that advances your ref of `object` to `target`. No `+`, so git refuses any move
/// that is not a fast-forward.
pub fn refspec(kind: Kind, object: Oid, target: Oid) -> String {
    format!("{target}:{}", copy_ref(kind, object))
}

/// Runs `git push --porcelain <url> <refspecs>` from `scratch`, with hooks off, and returns how
/// each destination ref went, as git reports each one on its own and a push may write some.
pub fn push_refs(
    scratch: &Path,
    url: &str,
    refspecs: &[String],
) -> Result<BTreeMap<String, Result<(), String>>, Error> {
    let output = crate::push::git_from_env()
        .args([
            "-c",
            &crate::push::no_hooks(scratch),
            "-c",
            "push.gpgSign=false",
            "push",
            "--porcelain",
        ])
        .arg(url)
        .args(refspecs)
        .env("GIT_DIR", scratch)
        .current_dir(scratch)
        .stdin(Stdio::null())
        .output()
        .context("running git push")?;
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    let outcomes: BTreeMap<String, Result<(), String>> = stdout
        .lines()
        .filter_map(|line| {
            // <flag> TAB <from>:<to> TAB <summary>
            let mut fields = line.splitn(3, '\t');
            let flag = fields.next()?;
            let (_, to) = fields.next()?.split_once(':')?;
            let summary = fields.next().unwrap_or_default();
            let outcome = match flag {
                " " | "*" | "=" => Ok(()),
                _ => Err(crate::state::printable(
                    format!("{summary} {}", stderr.trim()).trim(),
                )),
            };
            Some((to.to_owned(), outcome))
        })
        .collect();
    if outcomes.is_empty() {
        return Err(Error::msg(
            "copying into your namespace",
            crate::state::printable(format!("{} {}", stdout.trim(), stderr.trim()).trim()),
        ));
    }
    Ok(outcomes)
}

/// Writes `copies` into the user's namespace of `rid` with one `git push rad`, so heartwood
/// signs the refs and announces them. Returns how each copy went, in order, as a ref git
/// refuses leaves the others to be written.
pub fn write(
    profile: &Profile,
    carry_dir: &Path,
    rid: RepoId,
    copies: &[Copy],
    config: &Config,
    refusals: &crate::node::Refusals,
) -> Result<Vec<Result<(), String>>, Error> {
    crate::node::refuse_fork(profile, config, rid, refusals)?;
    let user = *profile.id();
    let repo = profile
        .storage
        .repository(rid)
        .context("opening the repo")?;
    let branch = carried::default_branch(&repo)?;
    let short = branch
        .as_str()
        .strip_prefix("refs/heads/")
        .unwrap_or(branch.as_str())
        .to_owned();
    let scratch = crate::push::scratch(carry_dir, &rid, repo.path(), &short)?;
    drop(repo);
    let refspecs: Vec<String> = copies
        .iter()
        .map(|copy| refspec(copy.kind, copy.object, copy.to))
        .collect();
    if refspecs.is_empty() {
        return Ok(Vec::new());
    }
    let url = format!("{}/{user}", rid.to_string().replacen("rad:", "rad://", 1));
    let pushed = push_refs(&scratch, &url, &refspecs)?;
    Ok(copies
        .iter()
        .map(|copy| {
            pushed
                .get(&copy_ref(copy.kind, copy.object))
                .cloned()
                .unwrap_or_else(|| Err("git push did not report this ref".to_owned()))
        })
        .collect())
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    fn oid(byte: u8) -> Oid {
        Oid::from(raw::Oid::from_bytes(&[byte; 20]).expect("20 bytes"))
    }

    /// A history as a parent map, so each test draws its graph.
    fn contains<'a>(parents: &'a [(u8, &'a [u8])]) -> impl Fn(Oid, Oid) -> bool + 'a {
        move |a, b| {
            let mut queue = vec![a];
            let mut seen = HashSet::new();
            while let Some(at) = queue.pop() {
                if at == b {
                    return true;
                }
                if !seen.insert(at) {
                    continue;
                }
                for (child, of) in parents {
                    if oid(*child) == at {
                        queue.extend(of.iter().map(|byte| oid(*byte)));
                    }
                }
            }
            false
        }
    }

    #[test]
    fn a_tip_on_top_of_your_ref_is_a_fast_forward_and_one_you_have_needs_nothing() {
        // 1 is the root, 2 yours on it, 3 a carrier's on 2
        let graph: &[(u8, &[u8])] = &[(2, &[1]), (3, &[2])];
        assert_eq!(
            decide(Some(oid(2)), &[oid(3)], contains(graph)),
            Some(Step::Advance(oid(3)))
        );
        assert_eq!(decide(Some(oid(3)), &[oid(2)], contains(graph)), None);
        assert_eq!(
            decide(None, &[oid(1), oid(3)], contains(graph)),
            Some(Step::Advance(oid(3)))
        );
    }

    #[test]
    fn your_ref_and_a_tip_that_both_advanced_have_diverged() {
        // 2 is yours and 3 a carrier's, both on the root 1, and 4 a second carrier's on 3
        let graph: &[(u8, &[u8])] = &[(2, &[1]), (3, &[1]), (4, &[3])];
        assert_eq!(
            decide(Some(oid(2)), &[oid(3), oid(4)], contains(graph)),
            Some(Step::Diverged)
        );
        assert_eq!(
            decide(None, &[oid(2), oid(4)], contains(graph)),
            Some(Step::Diverged)
        );
    }

    /// A ref the Radicle CLI moved elsewhere in between is not rewound, as the refspec has no `+`.
    /// Pushed with real git to a plain path, so it catches a `+` and not git-remote-rad's part.
    #[test]
    fn a_copy_never_rewinds_a_ref_that_moved_elsewhere_since_it_was_read() {
        let dir = tempfile::tempdir().expect("a temp dir");
        let remote = dir.path().join("remote");
        let scratch = dir.path().join("scratch");
        let remote_repo = raw::Repository::init_bare(&remote).expect("a repo");
        let local = raw::Repository::init_bare(&scratch).expect("a repo");
        let who = raw::Signature::now("x", "x@x").expect("a signature");
        let tree = local
            .find_tree(
                local
                    .treebuilder(None)
                    .expect("a tree")
                    .write()
                    .expect("a tree"),
            )
            .expect("the tree");
        let commit = |message: &str, parents: &[&raw::Commit<'_>]| {
            local
                .commit(None, &who, &who, message, &tree, parents)
                .expect("a commit")
        };
        let root = commit("root", &[]);
        let root_commit = local.find_commit(root).expect("the root");
        let ours = commit("ours", &[&root_commit]);
        let theirs = commit("theirs", &[&root_commit]);
        // The remote has every object, as storage does behind the scratch repo's alternates
        let objects = remote.join("objects");
        std::fs::write(
            scratch.join("objects").join("info").join("alternates"),
            format!("{}\n", objects.display()),
        )
        .expect("alternates");
        std::fs::write(
            remote.join("objects").join("info").join("alternates"),
            format!("{}\n", scratch.join("objects").display()),
        )
        .expect("alternates");
        let name = format!("refs/cobs/{}/{root}", issue::TYPENAME.as_str());
        remote_repo
            .reference(&name, theirs, true, "test")
            .expect("a ref");
        let url = remote.display().to_string();
        let spec = refspec(Kind::Issue, oid(0), ours.into())
            .replace(&oid(0).to_string(), &root.to_string());

        let dst = copy_ref(Kind::Issue, root.into());
        let pushed = push_refs(&scratch, &url, std::slice::from_ref(&spec)).expect("pushed");
        assert!(pushed[&dst].is_err(), "{pushed:?}");
        assert_eq!(remote_repo.refname_to_id(&name).expect("the ref"), theirs);

        remote_repo
            .reference(&name, root, true, "test")
            .expect("a ref");
        let pushed = push_refs(&scratch, &url, &[spec]).expect("pushed");
        assert_eq!(pushed[&dst], Ok(()));
        assert_eq!(remote_repo.refname_to_id(&name).expect("the ref"), ours);
    }

    fn key(byte: u8) -> ed25519_dalek::SigningKey {
        ed25519_dalek::SigningKey::from_bytes(&[byte; 32])
    }

    fn public(byte: u8) -> PublicKey {
        PublicKey::from(key(byte).verifying_key().to_bytes())
    }

    /// A repo whose one delegate is the user, key 7, as `carried.rs`'s tests make one.
    fn storage() -> (tempfile::TempDir, Repository) {
        use radicle::identity::{RawDoc, doc::Visibility, project::Project};
        let dir = tempfile::tempdir().expect("a temp dir");
        let backend = raw::Repository::init_bare(dir.path()).expect("a repo");
        let mut config = backend.config().expect("the config");
        config.set_str("user.name", "x").expect("a name");
        config.set_str("user.email", "x@x").expect("an email");
        let project = Project::new(
            "x".parse().expect("a name"),
            String::new(),
            radicle::git::fmt::RefString::try_from("master").expect("a branch"),
        )
        .expect("a project");
        let doc = RawDoc::new(project, vec![public(7).into()], 1, Visibility::Public)
            .verified()
            .expect("a doc");
        let (blob, bytes) = doc
            .encode(radicle::git::ObjectFormat::Sha1)
            .expect("the doc");
        backend.blob(&bytes).expect("a blob");
        let repo = Repository::open(dir.path(), blob.into()).expect("the repo");
        let head = doc
            .init(&repo, &radicle::crypto::SigningKey::from(key(7)))
            .expect("an identity");
        radicle::storage::WriteRepository::set_identity_head_to(&repo, head)
            .expect("the identity head");
        (dir, repo)
    }

    fn issue_ref(namespace: &PublicKey, issue: Oid) -> String {
        format!(
            "refs/namespaces/{namespace}/refs/cobs/{}/{issue}",
            issue::TYPENAME.as_str()
        )
    }

    /// The change `tip` with a `node` entry that `node` signs, signed again by the user over
    /// the new commit and its tree, as Grove and Radicle since 1.11.0 sign.
    fn stamped(repo: &Repository, issue: Oid, tip: Oid, node: u8) -> Oid {
        stamped_as(repo, Kind::Issue, issue, tip, node)
    }

    pub(crate) fn stamped_as(repo: &Repository, kind: Kind, issue: Oid, tip: Oid, node: u8) -> Oid {
        stamped_in_form(repo, kind, issue, tip, node, true)
    }

    /// As `stamped`, or signed over the tree alone unless `is_dual`, as Radicle signed before
    /// 1.11.0, so it verifies under any parents.
    fn stamped_in_form(
        repo: &Repository,
        kind: Kind,
        issue: Oid,
        tip: Oid,
        node: u8,
        is_dual: bool,
    ) -> Oid {
        use ed25519_dalek::Signer as _;
        let backend = &repo.backend;
        let commit = backend.find_commit(tip.into()).expect("the change");
        let tree = commit.tree().expect("the tree");
        let mut manifest = cob::Manifest::new(kind.type_name().clone(), Default::default());
        if is_dual {
            manifest = manifest.with_dual_signatures();
        }
        let manifest = backend
            .blob(&serde_json::to_vec(&manifest).expect("json"))
            .expect("a blob");
        let mut actions = BTreeMap::new();
        for entry in &tree {
            if let Some(number) = entry.name().ok().and_then(|name| name.parse::<u8>().ok()) {
                actions.insert(number, Oid::from(entry.id()));
            }
        }
        let scope = stamp::Scope {
            rid: repo.id,
            type_name: kind.type_name().as_str(),
            object: (tip != issue).then_some(issue),
        };
        let content = stamp::Content {
            manifest: manifest.into(),
            actions: actions.into_values().collect(),
        };
        let sig = key(node).sign(&stamp::payload(&scope, &content)).to_bytes();
        let body = format!(
            "{{\"nid\":\"{}\",\"sig\":\"{}\",\"v\":1}}",
            public(node).to_human(),
            multibase::encode(multibase::Base::Base58Btc, sig)
        );
        let blob = backend.blob(body.as_bytes()).expect("a blob");
        let mut builder = backend.treebuilder(Some(&tree)).expect("a tree");
        builder
            .insert(stamp::ENTRY, blob, 0o100644)
            .expect("an entry");
        builder
            .insert("manifest", manifest, 0o100644)
            .expect("an entry");
        let new_tree = builder.write().expect("the tree");
        signed_again(repo, tip, is_dual, |headers| {
            headers.replacen(&tree.id().to_string(), &new_tree.to_string(), 1)
        })
    }

    /// The change `tip` with its headers changed by `edit`, signed again by the user, as
    /// whoever has the user's private key can.
    fn signed_again(
        repo: &Repository,
        tip: Oid,
        is_dual: bool,
        edit: impl FnOnce(&str) -> String,
    ) -> Oid {
        let odb = repo.backend.odb().expect("odb");
        let bytes = odb.read(tip.into()).expect("the change").data().to_vec();
        let bytes = String::from_utf8(bytes).expect("utf-8");
        let (headers, message) = bytes.split_once("\n\n").expect("a message");
        let headers = edit(headers.split_once("\ngpgsig ").expect("a signature").0);
        let user = radicle::crypto::SigningKey::from(key(7));
        let sign = |bytes: &[u8]| {
            let signature =
                radicle::crypto::ExtendedSignature::try_sign(&user, bytes).expect("signed");
            let pem = crate::report::signature_text(&signature).expect("pem");
            format!("\ngpgsig {}", pem.replace('\n', "\n "))
        };
        let over_commit = if is_dual {
            sign(format!("{headers}\n\n{message}").as_bytes())
        } else {
            String::new()
        };
        let tree = headers.lines().next().expect("a tree line");
        let tree: raw::Oid = tree.trim_start_matches("tree ").parse().expect("an oid");
        let over_tree = sign(tree.as_bytes());
        let change = format!("{headers}{over_commit}{over_tree}\n\n{message}");
        let change: Oid = odb
            .write(raw::ObjectType::Commit, change.as_bytes())
            .expect("a commit")
            .into();
        let read = repo.load(change).expect("a change that verifies");
        assert_eq!(read.has_commit_signature(), is_dual);
        change
    }

    /// Opens an issue as the user, then comments on it as the user, and returns the issue and
    /// the comment's change, with the user's ref put back at the issue's first change, as the
    /// laptop has it before the comment the phone wrote reached it.
    fn issue_with_comment(repo: &Repository) -> (Oid, Oid) {
        let user = radicle::crypto::SigningKey::from(key(7));
        let mut issues = issue::Cache::no_cache(repo, &user).expect("issues");
        let mut opened = issues
            .create(
                cob::Title::new("an issue").expect("a title"),
                "",
                &[],
                &[],
                [],
            )
            .expect("an issue");
        let id = **opened.id();
        let comment = opened
            .comment("from the phone", **opened.id(), [])
            .expect("a comment");
        repo.backend
            .reference(&issue_ref(&public(7), id), id.into(), true, "test")
            .expect("the ref");
        (id, comment)
    }

    fn config(standing: Standing, node: u8) -> Config {
        let nid = public(node);
        let mut config: Config = serde_json::from_value(serde_json::json!({
            "version": 1,
            "carriers": [{ "nid": nid.to_human(), "name": "phone", "added": 1, "followedBefore": false }],
        }))
        .expect("a config");
        match standing {
            Standing::Live => {}
            Standing::NotAdded => config.carriers.clear(),
            Standing::Forgotten => config.removed.push(nid),
            Standing::Paused => {
                config.paused = serde_json::from_value(serde_json::json!([
                    { "nid": nid.to_human(), "by": public(9).to_human(), "id": "x", "seen": 1 },
                ]))
                .expect("a pause")
            }
            Standing::Reported => {
                config.reported = serde_json::from_value(serde_json::json!([
                    { "nid": nid.to_human(), "name": "phone", "at": 1, "id": "x" },
                ]))
                .expect("a report")
            }
        }
        assert_eq!(config.standing(&nid), standing);
        config
    }

    /// The stolen-node gap: a change a paused, removed, reported or never added node stamped is
    /// never written as yours, and neither is one no node stamped, wherever storage has it.
    #[test]
    fn only_a_change_a_live_node_stamped_is_copied() {
        let (_dir, repo) = storage();
        let (issue, comment) = issue_with_comment(&repo);
        let carried = stamped(&repo, issue, comment, 8);
        repo.backend
            .reference(&issue_ref(&public(8), issue), carried.into(), true, "test")
            .expect("the ref");
        let read = super::read(
            &repo,
            &public(7),
            &config(Standing::Live, 8),
            &mut HashSet::new(),
        )
        .expect("read");
        assert_eq!(read.skipped, Vec::<String>::new());
        assert_eq!(
            read.copies,
            vec![Copy {
                kind: Kind::Issue,
                object: issue,
                to: carried,
                nodes: vec![public(8)],
                title: "an issue".to_owned(),
            }]
        );
        for standing in [
            Standing::Paused,
            Standing::Forgotten,
            Standing::Reported,
            Standing::NotAdded,
        ] {
            let read = super::read(&repo, &public(7), &config(standing, 8), &mut HashSet::new())
                .expect("read");
            assert_eq!(read.copies, Vec::new(), "{standing:?}");
            assert_eq!(read.skipped.len(), 1, "{standing:?}: {:?}", read.skipped);
        }
        repo.backend
            .reference(&issue_ref(&public(8), issue), comment.into(), true, "test")
            .expect("the ref");
        let read = super::read(
            &repo,
            &public(7),
            &config(Standing::Live, 8),
            &mut HashSet::new(),
        )
        .expect("read");
        assert_eq!(read.copies, Vec::new());
        assert!(
            read.skipped[0].contains("no node stamp"),
            "{:?}",
            read.skipped
        );
    }

    /// Your ref and the phone's have diverged from the root, and the stolen tablet, key 6,
    /// labelled the issue on top of the phone's change. The laptop writes its comment before the
    /// other refs reach it, as heartwood's own change takes every namespace's tip as a parent.
    /// Returns the repo, the issue, the laptop's tip, the phone's and the tablet's.
    fn diverged() -> (tempfile::TempDir, Repository, Oid, Oid, Oid, Oid) {
        let (dir, repo) = storage();
        let (issue, comment) = issue_with_comment(&repo);
        let phone = stamped(&repo, issue, comment, 8);
        let user = radicle::crypto::SigningKey::from(key(7));
        let mut issues = issue::Cache::no_cache(&repo, &user).expect("issues");
        let id = ObjectId::from(issue);
        let own = issues
            .get_mut(&id)
            .expect("the issue")
            .comment("from the laptop", issue, [])
            .expect("a comment");
        repo.backend
            .reference(&issue_ref(&public(7), issue), phone.into(), true, "test")
            .expect("the ref");
        let tablet = issues
            .get_mut(&id)
            .expect("the issue")
            .label(["leaked".parse().expect("a label")])
            .expect("a change");
        let tablet = stamped(&repo, issue, tablet, 6);
        for (namespace, tip) in [(public(7), own), (public(8), phone), (public(6), tablet)] {
            repo.backend
                .reference(&issue_ref(&namespace, issue), tip.into(), true, "test")
                .expect("the ref");
        }
        (dir, repo, issue, own, phone, tablet)
    }

    fn config_carrier(node: u8) -> crate::config::Carrier {
        serde_json::from_value(serde_json::json!(
            { "nid": public(node).to_human(), "name": "other", "added": 1, "followedBefore": false }
        ))
        .expect("a carrier")
    }

    fn reported_tablet(mut config: Config) -> Config {
        config.reported = serde_json::from_value(serde_json::json!([
            { "nid": public(6).to_human(), "name": "tablet", "at": 1, "id": "x" },
        ]))
        .expect("a report");
        config
    }

    /// rad carry signs nothing of its own on an issue or patch, so where your ref and the
    /// phone's have diverged, nothing is copied. It waits for your next change from the Radicle
    /// CLI, which builds on every tip, and status lists it.
    #[test]
    fn a_diverged_object_is_kept_out() {
        let (_dir, repo, issue, ..) = diverged();
        // Without the tablet's change, as that node is not live
        repo.backend
            .find_reference(&issue_ref(&public(6), issue))
            .and_then(|mut reference| reference.delete())
            .expect("deleted");
        let config = config(Standing::Live, 8);
        let read = super::read(&repo, &public(7), &config, &mut HashSet::new()).expect("read");
        assert_eq!(read.copies, Vec::new());
        assert!(
            read.skipped
                .iter()
                .any(|line| line.contains(&issue.to_string()) && line.contains("diverged")),
            "{:?}",
            read.skipped
        );
        let whys: Vec<&str> = read.kept_out.iter().map(|kept| kept.why.as_str()).collect();
        assert_eq!(
            whys,
            [
                "its histories from your nodes have diverged. rad carry does not copy it while they stay diverged, and a change to this issue from the Radicle CLI would take in every side as yours. See https://github.com/maninak/radicle-carry#comments-reviews-and-issues"
            ]
        );
    }

    /// A change from the Radicle CLI takes in every tip's whole history, so where a live node's
    /// change is built on the reported tablet's, whose own ref this repo does not have, it
    /// would publish the tablet's change as yours, and no advice is given.
    #[test]
    fn a_diverged_object_over_a_reported_nodes_change_is_kept_out_without_advice() {
        let (_dir, repo, issue, own, ..) = diverged();
        let user = radicle::crypto::SigningKey::from(key(7));
        let ref_of = |node: u8| issue_ref(&public(node), issue);
        // The laptop's ref aside, so the new change builds on the tablet's and the phone's only
        repo.backend
            .find_reference(&ref_of(7))
            .and_then(|mut reference| reference.delete())
            .expect("deleted");
        let built = issue::Cache::no_cache(&repo, &user)
            .expect("issues")
            .get_mut(&ObjectId::from(issue))
            .expect("the issue")
            .comment("on the tablet's change", issue, [])
            .expect("a comment");
        let built = stamped(&repo, issue, built, 9);
        for (node, tip) in [(9, built), (7, own)] {
            repo.backend
                .reference(&ref_of(node), tip.into(), true, "test")
                .expect("the ref");
        }
        repo.backend
            .find_reference(&ref_of(6))
            .and_then(|mut reference| reference.delete())
            .expect("deleted");
        let mut config = reported_tablet(config(Standing::Live, 8));
        config.carriers.push(config_carrier(9));
        let read = super::read(&repo, &public(7), &config, &mut HashSet::new()).expect("read");
        assert_eq!(read.copies, Vec::new());
        let whys: Vec<&str> = read.kept_out.iter().map(|kept| kept.why.as_str()).collect();
        assert_eq!(
            whys,
            [
                "its histories from your nodes have diverged. rad carry does not copy it while they stay diverged, and a change to this issue from the Radicle CLI would take in every side as yours. See https://github.com/maninak/radicle-carry#comments-reviews-and-issues"
            ]
        );
    }

    /// A change from the Radicle CLI takes in every tip, so where the reported tablet's change
    /// of yours is among them, a row that advised one would publish it as yours. No kept-out
    /// row tells the user to make one.
    #[test]
    fn a_redaction_kept_out_over_a_reported_nodes_change_gives_no_advice() {
        let (_dir, repo) = storage();
        let (issue, laptop) = issue_with_comment(&repo);
        let id = ObjectId::from(issue);
        let mine = issue_ref(&public(7), issue);
        let set = |name: &str, tip: Oid| {
            repo.backend
                .reference(name, tip.into(), true, "test")
                .expect("the ref");
        };
        let user = radicle::crypto::SigningKey::from(key(7));
        let mut issues = issue::Cache::no_cache(&repo, &user).expect("issues");
        set(&mine, laptop);
        let redaction = issues
            .get_mut(&id)
            .expect("the issue")
            .redact_comment(laptop)
            .expect("redacted");
        let redaction = stamped(&repo, issue, redaction, 8);
        // The tablet's change on the laptop's, written with no ref of the phone's in view
        set(&mine, laptop);
        let labelled = issues
            .get_mut(&id)
            .expect("the issue")
            .label(["leaked".parse().expect("a label")])
            .expect("a change");
        let tablet = stamped(&repo, issue, labelled, 6);
        set(&mine, laptop);
        set(&issue_ref(&public(6), issue), tablet);
        set(&issue_ref(&public(8), issue), redaction);
        let config = reported_tablet(config(Standing::Live, 8));
        let read = super::read(&repo, &public(7), &config, &mut HashSet::new()).expect("read");
        assert_eq!(read.copies, Vec::new());
        let whys: Vec<String> = read.kept_out.into_iter().map(|kept| kept.why).collect();
        assert_eq!(
            whys,
            [
                format!(
                    "the change {redaction} from phone deletes the comment, revision or review {laptop}, which phone did not make. rad carry does not copy that change or any built on it, and a change to this issue from the Radicle CLI would take the deletion in as yours. See https://github.com/maninak/radicle-carry#comments-reviews-and-issues"
                ),
                "tablet, which you reported, signed changes to it as you that your namespace lacks. A change to this issue from the Radicle CLI would publish them as yours. See https://github.com/maninak/radicle-carry#comments-reviews-and-issues".to_owned(),
            ]
        );
    }

    /// A stamp does not cover a change's parents, so whoever has your Radicle CLI's private
    /// key can commit the live phone's change again on top of the reported tablet's. That tip
    /// carries the phone's stamp, and is still not copied, even in the phone's own namespace.
    #[test]
    fn a_live_change_committed_again_on_a_reported_one_is_not_copied() {
        let (_dir, repo, issue, _, phone, tablet) = diverged();
        // Your ref back at the root, so the phone's change is new to it
        repo.backend
            .reference(&issue_ref(&public(7), issue), issue.into(), true, "test")
            .expect("the ref");
        let graft = signed_again(&repo, phone, true, |headers| {
            headers.replacen(&format!("parent {issue}"), &format!("parent {tablet}"), 1)
        });
        for namespace in [public(8), public(6)] {
            repo.backend
                .find_reference(&issue_ref(&namespace, issue))
                .and_then(|mut reference| reference.delete())
                .expect("deleted");
        }
        repo.backend
            .reference(&issue_ref(&public(8), issue), graft.into(), true, "test")
            .expect("the ref");
        let config = reported_tablet(config(Standing::Live, 8));
        let read = super::read(&repo, &public(7), &config, &mut HashSet::new()).expect("read");
        assert_eq!(read.copies, Vec::new());
        assert!(
            read.skipped
                .iter()
                .any(|line| line.contains("was reported")),
            "{:?}",
            read.skipped
        );
    }

    /// A stolen node can commit a live phone's old change again with other parents and sign it
    /// again as you, and the phone's stamp on it still verifies, as a stamp covers no parents.
    /// Over your newer change it would apply as your newest action. In a stranger's namespace
    /// it is no candidate and keeps nothing out, and in the phone's own, as when the phone
    /// built on it, it is kept out and status lists it.
    #[test]
    fn a_change_committed_again_under_other_parents_is_not_copied() {
        let (_dir, repo) = storage();
        let (issue, comment) = issue_with_comment(&repo);
        let phone = stamped(&repo, issue, comment, 8);
        let user = radicle::crypto::SigningKey::from(key(7));
        let mut issues = issue::Cache::no_cache(&repo, &user).expect("issues");
        let set = |namespace: u8, tip: Oid| {
            repo.backend
                .reference(
                    &issue_ref(&public(namespace), issue),
                    tip.into(),
                    true,
                    "test",
                )
                .expect("the ref");
        };
        set(7, phone);
        set(8, phone);
        let laptop = issues
            .get_mut(&ObjectId::from(issue))
            .expect("the issue")
            .comment("from the laptop", issue, [])
            .expect("a comment");
        set(7, laptop);
        let over_laptop = signed_again(&repo, phone, true, |headers| {
            headers.replacen(&format!("parent {issue}"), &format!("parent {laptop}"), 1)
        });
        // The same parent with another committer is another commit over the root
        let over_root = signed_again(&repo, phone, true, |headers| {
            headers.replacen("committer ", "committer x", 1)
        });
        let config = config(Standing::Live, 8);
        let mut grafts = Vec::new();
        for graft in [over_laptop, over_root] {
            assert_ne!(graft, phone);
            grafts.push(graft);
            set(8, phone);
            set(5, graft);
            let read = super::read(&repo, &public(7), &config, &mut HashSet::new()).expect("read");
            assert_eq!(read.copies, Vec::new(), "{:?}", read.skipped);
            assert_eq!(read.kept_out, Vec::new());
            assert!(
                read.skipped.iter().any(
                    |line| line.contains(&format!("{graft}")) && line.contains("own namespace")
                ),
                "{:?}",
                read.skipped
            );
            set(8, graft);
            let read = super::read(&repo, &public(7), &config, &mut HashSet::new()).expect("read");
            assert_eq!(read.copies, Vec::new(), "{:?}", read.skipped);
            assert!(
                read.skipped
                    .iter()
                    .any(|line| line.contains("same signed content")
                        && line.contains(&phone.to_string())),
                "{:?}",
                read.skipped
            );
            assert_eq!(read.kept_out.len(), 1, "{:?}", read.kept_out);
        }
        // The phone's next change copies while a stranger's copy sits beside it
        repo.backend
            .find_reference(&issue_ref(&public(5), issue))
            .and_then(|mut reference| reference.delete())
            .expect("deleted");
        set(8, phone);
        let next = issues
            .get_mut(&ObjectId::from(issue))
            .expect("the issue")
            .comment("again from the phone", issue, [])
            .expect("a comment");
        let next = stamped(&repo, issue, next, 8);
        set(7, laptop);
        set(8, next);
        set(5, grafts[0]);
        let read = super::read(&repo, &public(7), &config, &mut HashSet::new()).expect("read");
        assert_eq!(read.kept_out, Vec::new());
        assert_eq!(read.copies.len(), 1, "{:?}", read.skipped);
        assert_eq!(read.copies[0].to, next);
    }

    /// Radicle 1.10.3 and an older Grove sign a change over its tree alone, and the `radicle`
    /// crate drops one its author's own ref does not reach. A live phone's is still copied.
    #[test]
    fn a_change_signed_over_its_tree_alone_is_copied() {
        let (_dir, repo) = storage();
        let (issue, comment) = issue_with_comment(&repo);
        for is_dual in [true, false] {
            let phone = stamped_in_form(&repo, Kind::Issue, issue, comment, 8, is_dual);
            repo.backend
                .reference(&issue_ref(&public(8), issue), phone.into(), true, "test")
                .expect("the ref");
            let config = config(Standing::Live, 8);
            let read = super::read(&repo, &public(7), &config, &mut HashSet::new()).expect("read");
            assert_eq!(read.copies.len(), 1, "{:?}", read.skipped);
        }
    }

    /// The same of a patch: a report still names one a stolen phone opened that way, and so
    /// reads a merge of one, also when a stranger's ref for it names another patch.
    #[test]
    fn a_patch_signed_over_its_tree_alone_is_read() {
        let (_dir, repo) = storage();
        let user = radicle::crypto::SigningKey::from(key(7));
        let who = raw::Signature::now("x", "x@x").expect("a signature");
        let tree = repo.backend.treebuilder(None).expect("a tree");
        let tree = repo.backend.find_tree(tree.write().expect("a tree"));
        let head = repo
            .backend
            .commit(None, &who, &who, "x", &tree.expect("a tree"), &[])
            .expect("a commit");
        let mut patches = patch::Cache::no_cache(&repo, &user).expect("patches");
        let title = cob::Title::new("p").expect("a title");
        let target = patch::MergeTarget::Delegates;
        let opened = patches
            .create(title, "", target.clone(), head, head, &[])
            .expect("a patch");
        let opened: Oid = **opened.id();
        let mine = carried::patch_ref(&public(7), &opened.into());
        let phone_patches = [true, false]
            .map(|is_dual| stamped_in_form(&repo, Kind::Patch, opened, opened, 8, is_dual));
        for patch in phone_patches {
            let phones = carried::patch_ref(&public(8), &patch.into());
            repo.backend
                .reference(&phones, patch.into(), true, "test")
                .expect("the ref");
        }
        let mut mine = repo.backend.find_reference(&mine).expect("the ref");
        mine.delete().expect("deleted");
        let open = || carried::open_revisions_on(&repo, &public(7), &public(8)).expect("read");
        assert_eq!(open(), ["R1 \"p\"", "R1 \"p\""]);
        let stranger = radicle::crypto::SigningKey::from(key(9));
        let title = cob::Title::new("q").expect("a title");
        let mut others = patch::Cache::no_cache(&repo, &stranger).expect("patches");
        let other = others
            .create(title, "", target, head, head, &[])
            .expect("a patch");
        let other: Oid = **other.id();
        for patch in phone_patches {
            repo.backend
                .reference(
                    &carried::patch_ref(&public(9), &patch.into()),
                    other.into(),
                    true,
                    "test",
                )
                .expect("the ref");
        }
        assert_eq!(open(), ["R1 \"p\"", "R1 \"p\""]);
    }

    /// The node's cache as Radicle 1.10.3 lays it out and as 1.11.0 does. The `radicle` crate
    /// refuses the older one, and every push failed on it.
    #[test]
    fn the_patch_cache_of_either_radicle_release_is_read() {
        let dir = tempfile::tempdir().expect("a temp dir");
        let rid: RepoId = "rad:z2vj8AW1HqtMjqPBxTT85NJHKys1P".parse().expect("a RID");
        let oid = |byte: &str| byte.repeat(20);
        let patch = format!(
            r#"{{"title":"x","revisions":{{"{}":{{"oid":"{}","base":"{}"}},"{}":null}}}}"#,
            oid("01"),
            oid("02"),
            oid("03"),
            oid("04"),
        );
        let last = ["", ", unreachable_authors text not null default '[]'"];
        for (layout, last) in last.into_iter().enumerate() {
            let path = dir.path().join(layout.to_string());
            let db = sqlite::open(&path).expect("a database");
            db.execute(format!(
                "create table patches (id text primary key, repo text not null, patch text{last});
                 insert into patches (id, repo, patch) values
                   ('{}', '{rid}', '{patch}'), ('{}', '{rid}', null), ('{}', 'rad:z3', '{patch}')",
                oid("01"),
                oid("05"),
                oid("06"),
            ))
            .expect("rows");
            let heads = cached_heads(&path, rid).expect("read");
            let head = oid("02").parse().expect("an oid");
            let id = oid("01").parse().expect("an oid");
            assert_eq!(heads, BTreeMap::from([(id, BTreeSet::from([head]))]));
        }
    }

    /// A live node can redact or edit only your work that it made itself. Its redaction or
    /// edit of the laptop's comment is kept out, since nothing copied can bring that text
    /// back, and its redaction of its own comment is copied.
    #[test]
    fn a_redaction_or_edit_of_your_work_another_node_made_is_not_copied() {
        let (_dir, repo) = storage();
        let (issue, laptop) = issue_with_comment(&repo);
        let id = ObjectId::from(issue);
        let mine = issue_ref(&public(7), issue);
        let phones = issue_ref(&public(8), issue);
        let set = |name: &str, tip: Oid| {
            repo.backend
                .reference(name, tip.into(), true, "test")
                .expect("the ref");
        };
        let user = radicle::crypto::SigningKey::from(key(7));
        let mut issues = issue::Cache::no_cache(&repo, &user).expect("issues");
        set(&mine, laptop);
        let redaction = issues
            .get_mut(&id)
            .expect("the issue")
            .redact_comment(laptop)
            .expect("redacted");
        let redaction = stamped(&repo, issue, redaction, 8);
        set(&mine, laptop);
        set(&phones, redaction);
        let config = config(Standing::Live, 8);
        let read = super::read(&repo, &public(7), &config, &mut HashSet::new()).expect("read");
        assert_eq!(read.copies, Vec::new());
        assert!(
            read.skipped
                .iter()
                .any(|line| line
                    .contains(&format!("deletes the comment, revision or review {laptop}"))),
            "{:?}",
            read.skipped
        );
        assert_eq!(
            read.kept_out
                .iter()
                .map(|kept| kept.subject.clone())
                .collect::<Vec<_>>(),
            vec![format!("Issue {} \"an issue\"", &issue.to_string()[..7])]
        );

        repo.backend
            .find_reference(&phones)
            .and_then(|mut reference| reference.delete())
            .expect("deleted");
        // The laptop opened the issue and wrote the comment, so the phone may edit neither
        for (case, expected) in [
            (0, format!("edits the comment, revision or review {laptop}")),
            (1, "edits the title of this issue".to_owned()),
            (2, "edits the description of this issue".to_owned()),
        ] {
            let mut opened = issues.get_mut(&id).expect("the issue");
            let edit = match case {
                0 => opened.edit_comment(laptop, "rewritten", []),
                1 => opened.edit(cob::Title::new("retitled").expect("a title")),
                _ => opened.edit_description("rewritten", []),
            }
            .expect("edited");
            let edit = stamped(&repo, issue, edit, 8);
            set(&mine, laptop);
            set(&phones, edit);
            let read = super::read(&repo, &public(7), &config, &mut HashSet::new()).expect("read");
            assert_eq!(read.copies, Vec::new());
            assert!(
                read.skipped.iter().any(|line| line.contains(&expected)),
                "{:?}",
                read.skipped
            );
            assert_eq!(read.kept_out.len(), 1, "{:?}", read.kept_out);
            repo.backend
                .find_reference(&phones)
                .and_then(|mut reference| reference.delete())
                .expect("deleted");
        }

        let comment = issues
            .get_mut(&id)
            .expect("the issue")
            .comment("from the phone", issue, [])
            .expect("a comment");
        let comment = stamped(&repo, issue, comment, 8);
        set(&mine, comment);
        let redaction = issues
            .get_mut(&id)
            .expect("the issue")
            .redact_comment(comment)
            .expect("redacted");
        let redaction = stamped(&repo, issue, redaction, 8);
        set(&mine, laptop);
        set(&phones, redaction);
        let read = super::read(&repo, &public(7), &config, &mut HashSet::new()).expect("read");
        assert_eq!(read.skipped, Vec::<String>::new());
        assert_eq!(read.kept_out, Vec::new());
        assert_eq!(read.copies.len(), 1);
        assert_eq!(read.copies[0].to, redaction);

        // A delegate's edit from the phone of what someone else wrote is no work of yours, so
        // it is copied
        repo.backend
            .find_reference(&phones)
            .and_then(|mut reference| reference.delete())
            .expect("deleted");
        let stranger = radicle::crypto::SigningKey::from(key(9));
        let theirs = issue::Cache::no_cache(&repo, &stranger)
            .expect("issues")
            .get_mut(&id)
            .expect("the issue")
            .comment("from a contributor", issue, [])
            .expect("a comment");
        set(&issue_ref(&public(9), issue), theirs);
        let edit = issues
            .get_mut(&id)
            .expect("the issue")
            .edit_comment(theirs, "tidied", [])
            .expect("edited");
        let edit = stamped(&repo, issue, edit, 8);
        set(&mine, laptop);
        set(&phones, edit);
        let read = super::read(&repo, &public(7), &config, &mut HashSet::new()).expect("read");
        assert_eq!(read.kept_out, Vec::new(), "{:?}", read.skipped);
        assert_eq!(read.copies.len(), 1, "{:?}", read.skipped);
        assert_eq!(read.copies[0].to, edit);
    }

    /// A change of another kind under a live node's tip hides nothing: the reported tablet's
    /// change under it still keeps the tip out, and heartwood applies no such tip either.
    #[test]
    fn a_change_of_another_kind_under_a_tip_hides_nothing_under_it() {
        let (_dir, repo, issue, _, phone, tablet) = diverged();
        repo.backend
            .reference(&issue_ref(&public(7), issue), issue.into(), true, "test")
            .expect("the ref");
        let user = radicle::crypto::SigningKey::from(key(7));
        let identity = repo.identity_head().expect("the identity");
        let other = repo
            .backend
            .store(
                Some(identity),
                Vec::new(),
                &user,
                cob::change::Template {
                    version: Default::default(),
                    type_name: patch::TYPENAME.clone(),
                    tips: vec![tablet],
                    message: "another kind".to_owned(),
                    embeds: Vec::new(),
                    contents: cob::Contents::new(
                        cob::store::encoding::encode(issue::Action::Label {
                            labels: Default::default(),
                        })
                        .expect("json"),
                    ),
                },
            )
            .expect("a change")
            .id;
        let graft = signed_again(&repo, phone, true, |headers| {
            headers.replacen(
                &format!("parent {issue}"),
                &format!("parent {issue}\nparent {other}"),
                1,
            )
        });
        for namespace in [public(8), public(6)] {
            repo.backend
                .find_reference(&issue_ref(&namespace, issue))
                .and_then(|mut reference| reference.delete())
                .expect("deleted");
        }
        repo.backend
            .reference(&issue_ref(&public(8), issue), graft.into(), true, "test")
            .expect("the ref");
        // The tablet is live too, so the change of another kind is all that refuses the tip
        let mut config = config(Standing::Live, 8);
        let mut tablet = config.carriers[0].clone();
        tablet.nid = public(6);
        tablet.name = "tablet".to_owned();
        config.carriers.push(tablet);
        let read = super::read(&repo, &public(7), &config, &mut HashSet::new()).expect("read");
        assert_eq!(read.copies, Vec::new());
        assert!(
            read.skipped[0].contains("heartwood does not apply it"),
            "{:?}",
            read.skipped
        );
    }

    /// A change this node cannot read under a live node's tip cannot be judged, so the tip is not
    /// copied, though its history still reaches the object's first change by another parent.
    /// heartwood does not apply it either.
    #[test]
    fn a_tip_over_a_change_that_cannot_be_read_is_not_copied() {
        let (_dir, repo) = storage();
        let (issue, comment) = issue_with_comment(&repo);
        let phone = stamped(&repo, issue, comment, 8);
        // With a manifest, because heartwood takes a parent without one for a commit of code
        let manifest = repo.backend.blob(b"{}").expect("a blob");
        let mut tree = repo.backend.treebuilder(None).expect("a tree");
        tree.insert("manifest", manifest, 0o100644)
            .expect("an entry");
        let tree = tree.write().expect("the tree");
        let who = raw::Signature::new("x", "x", &raw::Time::new(1, 0)).expect("a signature");
        let unreadable: Oid = repo
            .backend
            .commit(
                None,
                &who,
                &who,
                "no change",
                &repo.backend.find_tree(tree).expect("the tree"),
                &[],
            )
            .expect("a commit")
            .into();
        assert!(repo.load(unreadable).is_err());
        let tip = signed_again(&repo, phone, true, |headers| {
            let parent = format!("parent {issue}");
            headers.replacen(&parent, &format!("{parent}\nparent {unreadable}"), 1)
        });
        repo.backend
            .reference(&issue_ref(&public(8), issue), tip.into(), true, "test")
            .expect("the ref");
        let read = super::read(
            &repo,
            &public(7),
            &config(Standing::Live, 8),
            &mut HashSet::new(),
        )
        .expect("read");
        assert_eq!(read.copies, Vec::new());
        assert!(
            read.skipped[0].contains("heartwood does not apply it"),
            "{:?}",
            read.skipped
        );
    }

    /// The merge step alone decides what is merged. A phone's change on top of its own Merge of
    /// yours waits until your default branch has the merged commit.
    #[test]
    fn a_merge_of_yours_is_not_copied_before_it_is_pushed() {
        let (_dir, repo) = storage();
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
        let alice = radicle::crypto::SigningKey::from(key(9));
        let mut patches = patch::Cache::no_cache(&repo, &alice).expect("patches");
        let id = *patches
            .create(
                cob::Title::new("a patch").expect("a title"),
                "",
                patch::MergeTarget::Delegates,
                base,
                base,
                &[],
            )
            .expect("a patch")
            .id();
        let user = radicle::crypto::SigningKey::from(key(7));
        let mut patches = patch::Cache::no_cache(&repo, &user).expect("patches");
        let mut opened = patches.get_mut(&id).expect("the patch");
        let (revision, _) = opened.latest();
        drop(opened.merge(revision, base.into()).expect("merged"));
        let mine = format!(
            "refs/namespaces/{}/refs/cobs/{}/{}",
            public(7),
            patch::TYPENAME.as_str(),
            *id
        );
        let merge: Oid = repo.backend.refname_to_id(&mine).expect("the merge").into();
        let merge = stamped_as(&repo, Kind::Patch, *id, merge, 8);
        repo.backend
            .find_reference(&mine)
            .and_then(|mut reference| reference.delete())
            .expect("deleted");
        repo.backend
            .reference(
                &format!(
                    "refs/namespaces/{}/refs/cobs/{}/{}",
                    public(8),
                    patch::TYPENAME.as_str(),
                    *id
                ),
                merge.into(),
                true,
                "test",
            )
            .expect("the ref");
        let config = config(Standing::Live, 8);
        let read = super::read(&repo, &public(7), &config, &mut HashSet::new()).expect("read");
        assert_eq!(read.copies, Vec::new());
        assert!(
            read.skipped.iter().any(|line| line.contains("has a Merge")),
            "{:?}",
            read.skipped
        );
        repo.backend
            .reference(
                &format!("refs/namespaces/{}/refs/heads/master", public(7)),
                base,
                true,
                "test",
            )
            .expect("the branch");
        let read = super::read(&repo, &public(7), &config, &mut HashSet::new()).expect("read");
        assert_eq!(read.copies.len(), 1, "{:?}", read.skipped);
        assert_eq!(read.copies[0].to, merge);
    }

    /// Anyone can point a ref of another kind of object at a carrier's patch change. Read as
    /// an issue it is no candidate, and that says nothing of it as a patch, so its copy goes on.
    #[test]
    fn a_ref_of_another_kind_at_a_carriers_change_does_not_stop_its_copy() {
        let (_dir, repo) = storage();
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
        let alice = radicle::crypto::SigningKey::from(key(9));
        let mut patches = patch::Cache::no_cache(&repo, &alice).expect("patches");
        let id = *patches
            .create(
                cob::Title::new("a patch").expect("a title"),
                "",
                patch::MergeTarget::Delegates,
                base,
                base,
                &[],
            )
            .expect("a patch")
            .id();
        let user = radicle::crypto::SigningKey::from(key(7));
        let mut patches = patch::Cache::no_cache(&repo, &user).expect("patches");
        let mut opened = patches.get_mut(&id).expect("the patch");
        let (revision, _) = opened.latest();
        drop(opened.merge(revision, base.into()).expect("merged"));
        let mine = format!(
            "refs/namespaces/{}/refs/cobs/{}/{}",
            public(7),
            patch::TYPENAME.as_str(),
            *id
        );
        let merge: Oid = repo.backend.refname_to_id(&mine).expect("the merge").into();
        let merge = stamped_as(&repo, Kind::Patch, *id, merge, 8);
        repo.backend
            .find_reference(&mine)
            .and_then(|mut reference| reference.delete())
            .expect("deleted");
        repo.backend
            .reference(
                &format!(
                    "refs/namespaces/{}/refs/cobs/{}/{}",
                    public(8),
                    patch::TYPENAME.as_str(),
                    *id
                ),
                merge.into(),
                true,
                "test",
            )
            .expect("the ref");
        repo.backend
            .reference(
                &format!("refs/namespaces/{}/refs/heads/master", public(7)),
                base,
                true,
                "test",
            )
            .expect("the branch");
        repo.backend
            .reference(
                &format!(
                    "refs/namespaces/{}/refs/cobs/{}/{base}",
                    public(5),
                    issue::TYPENAME.as_str(),
                ),
                merge.into(),
                true,
                "test",
            )
            .expect("the planted ref");
        let mut others = HashSet::new();
        let config = config(Standing::Live, 8);
        for pass in 0..2 {
            let read = super::read(&repo, &public(7), &config, &mut others).expect("read");
            assert_eq!(read.copies.len(), 1, "pass {pass}: {:?}", read.skipped);
            assert_eq!(read.copies[0].to, merge);
        }
    }

    /// After rad carry pushes the phone's merge, heartwood's own Merge sits on your side alone
    /// until the phone syncs it, so a comment the phone writes before then diverges from it.
    /// That waits with no status row, as the patch is merged and the phone's next change after
    /// it syncs clears it, and a change of yours from the phone ahead of your side is a real
    /// divergence.
    #[test]
    fn a_side_ahead_only_by_the_pushed_merge_waits_quietly() {
        let (_dir, repo) = storage();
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
        repo.backend
            .reference(
                &format!("refs/namespaces/{}/refs/heads/master", public(7)),
                base,
                true,
                "test",
            )
            .expect("the branch");
        let alice = radicle::crypto::SigningKey::from(key(9));
        let id = *patch::Cache::no_cache(&repo, &alice)
            .expect("patches")
            .create(
                cob::Title::new("a patch").expect("a title"),
                "",
                patch::MergeTarget::Delegates,
                base,
                base,
                &[],
            )
            .expect("a patch")
            .id();
        let name = |node: u8| {
            format!(
                "refs/namespaces/{}/refs/cobs/{}/{}",
                public(node),
                patch::TYPENAME.as_str(),
                *id
            )
        };
        let set = |node: u8, tip: Oid| {
            repo.backend
                .reference(&name(node), tip.into(), true, "test")
                .expect("the ref");
        };
        let user = radicle::crypto::SigningKey::from(key(7));
        let mut patches = patch::Cache::no_cache(&repo, &user).expect("patches");
        let mut opened = patches.get_mut(&id).expect("the patch");
        let (revision, _) = opened.latest();
        let merge = opened.merge(revision, base.into()).expect("merged").entry;
        let merge = stamped_as(&repo, Kind::Patch, *id, merge, 8);
        set(7, merge);
        set(8, merge);
        let pushed = patches
            .get_mut(&id)
            .expect("the patch")
            .merge(revision, base.into())
            .expect("heartwood's merge")
            .entry;
        set(7, merge);
        let comment = patches
            .get_mut(&id)
            .expect("the patch")
            .comment(revision, "thanks, merged", None, None, [])
            .expect("a comment");
        let comment = stamped_as(&repo, Kind::Patch, *id, comment, 8);
        set(7, pushed);
        set(8, comment);
        let config = config(Standing::Live, 8);
        let read = super::read(&repo, &public(7), &config, &mut HashSet::new()).expect("read");
        assert_eq!(read.copies, Vec::new());
        assert_eq!(read.kept_out, Vec::new());
        assert!(
            read.skipped
                .iter()
                .any(|line| line.contains("has not synced yet")),
            "{:?}",
            read.skipped
        );
        // Your side ahead by a change of yours the phone made is no merge rad carry pushed
        set(7, merge);
        set(8, merge);
        let other = patches
            .get_mut(&id)
            .expect("the patch")
            .comment(revision, "from the phone too", None, None, [])
            .expect("a comment");
        let other = stamped_as(&repo, Kind::Patch, *id, other, 8);
        set(7, other);
        set(8, comment);
        let read = super::read(&repo, &public(7), &config, &mut HashSet::new()).expect("read");
        assert_eq!(read.kept_out.len(), 1);
    }

    /// heartwood's merge push writes a Merge whose parents are every namespace's tip of each
    /// patch it merges, so a change of yours the reported phone wrote there would be published
    /// as yours. The merge waits while one is there, and a live phone's change lets it go.
    #[test]
    fn a_merge_waits_while_any_namespace_has_a_change_of_yours_no_live_node_made() {
        let (_dir, repo) = storage();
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
        let alice = radicle::crypto::SigningKey::from(key(9));
        let id = *patch::Cache::no_cache(&repo, &alice)
            .expect("patches")
            .create(
                cob::Title::new("a patch").expect("a title"),
                "",
                patch::MergeTarget::Delegates,
                base,
                base,
                &[],
            )
            .expect("a patch")
            .id();
        let user = radicle::crypto::SigningKey::from(key(7));
        let mut patches = patch::Cache::no_cache(&repo, &user).expect("patches");
        let mut opened = patches.get_mut(&id).expect("the patch");
        let (revision, _) = opened.latest();
        let comment = opened
            .comment(revision, "from the phone", None, None, [])
            .expect("a comment");
        let comment = stamped_as(&repo, Kind::Patch, *id, comment, 8);
        let name = |node: u8| {
            format!(
                "refs/namespaces/{}/refs/cobs/{}/{}",
                public(node),
                patch::TYPENAME.as_str(),
                *id
            )
        };
        // Your namespace never took the phone's comment in
        repo.backend
            .find_reference(&name(7))
            .and_then(|mut reference| reference.delete())
            .expect("deleted");
        repo.backend
            .reference(&name(8), comment.into(), true, "test")
            .expect("the ref");
        let pushed = HashSet::from([Oid::from(base)]);
        let none = BTreeMap::new();
        assert_eq!(
            unchosen(
                &repo,
                &public(7),
                &config(Standing::Reported, 8),
                &pushed,
                &none
            )
            .expect("read"),
            vec![Unchosen {
                patch: *id,
                what: format!(
                    "a change of yours from phone, which you reported ({})",
                    short(comment)
                ),
                publishes: Publishes::Yours,
                next: Some(
                    "The wait lasts as long as the Radicle CLI's node stores that change"
                        .to_owned()
                ),
            }]
        );
        assert_eq!(
            unchosen(
                &repo,
                &public(7),
                &config(Standing::Live, 8),
                &pushed,
                &none
            )
            .expect("read"),
            Vec::new()
        );
        // Your Radicle CLI's private key makes this stamp, so it vouches for no node
        let forged = stamped_as(&repo, Kind::Patch, *id, comment, 7);
        repo.backend
            .reference(&name(8), forged.into(), true, "test")
            .expect("the ref");
        let live = config(Standing::Live, 8);
        let found = unchosen(&repo, &public(7), &live, &pushed, &none).expect("read");
        assert_eq!(found.len(), 1);
        assert_eq!(found[0].publishes, Publishes::Yours);
        // A push whose range has no revision head of the patch writes no Merge on it
        assert_eq!(
            unchosen(
                &repo,
                &public(7),
                &config(Standing::Reported, 8),
                &HashSet::new(),
                &none
            )
            .expect("read"),
            Vec::new()
        );
    }

    /// The check before a merge push cannot see a change the node fetches after it, and
    /// heartwood's Merge takes that change in with every namespace's tip. So after the push, a
    /// change of yours your namespace gained from another namespace that no live node of yours
    /// stamped is named. The Merge heartwood wrote, in your namespace alone, is not.
    #[test]
    fn a_change_a_merge_push_took_in_from_a_reported_node_is_named_after_it() {
        let (_dir, repo) = storage();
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
        let alice = radicle::crypto::SigningKey::from(key(9));
        let id = *patch::Cache::no_cache(&repo, &alice)
            .expect("patches")
            .create(
                cob::Title::new("a patch").expect("a title"),
                "",
                patch::MergeTarget::Delegates,
                base,
                base,
                &[],
            )
            .expect("a patch")
            .id();
        let name = |node: u8| {
            format!(
                "refs/namespaces/{}/refs/cobs/{}/{}",
                public(node),
                patch::TYPENAME.as_str(),
                *id
            )
        };
        let set = |node: u8, tip: Oid| {
            repo.backend
                .reference(&name(node), tip.into(), true, "test")
                .expect("the ref");
        };
        let user = radicle::crypto::SigningKey::from(key(7));
        let mut patches = patch::Cache::no_cache(&repo, &user).expect("patches");
        let opened = patches.get_mut(&id).expect("the patch");
        let (revision, _) = opened.latest();
        let start = repo
            .backend
            .refname_to_id(&name(9))
            .map(Oid::from)
            .expect("the author's ref");
        let redaction = patches
            .get_mut(&id)
            .expect("the patch")
            .comment(revision, "from the lost phone", None, None, [])
            .expect("a comment");
        let redaction = stamped_as(&repo, Kind::Patch, *id, redaction, 8);
        set(8, redaction);
        set(7, start);
        let before = own_patch_tips(&repo, &public(7)).expect("read");
        // heartwood's Merge, written in your namespace alone over every namespace's tip
        let merge = patches
            .get_mut(&id)
            .expect("the patch")
            .merge(revision, base.into())
            .expect("heartwood's merge")
            .entry;
        set(7, merge);
        let found =
            published(&repo, &public(7), &config(Standing::Reported, 8), &before).expect("read");
        assert_eq!(
            found
                .iter()
                .map(|found| (found.patch, found.what.clone(), found.publishes))
                .collect::<Vec<_>>(),
            [(
                *id,
                format!(
                    "a change of yours from phone, which you reported ({})",
                    short(redaction)
                ),
                Publishes::Yours
            )]
        );
        let found =
            published(&repo, &public(7), &config(Standing::Live, 8), &before).expect("read");
        assert_eq!(found, Vec::new());
        // A tip of yours that cannot load hides what the push took in, so it is not clean
        set(7, Oid::from(tree.id()));
        let found =
            published(&repo, &public(7), &config(Standing::Live, 8), &before).expect("read");
        assert_eq!(
            found
                .iter()
                .map(|found| (found.patch, found.publishes))
                .collect::<Vec<_>>(),
            [(*id, Publishes::Unknown)]
        );
        set(7, merge);
        // Nothing advanced, so nothing was published
        let found = published(
            &repo,
            &public(7),
            &config(Standing::Reported, 8),
            &own_patch_tips(&repo, &public(7)).expect("read"),
        )
        .expect("read");
        assert_eq!(found, Vec::new());
    }
}

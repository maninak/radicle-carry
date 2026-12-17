//! The copy step: changes to issues and patches that a node you added signed with your Radicle
//! CLI's private key, and published in its own namespace, are copied into your namespace, so a
//! node that fetches only you and the nodes it follows sees them too.
//!
//! A change is judged by the node stamp of the change at the tip, never by the namespace that
//! holds it, so a change a paused, removed or reported node made is not copied wherever it is
//! found. What a live node's change builds on comes along with it, as heartwood carries every
//! parent of a change.
//!
//! Each copy is a `git push rad` with no force, so git refuses any move that is not a
//! fast-forward and a ref the Radicle CLI wrote in between is never rewound. When your ref and a
//! tip each hold changes the other lacks, one new change signed with your Radicle CLI's private
//! key joins exactly those, and nothing else storage holds.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::path::Path;
use std::process::Stdio;

use radicle::Profile;
use radicle::cob::change::Storage as _;
use radicle::cob::{self, Evaluate, ObjectId, Op, TypeName, issue, patch};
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

/// What a copy writes at your ref of one object.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Step {
    /// Your ref moves forward to this tip, which holds everything your ref held.
    Forward(Oid),
    /// A new change of yours whose parents are these, your ref's tip among them when you have one.
    Join(Vec<Oid>),
}

/// One object's copy.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Copy {
    pub kind: Kind,
    pub object: Oid,
    pub step: Step,
    /// The nodes whose stamps the copied tips carry.
    pub nodes: Vec<NodeId>,
    pub title: String,
}

/// What `read` found, for the log.
#[derive(Debug, Default)]
pub struct Read {
    pub copies: Vec<Copy>,
    /// Tips not copied, each with why.
    pub skipped: Vec<String>,
    /// Tips held back as they redact or edit your work their node did not make or repeat a
    /// change of yours, which `rad carry status` shows, as one may be a lost node erasing your
    /// work or anyone replaying it, and joins held back as they could undo a label change.
    pub held: Vec<Held>,
}

/// A tip held back as it redacts or edits your work its node did not make, or repeats a
/// change of yours, or a join held back as it could undo a label change it does not hold.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Held {
    /// Which object, such as `Issue "Crash on start"`.
    pub subject: String,
    pub why: String,
}

/// What your ref of one object needs, from the tips of live nodes it lacks. `holds(a, b)` says
/// whether `a`'s history holds `b`, `a` included. A tip your ref holds needs nothing, a tip that
/// holds your ref and every other tip is a fast-forward, and anything else is a join of the
/// tips no other one holds.
pub fn decide(own: Option<Oid>, tips: &[Oid], holds: impl Fn(Oid, Oid) -> bool) -> Option<Step> {
    let new: BTreeSet<Oid> = tips
        .iter()
        .copied()
        .filter(|tip| own.is_none_or(|own| !holds(own, *tip)))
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
                .any(|other| other != head && holds(*other, *head))
        })
        .collect();
    match newest.as_slice() {
        [tip] => Some(Step::Forward(*tip)),
        _ => Some(Step::Join(newest)),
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
        Standing::Held => "is paused",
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
            let cob = cob::get::<issue::Issue, _>(repo, kind.type_name(), &id).ok()??;
            (cob.object.title().to_owned(), cob.history)
        }
        Kind::Patch => {
            let cob = cob::get::<patch::Patch, _>(repo, kind.type_name(), &id).ok()??;
            (cob.object.title().to_owned(), cob.history)
        }
    };
    let applied = history.graph().sorted().into_iter().collect();
    Some(Evaluated { title, applied })
}

/// Whether the changes `tip` adds to `own` hold a Merge signed by `user` whose commit your
/// default branch does not hold yet. The merge step alone decides what is merged, and a copy
/// would publish such a Merge as yours before it did.
fn holds_unpushed_merge(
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
                !main.is_some_and(|main| carried::branch_holds(repo, main, *commit))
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
/// edits only your work that it made. What others wrote it may change as any delegate may.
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
                            "the change {change} from {name} deletes the comment, revision or review {target}, which {name} did not make. If you deleted it there, your next change to this {noun} from the Radicle CLI will take the deletion in, and copying from {name} on this {noun} will go on. If you did not, your next change to this {noun} from the Radicle CLI will still take the deletion in, so make it the one that posts again what {target} held, then report {name}"
                        ),
                        Rewrite::Title => {
                            let title = match kind {
                                Kind::Issue => "title",
                                Kind::Patch => "title or target branch",
                            };
                            format!(
                                "the change {change} from {name} edits the {title} of this {noun}, which you did not open from {name}. If you edited it there, your next change to this {noun} from the Radicle CLI will take the edit in, and copying from {name} on this {noun} will go on. If you did not, your next change to this {noun} from the Radicle CLI will still take the edit in, so make it the one that sets the {title} back, then report {name}"
                            )
                        }
                        // The description is the object's first comment or revision
                        Rewrite::Edit if target == object => format!(
                            "the change {change} from {name} edits the description of this {noun}, which you did not write from {name}. If you edited it there, your next change to this {noun} from the Radicle CLI will take the edit in, and copying from {name} on this {noun} will go on. If you did not, your next change to this {noun} from the Radicle CLI will still take the edit in, so make it the one that sets the description back, then report {name}"
                        ),
                        Rewrite::Edit => format!(
                            "the change {change} from {name} edits the comment, revision or review {target}, which {name} did not make. If you edited it there, your next change to this {noun} from the Radicle CLI will take the edit in, and copying from {name} on this {noun} will go on. If you did not, your next change to this {noun} from the Radicle CLI will still take the edit in, so make it the one that edits {target} back, then report {name}"
                        ),
                    },
                    true,
                )
            })
        })
    })
}

/// Why a change is not one a live node made.
enum NotLive {
    /// Its signature and stamp verify and name a node that is not added, or is paused, removed
    /// or reported, so it is a change of yours that node made.
    StampedByOther(String),
    /// It cannot be told whose it is.
    Unjudged(String),
}

impl NotLive {
    fn why(&self) -> &str {
        match self {
            NotLive::StampedByOther(why) | NotLive::Unjudged(why) => why,
        }
    }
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
) -> Result<NodeId, NotLive> {
    if !entry.valid_signatures() {
        return Err(NotLive::Unjudged(
            "its signature does not verify".to_owned(),
        ));
    }
    let why = match stamp_of(repo, kind, object, change, entry) {
        Ok(stamp::Read::Node(nid)) => match config.standing(&nid) {
            Standing::Live => return Ok(nid),
            standing => {
                return Err(NotLive::StampedByOther(format!(
                    "node {nid} {}",
                    standing_text(standing)
                )));
            }
        },
        Ok(stamp::Read::Newer) => "its node stamp is of a newer version".to_owned(),
        Ok(stamp::Read::Unstamped) => "it has no node stamp".to_owned(),
        Ok(stamp::Read::Bad { reason, .. }) => reason.to_owned(),
        Err(err) => format!("its node stamp cannot be read yet ({err})"),
    };
    Err(NotLive::Unjudged(why))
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
                .map(|not_live| {
                    format!(
                        "the change {change} of yours under it is not copied: {}",
                        not_live.why()
                    )
                })
        })
}

/// Each change signed with your Radicle CLI's private key in the history of any of `tips`
/// whose signed tree another such change there carries too, with the first such other change.
/// Neither that signature nor the node stamp covers a change's parents, so anyone holding one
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

/// Reads what the copy step would write in `repo` for `user`, with standing as `config` says.
/// `others` holds tips known to be no candidate, as a change never changes, so each pass reads
/// only the tips it has not seen.
pub fn read(
    repo: &Repository,
    user: &PublicKey,
    config: &Config,
    others: &mut HashSet<Oid>,
) -> Result<Read, Error> {
    let doc = repo
        .identity_doc()
        .context("reading the repository's identity")?;
    let is_delegate = doc.doc.is_delegate(&(*user).into());
    let main = repo.default_branch().ok().and_then(|branch| {
        repo.backend
            .refname_to_id(&format!("refs/namespaces/{user}/{branch}"))
            .ok()
            .map(Oid::from)
    });
    let mut read = Read::default();
    for kind in Kind::ALL {
        for (object, tips) in refs(repo, kind)? {
            if let Some(copy) = plan(
                repo,
                user,
                config,
                kind,
                object,
                &tips,
                main,
                is_delegate,
                others,
                &mut read.skipped,
                &mut read.held,
            ) {
                read.copies.push(copy);
            }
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
    is_delegate: bool,
    others: &mut HashSet<Oid>,
    skipped: &mut Vec<String>,
    held: &mut Vec<Held>,
) -> Option<Copy> {
    let rid = repo.id;
    let own = tips
        .iter()
        .find(|(namespace, _)| namespace == user)
        .map(|(_, tip)| *tip);
    // Only a tip signed with your Radicle CLI's private key and not yet in your history is a
    // candidate, which git's ancestry and one read of the change tell, so a repo of other
    // peers' changes costs no walk
    // Each with the namespaces that hold it, as a node publishes what it stamps only under its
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
    // Tips of yours a node that is not live stamped, whose changes a join may leave out
    let mut not_live: HashSet<Oid> = HashSet::new();
    for (tip, (entry, namespaces)) in &signed {
        if own.is_some_and(|own| histories.get(&own).is_some_and(|held| held.contains(tip))) {
            continue;
        }
        match live_node(repo, config, kind, object, *tip, entry) {
            Ok(nid) if namespaces.contains(&nid) => {
                live.insert(*tip, nid);
            }
            Ok(nid) => skipped.push(format!(
                "{} is not copied yet: node {nid} stamped it, and that node's own namespace does not hold it here",
                what(*tip)
            )),
            Err(refused) => {
                if matches!(refused, NotLive::StampedByOther(_)) {
                    not_live.insert(*tip);
                }
                skipped.push(format!("{} is not copied: {}", what(*tip), refused.why()));
            }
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
    // Only your namespace and the live nodes' own are read, so a copy in anyone else's holds
    // nothing back
    let twins = repeats(
        repo,
        user,
        tips.iter()
            .filter(|(namespace, _)| {
                namespace == user || config.standing(namespace) == Standing::Live
            })
            .map(|(_, tip)| *tip),
    );
    let subject = format!(
        "{} {} \"{}\"",
        match kind {
            Kind::Issue => "Issue",
            Kind::Patch => "Patch",
        },
        &object.to_string()[..7],
        evaluated.title
    );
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
                "the change {change} has the same signed content as your change {twin} under other parents. If you did the same thing twice from a node you added, such as a reaction added, taken back and added again, your next change to this {noun} from the Radicle CLI will take it in, and copying on this {noun} will go on. If you did not, a node you added built on a copy someone else made of one of them, which heartwood on this node applies as yours all the same, so undo what it did from the Radicle CLI"
            );
            held.push(Held {
                subject: subject.clone(),
                why: why.clone(),
            });
            Some(why)
        } else if let Some((why, is_redaction)) =
            rewrites_your_work_its_node_did_not_make(repo, user, kind, object, config, &added)
        {
            if is_redaction {
                held.push(Held {
                    subject: subject.clone(),
                    why: why.clone(),
                });
            }
            Some(why)
        } else if kind == Kind::Patch
            && holds_unpushed_merge(repo, user, added.iter().copied(), main)
        {
            Some("it holds a Merge of yours your default branch does not hold, so it waits until rad carry pushes that merge or you next change this patch from the Radicle CLI".to_owned())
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
    let step = decide(own, &copied_tips, |a, b| {
        histories.get(&a).is_some_and(|held| held.contains(&b))
    })?;
    // A delegate may label anything, so a join of theirs applies on every node. Anyone else's
    // label must match each node's own view, and a node whose view differs would drop the join
    // with every later change of yours on top of it
    if matches!(step, Step::Join(_)) && !is_delegate {
        skipped.push(format!(
            "{rid}: {} {object} is not copied: your changes to it and another node's have diverged, which only a delegate can join, so it waits for your next change to it",
            kind.noun()
        ));
        return None;
    }
    // A join sets the labels its parents give the object, and heartwood applies it after any
    // change beside them, so it would undo a label change it does not hold, signed as yours.
    // So every change heartwood applies under any tip must be under a parent, except under a
    // tip of yours a node that is not live stamped, which is left out on purpose
    if let Step::Join(parents) = &step {
        let joined: HashSet<Oid> = parents
            .iter()
            .filter_map(|parent| histories.get(parent))
            .flatten()
            .copied()
            .collect();
        // One walk from those tips, stopping at a joined change, as all under it is joined too
        let mut beside: Vec<Oid> = Vec::new();
        let mut seen: HashSet<Oid> = HashSet::new();
        let mut queue: Vec<Oid> = tips
            .iter()
            .map(|(_, tip)| *tip)
            .filter(|tip| !not_live.contains(tip))
            .collect();
        while let Some(change) = queue.pop() {
            if joined.contains(&change) || !seen.insert(change) {
                continue;
            }
            if evaluated.applied.contains(&change) {
                beside.push(change);
            }
            if let Ok(entry) = repo.load(change) {
                queue.extend(entry.parents.iter().copied());
            }
        }
        // The least, so the skipped line is the same on every pass
        beside.sort();
        if let Some(change) = beside.first() {
            let why = format!(
                "your changes to it and another node's have diverged, and a join of them could undo a label change in {change}, which neither holds, so it waits for your next change to it from the Radicle CLI"
            );
            skipped.push(format!(
                "{rid}: {} {object} is not copied: {why}",
                kind.noun()
            ));
            held.push(Held { subject, why });
            return None;
        }
    }
    let held = |tip: &Oid| match &step {
        Step::Forward(to) => histories.get(to).is_some_and(|held| held.contains(tip)),
        Step::Join(parents) => parents
            .iter()
            .any(|parent| histories.get(parent).is_some_and(|held| held.contains(tip))),
    };
    let nodes: BTreeSet<NodeId> = copied
        .iter()
        .filter(|(tip, _)| held(tip))
        .map(|(_, nid)| *nid)
        .collect();
    Some(Copy {
        kind,
        object,
        step,
        nodes: nodes.into_iter().collect(),
        title: evaluated.title,
    })
}

/// Points one ref under a namespace of its own at each of `parents` in `scratch`, and nothing
/// else under `refs/namespaces`, so heartwood evaluates the object over those changes alone.
/// `scratch` reads storage's objects through its alternates.
fn view(
    scratch: &raw::Repository,
    rid: RepoId,
    kind: Kind,
    object: Oid,
    parents: &[Oid],
) -> Result<Repository, Error> {
    clear_view(scratch)?;
    for (number, parent) in parents.iter().enumerate() {
        // Any key will do, as heartwood judges a change by its author and not its namespace
        let byte = u8::try_from(number + 1)
            .map_err(|_| Error::msg("joining", "too many changes to join at once"))?;
        let namespace = PublicKey::from(
            ed25519_dalek::SigningKey::from_bytes(&[byte; 32])
                .verifying_key()
                .to_bytes(),
        );
        scratch
            .reference(
                &format!(
                    "refs/namespaces/{namespace}/refs/cobs/{}/{object}",
                    kind.type_name()
                ),
                (*parent).into(),
                true,
                "rad carry: the join's view",
            )
            .context("writing the join's view")?;
    }
    let backend = raw::Repository::open_bare(scratch.path()).context("opening the scratch repo")?;
    Ok(Repository { id: rid, backend })
}

fn clear_view(scratch: &raw::Repository) -> Result<(), Error> {
    let mut names = Vec::new();
    for reference in scratch
        .references_glob("refs/namespaces/*")
        .context("listing the scratch repo's refs")?
    {
        let reference = reference.context("reading a scratch ref")?;
        if let Ok(name) = reference.name() {
            names.push(name.to_owned());
        }
    }
    for name in names {
        scratch
            .find_reference(&name)
            .and_then(|mut reference| reference.delete())
            .context("clearing the join's view")?;
    }
    Ok(())
}

/// Writes the change that joins `parents` in `scratch`, signed with `signer`, and returns it.
/// It labels the object with the labels it has over `parents` alone, so it changes nothing
/// there and takes no label from a change it does not join, and it is applied over them first,
/// as heartwood applies a change before it writes one. `identity` is the change's resource.
pub fn join(
    scratch: &raw::Repository,
    rid: RepoId,
    identity: Oid,
    kind: Kind,
    object: Oid,
    parents: &[Oid],
    signer: &impl radicle::crypto::Signer,
) -> Result<Oid, Error> {
    let view = view(scratch, rid, kind, object, parents)?;
    let joined = match kind {
        Kind::Issue => join_as::<issue::Issue>(
            scratch,
            &view,
            identity,
            kind,
            object,
            parents,
            signer,
            |issue| {
                cob::store::encoding::encode(issue::Action::Label {
                    labels: issue.labels().cloned().collect(),
                })
            },
        ),
        Kind::Patch => join_as::<patch::Patch>(
            scratch,
            &view,
            identity,
            kind,
            object,
            parents,
            signer,
            |patch| {
                cob::store::encoding::encode(patch::Action::Label {
                    labels: patch.labels().cloned().collect(),
                })
            },
        ),
    };
    drop(view);
    clear_view(scratch)?;
    joined
}

#[allow(clippy::too_many_arguments)]
fn join_as<T>(
    scratch: &raw::Repository,
    view: &Repository,
    identity: Oid,
    kind: Kind,
    object: Oid,
    parents: &[Oid],
    signer: &impl radicle::crypto::Signer,
    label: impl FnOnce(&T) -> Result<Vec<u8>, serde_json::Error>,
) -> Result<Oid, Error>
where
    T: Evaluate<Repository>,
    T::Error: std::error::Error + Send + Sync + 'static,
{
    let id = ObjectId::from(object);
    let mut cob = cob::get::<T, _>(view, kind.type_name(), &id)
        .context("reading the object to join")?
        .ok_or_else(|| Error::msg("reading the object to join", "it is gone"))?;
    let action = label(&cob.object).context("encoding the join")?;
    let entry = scratch
        .store(
            Some(identity),
            Vec::new(),
            signer,
            cob::change::Template {
                type_name: kind.type_name().clone(),
                tips: parents.to_vec(),
                message: format!("Join your changes to this {}", kind.noun()),
                embeds: Vec::new(),
                contents: cob::Contents::new(action),
            },
        )
        .context("writing the join")?;
    cob.object
        .apply(&entry, std::iter::empty(), view)
        .context("checking the join applies")?;
    Ok(entry.id)
}

/// The ref a copy moves, as the push names it.
fn copy_ref(kind: Kind, object: Oid) -> String {
    format!("refs/cobs/{}/{object}", kind.type_name())
}

/// The refspec that moves your ref of `object` to `target`. No `+`, so git refuses any move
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
            "core.hooksPath=/dev/null",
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
/// signs the refs and announces them. Returns how each copy went, in order, as a join that
/// cannot be written or a ref git refuses leaves the others to be written.
pub fn write(
    profile: &Profile,
    carry_dir: &Path,
    rid: RepoId,
    copies: &[Copy],
) -> Result<Vec<Result<(), String>>, Error> {
    let user = *profile.id();
    let repo = profile
        .storage
        .repository(rid)
        .context("opening the repo")?;
    let branch = repo
        .default_branch()
        .context("reading the default branch")?
        .to_owned();
    let short = branch
        .as_str()
        .strip_prefix("refs/heads/")
        .unwrap_or(branch.as_str())
        .to_owned();
    let scratch = crate::push::scratch(carry_dir, &rid, repo.path(), &short)?;
    let scratch_repo = raw::Repository::open_bare(&scratch).context("opening the scratch repo")?;
    // The change names the identity the repo has now, as heartwood's own changes do, and
    // heartwood checks who may label against it
    let identity: Oid = repo
        .identity_head()
        .context("reading the repository's identity")?;
    drop(repo);
    let mut outcomes: Vec<Result<(), String>> = Vec::new();
    let mut refspecs = Vec::new();
    for copy in copies {
        let target = match &copy.step {
            Step::Forward(tip) => Ok(*tip),
            Step::Join(parents) => joined(profile, &scratch_repo, rid, identity, copy, parents),
        };
        match target {
            Ok(target) => {
                refspecs.push(refspec(copy.kind, copy.object, target));
                outcomes.push(Ok(()));
            }
            Err(err) => outcomes.push(Err(err.to_string())),
        }
    }
    if refspecs.is_empty() {
        return Ok(outcomes);
    }
    let url = format!("{}/{user}", rid.to_string().replacen("rad:", "rad://", 1));
    let pushed = push_refs(&scratch, &url, &refspecs)?;
    for (copy, outcome) in copies.iter().zip(outcomes.iter_mut()) {
        if outcome.is_ok() {
            *outcome = pushed
                .get(&copy_ref(copy.kind, copy.object))
                .cloned()
                .unwrap_or_else(|| Err("git push did not report this ref".to_owned()));
        }
    }
    Ok(outcomes)
}

fn joined(
    profile: &Profile,
    scratch: &raw::Repository,
    rid: RepoId,
    identity: Oid,
    copy: &Copy,
    parents: &[Oid],
) -> Result<Oid, Error> {
    let signer = profile
        .signer()
        .context("unlocking your Radicle CLI's private key to sign the join")?;
    // heartwood commits a change as the repo's git user, which the scratch repo lacks
    let info = profile.info();
    let mut config = scratch.config().context("opening the scratch config")?;
    config
        .set_str("user.name", &info.name())
        .and_then(|()| config.set_str("user.email", &info.email()))
        .context("setting the scratch repo's git user")?;
    join(
        scratch,
        rid,
        identity,
        copy.kind,
        copy.object,
        parents,
        &signer,
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn oid(byte: u8) -> Oid {
        Oid::from(raw::Oid::from_bytes(&[byte; 20]).expect("20 bytes"))
    }

    /// A history as a parent map, so each test draws its graph.
    fn holds<'a>(parents: &'a [(u8, &'a [u8])]) -> impl Fn(Oid, Oid) -> bool + 'a {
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
    fn a_tip_on_top_of_your_ref_is_a_fast_forward_and_one_you_hold_needs_nothing() {
        // 1 is the root, 2 yours on it, 3 a carrier's on 2
        let graph: &[(u8, &[u8])] = &[(2, &[1]), (3, &[2])];
        assert_eq!(
            decide(Some(oid(2)), &[oid(3)], holds(graph)),
            Some(Step::Forward(oid(3)))
        );
        assert_eq!(decide(Some(oid(3)), &[oid(2)], holds(graph)), None);
        assert_eq!(
            decide(None, &[oid(1), oid(3)], holds(graph)),
            Some(Step::Forward(oid(3)))
        );
    }

    #[test]
    fn your_ref_and_a_tip_that_both_moved_on_are_joined_and_nothing_else_is() {
        // 2 is yours and 3 a carrier's, both on the root 1, and 4 a second carrier's on 3
        let graph: &[(u8, &[u8])] = &[(2, &[1]), (3, &[1]), (4, &[3])];
        assert_eq!(
            decide(Some(oid(2)), &[oid(3), oid(4)], holds(graph)),
            Some(Step::Join(vec![oid(2), oid(4)]))
        );
        assert_eq!(
            decide(None, &[oid(2), oid(4)], holds(graph)),
            Some(Step::Join(vec![oid(2), oid(4)]))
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
        // The remote holds every object, as storage does behind the scratch repo's alternates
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

    /// A repo whose one delegate is key `delegate`, as `carried.rs`'s tests make one. The user is
    /// key 7.
    fn storage_of(delegate: u8) -> (tempfile::TempDir, Repository) {
        storage_of_all(&[delegate])
    }

    /// A repo whose delegates are these keys, any one of whom may act, the first writing its
    /// identity.
    fn storage_of_all(delegates: &[u8]) -> (tempfile::TempDir, Repository) {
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
        let doc = RawDoc::new(
            project,
            delegates.iter().map(|byte| public(*byte).into()).collect(),
            1,
            Visibility::Public,
        )
        .verified()
        .expect("a doc");
        let (blob, bytes) = doc.encode().expect("the doc");
        backend.blob(&bytes).expect("a blob");
        let repo = Repository {
            id: blob.into(),
            backend,
        };
        let head = doc
            .init(&repo, &radicle::crypto::SigningKey::from(key(delegates[0])))
            .expect("an identity");
        radicle::storage::WriteRepository::set_identity_head_to(&repo, head)
            .expect("the identity head");
        (dir, repo)
    }

    fn storage() -> (tempfile::TempDir, Repository) {
        storage_of(7)
    }

    /// A bare repo that reads `repo`'s objects, as the scratch repo reads storage's.
    fn scratch_of(repo: &Repository) -> (tempfile::TempDir, raw::Repository) {
        let dir = tempfile::tempdir().expect("a temp dir");
        let scratch = raw::Repository::init_bare(dir.path()).expect("a repo");
        std::fs::write(
            dir.path().join("objects").join("info").join("alternates"),
            format!("{}\n", repo.backend.path().join("objects").display()),
        )
        .expect("alternates");
        let mut config = scratch.config().expect("the config");
        config.set_str("user.name", "x").expect("a name");
        config.set_str("user.email", "x@x").expect("an email");
        (dir, scratch)
    }

    fn issue_ref(namespace: &PublicKey, issue: Oid) -> String {
        format!(
            "refs/namespaces/{namespace}/refs/cobs/{}/{issue}",
            issue::TYPENAME.as_str()
        )
    }

    /// The change `tip` with a `node` entry that `node` signs, signed again by the user over its
    /// new tree, as a carrier node writes a change.
    fn stamped(repo: &Repository, issue: Oid, tip: Oid, node: u8) -> Oid {
        stamped_as(repo, Kind::Issue, issue, tip, node)
    }

    fn stamped_as(repo: &Repository, kind: Kind, issue: Oid, tip: Oid, node: u8) -> Oid {
        use ed25519_dalek::Signer as _;
        let backend = &repo.backend;
        let commit = backend.find_commit(tip.into()).expect("the change");
        let tree = commit.tree().expect("the tree");
        let manifest = tree.get_name("manifest").expect("a manifest").id();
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
        let new_tree = builder.write().expect("the tree");
        let (_, signed) = backend
            .extract_signature(&tip.into(), Some("gpgsig"))
            .expect("a signed change");
        let content = std::str::from_utf8(&signed).expect("utf-8").replacen(
            &format!("tree {}\n", tree.id()),
            &format!("tree {new_tree}\n"),
            1,
        );
        let user = radicle::crypto::SigningKey::from(key(7));
        let pem = radicle::crypto::ExtendedSignature::try_sign(&user, new_tree.as_bytes())
            .expect("signed")
            .to_pem()
            .expect("pem");
        backend
            .commit_signed(&content, pem.trim_end(), Some("gpgsig"))
            .expect("a commit")
            .into()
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
            Standing::Held => {
                config.held = serde_json::from_value(serde_json::json!([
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
    /// never written as yours, and neither is one no node stamped, wherever storage holds it.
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
                step: Step::Forward(carried),
                nodes: vec![public(8)],
                title: "an issue".to_owned(),
            }]
        );
        for standing in [
            Standing::Held,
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
    /// labelled the issue on top of the phone's change, or commented where you are not a
    /// delegate. The laptop writes its comment before the other
    /// refs reach it, as heartwood's own change takes every namespace's tip as a parent. Returns
    /// the repo, the issue, the laptop's tip, the phone's and the tablet's.
    fn diverged(delegate: u8) -> (tempfile::TempDir, Repository, Oid, Oid, Oid, Oid) {
        diverged_in(&[delegate])
    }

    fn diverged_in(delegates: &[u8]) -> (tempfile::TempDir, Repository, Oid, Oid, Oid, Oid) {
        let (dir, repo) = storage_of_all(delegates);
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
        let mut opened = issues.get_mut(&id).expect("the issue");
        // Only a delegate may label
        let tablet = if delegates.contains(&7) {
            opened.label(["leaked".parse().expect("a label")])
        } else {
            opened.comment("from the tablet", issue, [])
        }
        .expect("a change");
        let tablet = stamped(&repo, issue, tablet, 6);
        for (namespace, tip) in [(public(7), own), (public(8), phone), (public(6), tablet)] {
            repo.backend
                .reference(&issue_ref(&namespace, issue), tip.into(), true, "test")
                .expect("the ref");
        }
        (dir, repo, issue, own, phone, tablet)
    }

    fn reported_tablet(mut config: Config) -> Config {
        config.reported = serde_json::from_value(serde_json::json!([
            { "nid": public(6).to_human(), "name": "tablet", "at": 1, "id": "x" },
        ]))
        .expect("a report");
        config
    }

    /// The join's parents are your tip and the live node's, never the tip a reported node built
    /// on top, and it takes no label from that tip, though heartwood's view of the issue over
    /// every namespace has it.
    #[test]
    fn a_join_takes_only_your_tip_and_the_live_nodes() {
        let (_dir, repo, issue, own, phone, _) = diverged(7);
        let config = reported_tablet(config(Standing::Live, 8));
        let read = super::read(&repo, &public(7), &config, &mut HashSet::new()).expect("read");
        let mut parents = vec![own, phone];
        parents.sort();
        assert_eq!(read.copies.len(), 1, "{:?}", read.skipped);
        assert_eq!(read.copies[0].step, Step::Join(parents.clone()));
        assert_eq!(read.copies[0].nodes, vec![public(8)]);
        let (_scratch_dir, scratch) = scratch_of(&repo);
        let user = radicle::crypto::SigningKey::from(key(7));
        let identity = repo.identity_head().expect("the identity");
        let joined = join(
            &scratch,
            repo.id,
            identity,
            Kind::Issue,
            issue,
            &parents,
            &user,
        )
        .expect("joined");
        let written = Repository {
            id: repo.id,
            backend: raw::Repository::open_bare(scratch.path()).expect("the scratch repo"),
        };
        let entry = written.load(joined).expect("the join");
        let mut got = entry.parents.clone();
        got.sort();
        assert_eq!(got, parents);
        assert_eq!(entry.author(), &public(7));
        let action: serde_json::Value =
            serde_json::from_slice(entry.contents().first()).expect("json");
        assert_eq!(action["labels"], serde_json::json!([]), "{action}");
        assert_eq!(
            scratch
                .references_glob("refs/namespaces/*")
                .expect("refs")
                .count(),
            0,
            "the join's view is left behind"
        );
    }

    /// Anyone else's label must match each node's own view, so a join is written only where you
    /// are a delegate, and otherwise waits for your next change from the Radicle CLI.
    #[test]
    fn a_join_waits_where_you_are_not_a_delegate() {
        let (_dir, repo, ..) = diverged(9);
        let config = reported_tablet(config(Standing::Live, 8));
        let read = super::read(&repo, &public(7), &config, &mut HashSet::new()).expect("read");
        assert_eq!(read.copies, Vec::new());
        assert!(
            read.skipped
                .iter()
                .any(|line| line.contains("only a delegate")),
            "{:?}",
            read.skipped
        );
    }

    /// A join sets the labels its parents give the object, so a co-delegate's label change it
    /// does not join would be undone, signed as yours. It waits for your next change from the
    /// Radicle CLI, which builds on every tip.
    #[test]
    fn a_join_waits_while_a_change_it_would_not_join_is_beside_it() {
        let (_dir, repo, issue, ..) = diverged_in(&[7, 9]);
        let other = radicle::crypto::SigningKey::from(key(9));
        let mut issues = issue::Cache::no_cache(&repo, &other).expect("issues");
        issues
            .get_mut(&ObjectId::from(issue))
            .expect("the issue")
            .label(["triaged".parse().expect("a label")])
            .expect("a label change");
        assert!(
            repo.backend
                .refname_to_id(&issue_ref(&public(9), issue))
                .is_ok(),
            "the co-delegate's change is under its own namespace"
        );
        let config = reported_tablet(config(Standing::Live, 8));
        let read = super::read(&repo, &public(7), &config, &mut HashSet::new()).expect("read");
        assert_eq!(read.copies, Vec::new());
        assert!(
            read.skipped.iter().any(|line| line.contains("could undo")),
            "{:?}",
            read.skipped
        );
        assert_eq!(read.held.len(), 1, "status lists it: {:?}", read.held);
    }

    /// Neither a change's signature nor its stamp covers its parents, so anyone can commit the
    /// live phone's change again on top of the reported tablet's. That tip carries the phone's
    /// stamp, and is still not copied, even in the phone's own namespace, as when the phone
    /// built on it.
    #[test]
    fn a_live_change_committed_again_on_a_reported_one_is_not_copied() {
        let (_dir, repo, issue, _, phone, tablet) = diverged(7);
        // Your ref back at the root, so the phone's change is new to it
        repo.backend
            .reference(&issue_ref(&public(7), issue), issue.into(), true, "test")
            .expect("the ref");
        let odb = repo.backend.odb().expect("odb");
        let bytes = odb.read(phone.into()).expect("the change").data().to_vec();
        let bytes = String::from_utf8(bytes).expect("utf-8").replacen(
            &format!("parent {issue}\n"),
            &format!("parent {tablet}\n"),
            1,
        );
        let graft: Oid = odb
            .write(raw::ObjectType::Commit, bytes.as_bytes())
            .expect("a commit")
            .into();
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

    /// Anyone can commit a live phone's old change again with other parents, and it still
    /// verifies, as neither signature covers parents. Over your newer change it would apply as
    /// your newest action, and over the root it would make a join on every pass. In a
    /// stranger's namespace it is no candidate and holds nothing back, and in the phone's own,
    /// as when the phone built on it, it is held and status lists it.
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
        let odb = repo.backend.odb().expect("odb");
        let bytes = String::from_utf8(odb.read(phone.into()).expect("the change").data().to_vec())
            .expect("utf-8");
        let over_laptop = bytes.replacen(
            &format!("parent {issue}\n"),
            &format!("parent {laptop}\n"),
            1,
        );
        // The same parent with another time is another commit over the root
        let over_root = bytes.replacen("committer ", "committer x", 1);
        let config = config(Standing::Live, 8);
        let mut grafts = Vec::new();
        for graft in [over_laptop, over_root] {
            let graft: Oid = odb
                .write(raw::ObjectType::Commit, graft.as_bytes())
                .expect("a commit")
                .into();
            assert_ne!(graft, phone);
            grafts.push(graft);
            set(8, phone);
            set(5, graft);
            let read = super::read(&repo, &public(7), &config, &mut HashSet::new()).expect("read");
            assert_eq!(read.copies, Vec::new(), "{:?}", read.skipped);
            assert_eq!(read.held, Vec::new());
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
            assert_eq!(read.held.len(), 1, "{:?}", read.held);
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
        assert_eq!(read.held, Vec::new());
        assert_eq!(read.copies.len(), 1, "{:?}", read.skipped);
        assert_eq!(read.copies[0].step, Step::Forward(next));
    }

    /// A live node can redact or edit only your work that it made itself. Its redaction or
    /// edit of the laptop's comment is held, since nothing copied can bring that text back,
    /// and its redaction of its own comment is copied.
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
            read.held
                .iter()
                .map(|held| held.subject.clone())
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
            assert_eq!(read.held.len(), 1, "{:?}", read.held);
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
        assert_eq!(read.held, Vec::new());
        assert_eq!(read.copies.len(), 1);
        assert_eq!(read.copies[0].step, Step::Forward(redaction));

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
        assert_eq!(read.held, Vec::new(), "{:?}", read.skipped);
        assert_eq!(read.copies.len(), 1, "{:?}", read.skipped);
        assert_eq!(read.copies[0].step, Step::Forward(edit));
    }

    /// heartwood walks every parent of a change whatever object it names, so a change of
    /// another kind under a live node's tip hides nothing: the reported tablet's change under
    /// it still holds the tip back.
    #[test]
    fn a_change_of_another_kind_under_a_tip_hides_nothing_under_it() {
        let (_dir, repo, issue, _, phone, tablet) = diverged(7);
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
        let odb = repo.backend.odb().expect("odb");
        let bytes = odb.read(phone.into()).expect("the change").data().to_vec();
        let bytes = String::from_utf8(bytes).expect("utf-8").replacen(
            &format!("parent {issue}\n"),
            &format!("parent {issue}\nparent {other}\n"),
            1,
        );
        let graft: Oid = odb
            .write(raw::ObjectType::Commit, bytes.as_bytes())
            .expect("a commit")
            .into();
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
            read.skipped.iter().any(|line| line.contains(&format!(
                "the change {other} under it belongs to another kind of object"
            ))),
            "{:?}",
            read.skipped
        );
    }

    /// A change this node cannot read under a live node's tip cannot be judged, so the tip is not
    /// copied, though its history still reaches the object's first change by another parent and
    /// heartwood, which skips a change it cannot load, still applies it.
    #[test]
    fn a_tip_over_a_change_that_cannot_be_read_is_not_copied() {
        let (_dir, repo) = storage();
        let (issue, comment) = issue_with_comment(&repo);
        let phone = stamped(&repo, issue, comment, 8);
        let odb = repo.backend.odb().expect("odb");
        let empty = repo
            .backend
            .treebuilder(None)
            .expect("a tree")
            .write()
            .expect("the tree");
        let who = raw::Signature::new("x", "x", &raw::Time::new(1, 0)).expect("a signature");
        let unreadable: Oid = repo
            .backend
            .commit(
                None,
                &who,
                &who,
                "no change",
                &repo.backend.find_tree(empty).expect("the tree"),
                &[],
            )
            .expect("a commit")
            .into();
        assert!(repo.load(unreadable).is_err());
        let bytes = odb.read(phone.into()).expect("the change").data().to_vec();
        let bytes = String::from_utf8(bytes).expect("utf-8").replacen(
            &format!("parent {issue}\n"),
            &format!("parent {issue}\nparent {unreadable}\n"),
            1,
        );
        let tip: Oid = odb
            .write(raw::ObjectType::Commit, bytes.as_bytes())
            .expect("a commit")
            .into();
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
            read.skipped
                .iter()
                .any(|line| line
                    .contains(&format!("the change {unreadable} under it cannot be read"))),
            "{:?}",
            read.skipped
        );
    }

    /// The merge step alone decides what is merged. A phone's change on top of its own Merge of
    /// yours waits until your default branch holds the merged commit.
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
            read.skipped
                .iter()
                .any(|line| line.contains("holds a Merge")),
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
        assert_eq!(read.copies[0].step, Step::Forward(merge));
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
            assert_eq!(read.copies[0].step, Step::Forward(merge));
        }
    }
}

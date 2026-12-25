//! Reports and takeover notices: the refs under `refs/carry/` a node of the user's
//! publishes, signed with the profile's private key.
//!
//! `refs/carry/reports/<NID>` points at a commit with no parent whose tree has one blob,
//! `report`:
//! `{"by":"<namespace NID>","id":"<16 random bytes, hex>","node":"<NID>","v":1}`, canonical JSON,
//! signed with the profile's private key as a COB change is (one SSH signature over the raw
//! tree oid in `gpgsig`). In another node's namespace it pauses the node the ref name gives,
//! until the user lifts the pause or makes it final. In the user's namespace it is the final
//! report.
//!
//! `refs/carry/takeover` is the same shape with one blob `takeover`:
//! `{"act":"writer"|"new-key","by":"<namespace NID>","id":"<hex>","v":1}`. It says the node
//! whose namespace has it plans to take over in a day, and rad carry only shows it.

use std::path::Path;
use std::process::Stdio;

use radicle::crypto::{ExtendedSignature, PublicKey};
use radicle::git::Oid;
use radicle::git::raw;
use radicle::identity::RepoId;
use radicle::node::NodeId;
use serde::Deserialize;

use crate::error::{Context as _, Error};

/// The prefix of a report's ref. The node it names follows it.
pub const PREFIX: &str = "refs/carry/reports/";

/// A takeover notice's ref.
pub const TAKEOVER: &str = "refs/carry/takeover";

const REPORT_BLOB: &str = "report";
const TAKEOVER_BLOB: &str = "takeover";

/// A report: a valid signature by the user over a tree in the namespace of `by`, naming
/// `node` by its ref name.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Report {
    pub by: NodeId,
    pub node: NodeId,
    /// The tree the user signed.
    pub tree: Oid,
    /// The body's `id`, `None` when it carries none this build reads.
    pub id: Option<String>,
    pub commit: Oid,
    /// The commit's time, in seconds since the epoch, `None` when libgit2 cannot parse it, which
    /// must not fail the read, as anyone can write such a commit.
    pub time: Option<u64>,
    /// Whether the body is a v1 body this build reads in full. One it cannot read pauses all
    /// the same, since pausing is the safe reading.
    pub is_unread: bool,
    /// Whether it stands in the user's own namespace, where it is the final report.
    pub is_final: bool,
}

impl Report {
    /// What `add` answers it by, as in [`crate::config::Answered`].
    pub fn answer_id(&self) -> String {
        self.id.clone().unwrap_or_else(|| self.tree.to_string())
    }
}

/// A takeover notice from the node `by`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Notice {
    pub by: NodeId,
    pub commit: Oid,
    /// `writer` or `new-key`, `None` for a body this build cannot read.
    pub act: Option<String>,
}

/// What one repo's `refs/carry/` refs say.
#[derive(Debug, Default)]
pub struct Read {
    pub reports: Vec<Report>,
    /// Reports naming this node, the writing node: ignored, and an alarm, since a carrier
    /// cannot pause the writing node. Each is the namespace that tried.
    pub alarms: Vec<NodeId>,
    pub notices: Vec<Notice>,
    /// Refs ignored, each with why, for the log.
    pub ignored: Vec<String>,
}

#[derive(Deserialize)]
struct Version {
    v: u64,
}

#[derive(Deserialize)]
struct ReportBody {
    /// Present in a v1 body, and checked against the ref by `report_body` for every version.
    #[serde(rename = "by")]
    _by: String,
    id: String,
    #[serde(rename = "node")]
    _node: String,
}

/// The `id` a body of any version carries, which a later version keeps.
#[derive(Deserialize)]
struct IdOnly {
    id: String,
}

#[derive(Deserialize)]
struct NoticeBody {
    act: String,
    /// Checked against the namespace by `notice_act` for every version.
    #[serde(rename = "by")]
    _by: String,
    id: String,
}

/// Reads every `refs/carry/` ref in the repo's namespaces. In the user's own it reads only the
/// final reports, because a restored home can have them while its config predates them.
pub fn read(repo: &raw::Repository, user: &PublicKey) -> Result<Read, raw::Error> {
    let mut read = Read::default();
    for reference in repo.references_glob("refs/namespaces/*/refs/carry/*")? {
        let reference = reference?;
        let Ok(name) = reference.name() else { continue };
        let Some(rest) = name.strip_prefix("refs/namespaces/") else {
            continue;
        };
        let Some((namespace, refname)) = rest.split_once('/') else {
            continue;
        };
        let Ok(by) = namespace.parse::<NodeId>() else {
            continue;
        };
        let is_final = by == *user;
        if is_final && !refname.starts_with(PREFIX) {
            continue;
        }
        let Some(target) = reference.target() else {
            read.ignored.push(format!("{name} is not a direct ref"));
            continue;
        };
        if refname == TAKEOVER {
            match signed_blob(repo, target, user, TAKEOVER_BLOB) {
                Ok((_, body)) => match notice_act(&body, &by) {
                    Ok(act) => read.notices.push(Notice {
                        by,
                        commit: target.into(),
                        act,
                    }),
                    Err(reason) => read.ignored.push(format!("{name} at {target}: {reason}")),
                },
                Err(Rejected::Shape(reason)) => {
                    read.ignored.push(format!("{name} at {target}: {reason}"));
                }
                Err(Rejected::Storage(err)) => return Err(storage(name, target, &err)),
            }
            continue;
        }
        let Some(node) = refname.strip_prefix(PREFIX) else {
            continue;
        };
        let Ok(node) = node.parse::<NodeId>() else {
            read.ignored.push(format!("{name} names no Node ID"));
            continue;
        };
        let (tree, body) = match signed_blob(repo, target, user, REPORT_BLOB) {
            Ok(signed) => signed,
            Err(Rejected::Shape(reason)) => {
                read.ignored.push(format!("{name} at {target}: {reason}"));
                continue;
            }
            Err(Rejected::Storage(err)) => return Err(storage(name, target, &err)),
        };
        let (id, is_unread) = match report_body(&body, &by, &node) {
            Ok(Body::V1 { id }) => (Some(id), false),
            Ok(Body::Unread { id }) => (id, true),
            Err(reason) => {
                read.ignored.push(format!("{name} at {target}: {reason}"));
                continue;
            }
        };
        // Only now, so a ref someone else signed, or a body the user signed for another ref,
        // raises no alarm
        if node == *user {
            read.alarms.push(by);
            continue;
        }
        read.reports.push(Report {
            by,
            node,
            tree,
            id,
            commit: target.into(),
            time: repo
                .find_commit(target)
                .ok()
                .and_then(|commit| u64::try_from(commit.time().seconds()).ok()),
            is_unread,
            is_final,
        });
    }
    Ok(read)
}

enum Body {
    V1 {
        id: String,
    },
    /// A version above 1, or a body this build cannot read, with the `id` it carries if any.
    Unread {
        id: Option<String>,
    },
}

/// Reads a report's body in the namespace of `by` under the ref naming `node`. A body of any
/// version whose `by` or `node` differs is refused, and any other body pauses as one this
/// build cannot read.
fn report_body(body: &[u8], by: &NodeId, node: &NodeId) -> Result<Body, &'static str> {
    let unread = || Body::Unread {
        id: serde_json::from_slice::<IdOnly>(body)
            .ok()
            .map(|fields| fields.id)
            .filter(|id| is_id(id)),
    };
    // Whatever the version, so a signed body copied under another namespace or node name
    // pauses nothing there
    if let Ok(serde_json::Value::Object(fields)) = serde_json::from_slice(body) {
        if fields
            .get("by")
            .and_then(|named| named.as_str())
            .is_some_and(|named| named != by.to_human())
        {
            return Err("its body names another node as its writer");
        }
        if fields
            .get("node")
            .and_then(|named| named.as_str())
            .is_some_and(|named| named != node.to_human())
        {
            return Err("its body names another node than its ref");
        }
    }
    let Ok(Version { v: 1 }) = serde_json::from_slice::<Version>(body) else {
        return Ok(unread());
    };
    let Ok(fields) = serde_json::from_slice::<ReportBody>(body) else {
        return Ok(unread());
    };
    if !is_id(&fields.id) {
        return Ok(Body::Unread { id: None });
    }
    Ok(Body::V1 { id: fields.id })
}

/// A notice's act, `None` for a body this build cannot read. A body of any version that names
/// another writer, or a v1 body with an unknown act or a malformed id, is refused, so a copy of
/// a notice the user signed for another node shows nothing.
fn notice_act(body: &[u8], by: &NodeId) -> Result<Option<String>, &'static str> {
    if let Ok(serde_json::Value::Object(fields)) = serde_json::from_slice(body)
        && fields
            .get("by")
            .and_then(|named| named.as_str())
            .is_some_and(|named| named != by.to_human())
    {
        return Err("its body names another node as its writer");
    }
    let Ok(Version { v: 1 }) = serde_json::from_slice::<Version>(body) else {
        return Ok(None);
    };
    let Ok(fields) = serde_json::from_slice::<NoticeBody>(body) else {
        return Ok(None);
    };
    if !matches!(fields.act.as_str(), "writer" | "new-key") || !is_id(&fields.id) {
        return Err("its body is not a v1 notice");
    }
    Ok(Some(fields.act))
}

/// 16 bytes as 32 lowercase hex digits.
fn is_id(id: &str) -> bool {
    id.len() == 32
        && id
            .bytes()
            .all(|byte| matches!(byte, b'0'..=b'9' | b'a'..=b'f'))
}

/// Why a ref under `refs/carry/` does not count.
enum Rejected {
    /// Its commit is not one a node of the user's writes, so it is logged and ignored.
    Shape(&'static str),
    /// Storage could not read what it names, so the repo counts as unread and every push
    /// waits, as that could be a report.
    Storage(raw::Error),
}

/// A storage error with the ref it was reading, for the unread repo's log line.
fn storage(name: &str, target: raw::Oid, err: &raw::Error) -> raw::Error {
    raw::Error::new(
        err.code(),
        err.class(),
        format!("{name} at {target}: {}", err.message()),
    )
}

/// The tree and the one `blob` entry of a commit the user signed. Only the shape a node of the
/// user's writes counts: no parent, one SSH signature by the user over the tree, and a tree of
/// exactly one regular blob named `blob`. Anything else the user signed, such as a COB change,
/// is rejected by shape, since a stranger can point a ref of its own at any of them.
fn signed_blob(
    repo: &raw::Repository,
    commit: raw::Oid,
    user: &PublicKey,
    blob: &str,
) -> Result<(Oid, Vec<u8>), Rejected> {
    let bytes = object(repo, commit, raw::ObjectType::Commit, None)?;
    let (tree, parents, signature) =
        commit_header(&bytes).ok_or(Rejected::Shape("its commit header does not parse"))?;
    if parents != 0 {
        return Err(Rejected::Shape("its commit has a parent"));
    }
    let signature = signature.ok_or(Rejected::Shape("it carries no gpgsig"))?;
    let pem =
        String::from_utf8(signature).map_err(|_| Rejected::Shape("its gpgsig is not text"))?;
    // One SSH signature, as a COB change carries. Two would make which one counts a choice
    if pem.matches("-----BEGIN SSH SIGNATURE-----").count() != 1 {
        return Err(Rejected::Shape(
            "it does not carry exactly one SSH signature",
        ));
    }
    let (key, sig) = ExtendedSignature::from_pem(pem.as_bytes())
        .map_err(|_| Rejected::Shape("its gpgsig is not an SSH signature"))?
        .into_pair();
    if key != *user {
        return Err(Rejected::Shape(
            "a key other than your Radicle CLI's private key signed it",
        ));
    }
    if !crate::stamp::verify(&key, tree.as_bytes(), &sig.to_bytes()) {
        return Err(Rejected::Shape("its signature does not verify"));
    }
    let tree_bytes = object(
        repo,
        tree,
        raw::ObjectType::Tree,
        Some("its tree is not in storage here"),
    )?;
    // The one tree a node writes: the regular blob the ref names, and nothing else
    let entry = format!("100644 {blob}\0");
    let id = tree_bytes
        .strip_prefix(entry.as_bytes())
        .filter(|id| id.len() == 20)
        .and_then(|id| raw::Oid::from_bytes(id).ok())
        .ok_or(Rejected::Shape(
            "its tree is not the one regular blob its ref names",
        ))?;
    let body = object(
        repo,
        id,
        raw::ObjectType::Blob,
        Some("its blob is not in storage here"),
    )?;
    Ok((tree.into(), body))
}

/// The most bytes a report's commit, tree or blob is read at. One a node writes is well under
/// a kibibyte, and the cap keeps a stranger's object, which deflates from a small pack to
/// gibibytes, from failing the read for want of memory.
const MAX_OBJECT: usize = 64 * 1024;

/// Reads `oid`'s bytes once, after its header says it is within `MAX_OBJECT`, and checks it is
/// a `kind`. A stranger chooses the type, size and bytes, so those are shapes, and storage
/// failing to read is storage's. The type is judged after the read, as the read checks the
/// hash and the header alone does not, so a fault in a pack entry's type fails the read. An
/// object storage does not have is `missing` when a commit names it, as whoever wrote the
/// commit chose that too. A ref's own target is there, as a fetch refuses a ref to an absent
/// object, so one missing there is storage's. Two faults read as shapes: one that raises the
/// size past the cap, and a pack storage cannot open, which libgit2 reports as not having
/// what is in it.
fn object(
    repo: &raw::Repository,
    oid: raw::Oid,
    kind: raw::ObjectType,
    missing: Option<&'static str>,
) -> Result<Vec<u8>, Rejected> {
    let odb = repo.odb().map_err(Rejected::Storage)?;
    let (size, _) = odb.read_header(oid).map_err(|err| match missing {
        Some(reason) if err.code() == raw::ErrorCode::NotFound => Rejected::Shape(reason),
        _ => Rejected::Storage(err),
    })?;
    if size > MAX_OBJECT {
        return Err(Rejected::Shape(match kind {
            raw::ObjectType::Commit => "its commit is too large",
            raw::ObjectType::Tree => "its tree is too large",
            _ => "its blob is too large",
        }));
    }
    let read = odb.read(oid).map_err(Rejected::Storage)?;
    if read.kind() != kind {
        return Err(Rejected::Shape(match kind {
            raw::ObjectType::Commit => "it is not a commit",
            raw::ObjectType::Tree => "its tree is not a tree",
            _ => "its blob is not a blob",
        }));
    }
    Ok(read.data().to_vec())
}

/// The tree, the parent count and the first `gpgsig` header of a commit's bytes, the signature
/// unfolded as git does: each continuation line without its leading space, joined by newlines.
/// `None` when it has no tree, or more than one, or one that is not 40 hex digits. Read
/// more leniently than git otherwise, which gives a stranger nothing, as the signature binds
/// only the tree.
fn commit_header(bytes: &[u8]) -> Option<(raw::Oid, usize, Option<Vec<u8>>)> {
    let end = bytes
        .windows(2)
        .position(|pair| pair == b"\n\n")
        .map_or(bytes.len(), |at| at + 1);
    let mut tree = None;
    let mut parents = 0;
    let mut signature: Option<Vec<u8>> = None;
    let mut in_signature = false;
    for line in bytes[..end].split(|byte| *byte == b'\n') {
        if let Some(rest) = line.strip_prefix(b" ") {
            if in_signature {
                let value = signature.as_mut()?;
                value.push(b'\n');
                value.extend_from_slice(rest);
            }
            continue;
        }
        in_signature = false;
        if let Some(hex) = line.strip_prefix(b"tree ") {
            if tree.is_some() {
                return None;
            }
            if hex.len() != 40 {
                return None;
            }
            tree = Some(raw::Oid::from_str(std::str::from_utf8(hex).ok()?).ok()?);
        } else if line.starts_with(b"parent ") {
            parents += 1;
        } else if let Some(value) = line.strip_prefix(b"gpgsig ")
            && signature.is_none()
        {
            signature = Some(value.to_vec());
            in_signature = true;
        }
    }
    Some((tree?, parents, signature))
}

/// The canonical v1 body of a report.
pub fn report_json(by: &NodeId, id: &str, node: &NodeId) -> String {
    format!(
        r#"{{"by":"{}","id":"{id}","node":"{}","v":1}}"#,
        by.to_human(),
        node.to_human()
    )
}

/// 16 random bytes as hex, a report's id.
pub fn new_id() -> Result<String, Error> {
    let bytes = random_bytes::<16>()?;
    Ok(bytes.iter().map(|byte| format!("{byte:02x}")).collect())
}

pub fn random_bytes<const COUNT: usize>() -> Result<[u8; COUNT], Error> {
    let mut bytes = [0u8; COUNT];
    getrandom::getrandom(&mut bytes)
        .map_err(|err| Error::msg("reading random bytes", err.to_string()))?;
    Ok(bytes)
}

/// Writes a final report's commit into `repo`: no parent, one blob `report` naming `node`, the
/// user's signature over the tree. `signature` signs the tree's raw bytes. The same inputs give
/// the same commit, so a queued publish writes the commit the report printed.
pub fn write_report(
    repo: &raw::Repository,
    user: &PublicKey,
    alias: &str,
    node: &NodeId,
    id: &str,
    time: i64,
    signature: impl FnOnce(&[u8]) -> Result<ExtendedSignature, Error>,
) -> Result<Oid, Error> {
    let body = report_json(user, id, node);
    write_signed(
        repo,
        REPORT_BLOB,
        &body,
        user,
        alias,
        time,
        &format!("Report {}\n", node.to_human()),
        signature,
    )
}

/// A signature as a commit's `gpgsig` has it, with LF line ends on every platform, because
/// `to_pem` ends its lines with CRLF on Windows and the same commit must have the same bytes.
pub fn signature_text(signature: &ExtendedSignature) -> Result<String, Error> {
    let pem = signature.to_pem().context("encoding the signature")?;
    Ok(pem.trim_end().replace("\r\n", "\n"))
}

#[allow(clippy::too_many_arguments)]
fn write_signed(
    repo: &raw::Repository,
    blob: &str,
    body: &str,
    user: &PublicKey,
    alias: &str,
    time: i64,
    message: &str,
    signature: impl FnOnce(&[u8]) -> Result<ExtendedSignature, Error>,
) -> Result<Oid, Error> {
    let blob_oid = repo
        .blob(body.as_bytes())
        .context("writing the report's blob")?;
    let mut builder = repo
        .treebuilder(None)
        .context("building the report's tree")?;
    builder
        .insert(blob, blob_oid, 0o100644)
        .context("building the report's tree")?;
    let tree_oid = builder.write().context("writing the report's tree")?;
    let tree = repo
        .find_tree(tree_oid)
        .context("reading the report's tree")?;
    let who = raw::Signature::new(
        alias,
        &format!("did:key:{}", user.to_human()),
        &raw::Time::new(time, 0),
    )
    .context("making the report's author")?;
    let buffer = repo
        .commit_create_buffer(&who, &who, message, &tree, &[])
        .context("writing the report's commit")?;
    let content = buffer
        .as_str()
        .map_err(|_| Error::msg("writing the report's commit", "not text"))?;
    let gpgsig = signature_text(&signature(tree_oid.as_bytes())?)?;
    let commit = repo
        .commit_signed(content, &gpgsig, Some("gpgsig"))
        .context("writing the report's signed commit")?;
    Ok(commit.into())
}

/// Publishes `commit`, a final report about `node` written in `scratch`, in the user's
/// namespace of `rid` through `git push`, so heartwood signs the refs and announces them.
pub fn publish(
    scratch: &Path,
    rid: RepoId,
    user: &PublicKey,
    node: &NodeId,
    commit: Oid,
) -> Result<(), Error> {
    let url = format!("{}/{user}", rid.to_string().replacen("rad:", "rad://", 1));
    // Forced, as the ref is this node's own and a report is final: whatever it had is replaced
    let output = crate::push::git_from_env()
        .args([
            "-c",
            &crate::push::no_hooks(scratch),
            "-c",
            "push.gpgSign=false",
            "push",
        ])
        .arg(&url)
        .arg(format!("+{commit}:{PREFIX}{}", node.to_human()))
        .env("GIT_DIR", scratch)
        .current_dir(scratch)
        .stdin(Stdio::null())
        .output()
        .context("running git push")?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        return Err(Error::msg(
            format!("publishing the report in {rid}"),
            crate::state::printable(stderr.trim()),
        ));
    }
    Ok(())
}

/// Writes the final report about `reported` in `rid` and publishes it in the user's namespace,
/// unless it is there already. The same report writes the same commit in every repo and on
/// every try, because its id and time are kept in the config.
pub fn publish_report(
    profile: &radicle::Profile,
    carry_dir: &Path,
    rid: RepoId,
    config: &crate::config::Config,
    reported: &crate::config::Reported,
    refusals: &mut crate::node::Refusals,
) -> Result<(), Error> {
    use radicle::storage::{ReadRepository as _, ReadStorage as _};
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
    let signer = profile
        .signer()
        .context("unlocking your Radicle CLI's private key to sign the report")?;
    let alias = profile.config.alias().to_string();
    let commit = write_report(
        &scratch_repo,
        &user,
        &alias,
        &reported.nid,
        &reported.id,
        i64::try_from(reported.at).unwrap_or(i64::MAX),
        |bytes| ExtendedSignature::try_sign(&signer, bytes).context("signing the report"),
    )?;
    let name = format!("refs/namespaces/{user}/{PREFIX}{}", reported.nid.to_human());
    let published = match repo.backend.refname_to_id(&name) {
        Ok(oid) => Some(Oid::from(oid)),
        Err(err) if err.code() == raw::ErrorCode::NotFound => None,
        Err(err) => return Err(err).context("reading the report's ref"),
    };
    if published == Some(commit) {
        return Ok(());
    }
    crate::node::refuse_report(profile, config, rid, Some(refusals))?;
    drop(repo);
    if crate::node::running(profile).is_none() {
        return Err(Error::wait("the Radicle CLI's node is not running"));
    }
    crate::node::refuse_fork(profile, config, rid, refusals)?;
    publish(&scratch, rid, &user, &reported.nid, commit)
}

#[cfg(test)]
mod tests {
    use super::*;

    const VENDORED: &str = include_str!("../tests/fixtures/report-vectors.vendored");

    #[derive(Deserialize)]
    #[serde(rename_all = "camelCase")]
    struct Vector {
        user_secret_key: String,
        by: String,
        node: String,
        id: String,
        #[serde(rename = "ref")]
        refname: String,
        blob: String,
        body: String,
        tree: String,
        commit_oid: String,
        commit: String,
    }

    fn vector() -> Vector {
        let (_, body) = crate::rule::vendored_body(VENDORED);
        serde_json::from_str(body).expect("the report vector parses")
    }

    fn seed(hex: &str) -> [u8; 32] {
        let bytes: Vec<u8> = (0..hex.len())
            .step_by(2)
            .map(|at| u8::from_str_radix(&hex[at..at + 2], 16).expect("hex"))
            .collect();
        bytes.try_into().expect("32 bytes")
    }

    fn signer(
        key: &ed25519_dalek::SigningKey,
    ) -> impl FnOnce(&[u8]) -> Result<ExtendedSignature, Error> + '_ {
        use ed25519_dalek::Signer as _;
        move |bytes| {
            let public = PublicKey::from(key.verifying_key().to_bytes());
            let sig = radicle::crypto::Signature::from(key.sign(bytes).to_bytes());
            Ok(ExtendedSignature::new(public, sig))
        }
    }

    fn repo() -> (tempfile::TempDir, raw::Repository) {
        let dir = tempfile::tempdir().expect("a temp dir");
        let repo = raw::Repository::init_bare(dir.path()).expect("a repo");
        (dir, repo)
    }

    /// Writes `body` under `blob` as a report commit signed by `key`, as Grove does.
    fn signed_commit(
        repo: &raw::Repository,
        key: &ed25519_dalek::SigningKey,
        blob: &str,
        body: &str,
    ) -> raw::Oid {
        let user = PublicKey::from(key.verifying_key().to_bytes());
        let oid = write_signed(repo, blob, body, &user, "kostis", 1, "Pause\n", signer(key))
            .expect("written");
        oid.into()
    }

    #[test]
    fn the_report_commit_is_byte_for_byte_the_one_carrier_nodes_write() {
        let vector = vector();
        let key = ed25519_dalek::SigningKey::from_bytes(&seed(&vector.user_secret_key));
        let user = PublicKey::from(key.verifying_key().to_bytes());
        let by: NodeId = vector.by.parse().expect("by");
        let node: NodeId = vector.node.parse().expect("node");
        assert_eq!(format!("{PREFIX}{}", node.to_human()), vector.refname);
        assert_eq!(REPORT_BLOB, vector.blob);
        assert_eq!(report_json(&by, &vector.id, &node), vector.body);
        let (_dir, repo) = repo();
        let commit = write_signed(
            &repo,
            REPORT_BLOB,
            &vector.body,
            &user,
            "kostis",
            1_765_400_000,
            &format!("Pause {}\n", node.to_human()),
            signer(&key),
        )
        .expect("written");
        let written = repo.find_commit(commit.into()).expect("the commit");
        assert_eq!(written.tree_id().to_string(), vector.tree);
        let odb = repo.odb().expect("odb");
        let raw_commit = odb.read(commit.into()).expect("read");
        assert_eq!(
            String::from_utf8_lossy(raw_commit.data()),
            vector.commit,
            "the commit bytes"
        );
        assert_eq!(commit.to_string(), vector.commit_oid);
    }

    #[test]
    fn a_report_pauses_only_what_the_user_signed_and_its_ref_names() {
        let vector = vector();
        let key = ed25519_dalek::SigningKey::from_bytes(&seed(&vector.user_secret_key));
        let user = PublicKey::from(key.verifying_key().to_bytes());
        let thief = ed25519_dalek::SigningKey::from_bytes(&[9; 32]);
        let by: NodeId = vector.by.parse().expect("by");
        let node: NodeId = vector.node.parse().expect("node");
        let other: NodeId = "z6MknSLrJoTcukLrE435hVNQT4JUhbvWLX4kUzqkEStBU8Vi"
            .parse()
            .expect("nid");
        let (_dir, repo) = repo();
        let set = |namespace: &NodeId, name: &str, oid: raw::Oid| {
            repo.reference(
                &format!("refs/namespaces/{}/{name}", namespace.to_human()),
                oid,
                true,
                "test",
            )
            .expect("ref");
        };
        let at = |node: &NodeId| format!("{PREFIX}{}", node.to_human());
        // A v1 report, as written
        set(
            &by,
            &at(&node),
            signed_commit(&repo, &key, REPORT_BLOB, &vector.body),
        );
        // The same body under another node's ref: refused, as its body names another node
        set(
            &by,
            &at(&other),
            signed_commit(&repo, &key, REPORT_BLOB, &vector.body),
        );
        // Signed by another key: ignored
        set(
            &other,
            &at(&node),
            signed_commit(
                &repo,
                &thief,
                REPORT_BLOB,
                &report_json(&other, &vector.id, &node),
            ),
        );
        // A body of a later version pauses the node its ref names, answered by the id it keeps
        let later = format!(r#"{{"id":"{}","v":2}}"#, "ab".repeat(16));
        set(
            &other,
            &at(&other),
            signed_commit(&repo, &key, REPORT_BLOB, &later),
        );
        // A later version's report of `by`, copied by a stranger under its own namespace and
        // the same node's ref: refused, as only the writer the body names may publish it
        let copied = format!(
            r#"{{"by":"{}","id":"{}","node":"{}","v":2}}"#,
            by.to_human(),
            "cd".repeat(16),
            node.to_human()
        );
        let stranger = PublicKey::from(
            ed25519_dalek::SigningKey::from_bytes(&[5; 32])
                .verifying_key()
                .to_bytes(),
        );
        set(
            &stranger,
            &at(&node),
            signed_commit(&repo, &key, REPORT_BLOB, &copied),
        );
        // A report naming this node raises the alarm and pauses nothing
        set(
            &other,
            &at(&user),
            signed_commit(
                &repo,
                &key,
                REPORT_BLOB,
                &report_json(&other, &vector.id, &user),
            ),
        );
        // The user's own namespace has this node's reports, which are final
        set(
            &user,
            &at(&other),
            signed_commit(
                &repo,
                &key,
                REPORT_BLOB,
                &report_json(&user, &vector.id, &other),
            ),
        );
        let read = read(&repo, &user).expect("read");
        let mut paused: Vec<(NodeId, NodeId, bool, bool, Option<String>)> = read
            .reports
            .iter()
            .map(|report| {
                (
                    report.by,
                    report.node,
                    report.is_unread,
                    report.is_final,
                    report.id.clone(),
                )
            })
            .collect();
        paused.sort();
        let mut expected = vec![
            (by, node, false, false, Some(vector.id.clone())),
            (other, other, true, false, Some("ab".repeat(16))),
            (user, other, false, true, Some(vector.id.clone())),
        ];
        expected.sort();
        assert_eq!(paused, expected);
        assert_eq!(read.alarms, vec![other]);
        assert_eq!(read.ignored.len(), 3, "{:?}", read.ignored);
    }

    /// Writes a commit `key` signs over a tree of `entries` (name, mode, blob bytes, or an
    /// empty tree for mode 040000), with `parents`.
    fn shaped(
        repo: &raw::Repository,
        key: &ed25519_dalek::SigningKey,
        entries: &[(&str, i32, &[u8])],
        parents: &[raw::Oid],
    ) -> raw::Oid {
        let mut builder = repo.treebuilder(None).expect("a tree");
        for (name, mode, bytes) in entries {
            let oid = if *mode == 0o040000 {
                repo.treebuilder(None)
                    .expect("a tree")
                    .write()
                    .expect("an empty tree")
            } else {
                repo.blob(bytes).expect("a blob")
            };
            builder.insert(name, oid, *mode).expect("an entry");
        }
        let tree_oid = builder.write().expect("the tree");
        let tree = repo.find_tree(tree_oid).expect("the tree");
        let parents: Vec<raw::Commit<'_>> = parents
            .iter()
            .map(|oid| repo.find_commit(*oid).expect("a parent"))
            .collect();
        let parents: Vec<&raw::Commit<'_>> = parents.iter().collect();
        let who = raw::Signature::new("kostis", "did:key:z", &raw::Time::new(1, 0)).expect("who");
        let buffer = repo
            .commit_create_buffer(&who, &who, "Change\n", &tree, &parents)
            .expect("a buffer");
        let signature = signer(key)(tree_oid.as_bytes()).expect("signed");
        repo.commit_signed(
            buffer.as_str().expect("text"),
            &signature_text(&signature).expect("pem"),
            Some("gpgsig"),
        )
        .expect("a commit")
    }

    /// A stranger can point a ref of its own at any commit the user signed over its tree, as a
    /// COB change is, so only the one shape a report has may count.
    #[test]
    fn a_commit_the_user_signed_of_another_shape_is_ignored_at_every_carry_ref() {
        let vector = vector();
        let key = ed25519_dalek::SigningKey::from_bytes(&seed(&vector.user_secret_key));
        let user = PublicKey::from(key.verifying_key().to_bytes());
        let node: NodeId = vector.node.parse().expect("node");
        let stranger: NodeId = "z6MknSLrJoTcukLrE435hVNQT4JUhbvWLX4kUzqkEStBU8Vi"
            .parse()
            .expect("nid");
        let (_dir, repo) = repo();
        let set = |name: &str, oid: raw::Oid| {
            repo.reference(
                &format!("refs/namespaces/{}/{name}", stranger.to_human()),
                oid,
                true,
                "test",
            )
            .expect("ref");
        };
        let change = shaped(
            &repo,
            &key,
            &[
                ("manifest", 0o100644, b"{}"),
                ("0", 0o100644, b"{\"type\":\"merge\"}"),
            ],
            &[],
        );
        let body = report_json(&stranger, &vector.id, &node);
        let well_shaped = shaped(&repo, &key, &[("report", 0o100644, body.as_bytes())], &[]);
        let parented = shaped(
            &repo,
            &key,
            &[("report", 0o100644, body.as_bytes())],
            &[well_shaped],
        );
        let executable = shaped(&repo, &key, &[("report", 0o100755, body.as_bytes())], &[]);
        let subtree = shaped(&repo, &key, &[("report", 0o040000, b"")], &[]);
        let beside = shaped(
            &repo,
            &key,
            &[
                ("report", 0o100644, body.as_bytes()),
                ("manifest", 0o100644, b"{}"),
            ],
            &[],
        );
        let notice = format!(
            r#"{{"act":"writer","by":"{}","id":"{}","v":1}}"#,
            stranger.to_human(),
            vector.id
        );
        let parented_notice = shaped(
            &repo,
            &key,
            &[("takeover", 0o100644, notice.as_bytes())],
            &[change],
        );
        let at = |node: &NodeId| format!("{PREFIX}{}", node.to_human());
        set(&at(&node), change);
        set(TAKEOVER, change);
        set(&at(&user), change);
        let others = [parented, executable, subtree, beside];
        let nodes: Vec<NodeId> = (1..=4u8)
            .map(|byte| {
                let key = ed25519_dalek::SigningKey::from_bytes(&[byte; 32]);
                PublicKey::from(key.verifying_key().to_bytes())
            })
            .collect();
        for (commit, node) in others.iter().zip(&nodes) {
            set(&at(node), *commit);
        }
        let read_all = |repo: &raw::Repository| read(repo, &user).expect("read");
        let read = read_all(&repo);
        assert_eq!(read.reports, Vec::new());
        assert_eq!(read.alarms, Vec::<NodeId>::new());
        assert_eq!(read.notices, Vec::new());
        assert_eq!(read.ignored.len(), 7, "{:?}", read.ignored);

        // A takeover with a parent is ignored, and the same one without counts
        set(TAKEOVER, parented_notice);
        assert_eq!(read_all(&repo).notices, Vec::new());
        let unparented = shaped(
            &repo,
            &key,
            &[("takeover", 0o100644, notice.as_bytes())],
            &[],
        );
        set(TAKEOVER, unparented);
        assert_eq!(read_all(&repo).notices.len(), 1);
    }

    /// Writes a commit object as raw bytes, with `tree` as its tree line and `gpgsig` as its
    /// signature header, which nothing checks the way `commit_signed` does.
    fn raw_commit(repo: &raw::Repository, tree: &str, gpgsig: &str) -> raw::Oid {
        let who = "kostis <did:key:z> 1 +0000";
        let bytes = format!("tree {tree}\nauthor {who}\ncommitter {who}\n{gpgsig}");
        repo.odb()
            .expect("odb")
            .write(raw::ObjectType::Commit, bytes.as_bytes())
            .expect("a commit")
    }

    /// A stranger's ref must not fail the read, as that stops every push, and must raise
    /// nothing with what the user signed for another ref.
    #[test]
    fn a_stranger_cannot_fail_the_read_or_raise_anything_with_what_the_user_signed() {
        let vector = vector();
        let key = ed25519_dalek::SigningKey::from_bytes(&seed(&vector.user_secret_key));
        let user = PublicKey::from(key.verifying_key().to_bytes());
        let carrier: NodeId = vector.by.parse().expect("by");
        let node: NodeId = vector.node.parse().expect("node");
        let stranger: NodeId = "z6MknSLrJoTcukLrE435hVNQT4JUhbvWLX4kUzqkEStBU8Vi"
            .parse()
            .expect("nid");
        let (_dir, repo) = repo();
        let set = |name: &str, oid: raw::Oid| {
            repo.reference(
                &format!("refs/namespaces/{}/{name}", stranger.to_human()),
                oid,
                true,
                "test",
            )
            .expect("ref");
        };
        let at = |node: &NodeId| format!("{PREFIX}{}", node.to_human());
        let gpgsig = |signed: &[u8]| {
            let pem = signature_text(&signer(&key)(signed).expect("signed")).expect("pem");
            format!("gpgsig {}\n\nChange\n", pem.replace('\n', "\n "))
        };
        let empty = repo
            .treebuilder(None)
            .and_then(|builder| builder.write())
            .expect("an empty tree");
        // A signature header that libgit2 cannot unfold, no key needed
        let malformed = raw_commit(&repo, &empty.to_string(), "gpgsig x\n y");
        // The user's signature over a blob, as an identity document carries, named as a tree
        let blob = repo.blob(b"{}").expect("a blob");
        let blob_as_tree = raw_commit(&repo, &blob.to_string(), &gpgsig(blob.as_bytes()));
        // A tree storage does not have
        let absent = raw::Oid::from_bytes(&[0x11; 20]).expect("an oid");
        let missing_tree = raw_commit(&repo, &absent.to_string(), &gpgsig(absent.as_bytes()));
        // Objects whose bytes do not parse, which a fetch stores unchecked
        let odb = repo.odb().expect("odb");
        let garbage = odb
            .write(raw::ObjectType::Commit, b"garbage")
            .expect("an object");
        let bad_tag = odb
            .write(raw::ObjectType::Tag, b"object zz\n")
            .expect("an object");
        for (commit, byte) in [
            (malformed, 1u8),
            (blob_as_tree, 2),
            (missing_tree, 3),
            (garbage, 4),
            (bad_tag, 5),
        ] {
            let key = ed25519_dalek::SigningKey::from_bytes(&[byte; 32]);
            set(
                &at(&PublicKey::from(key.verifying_key().to_bytes())),
                commit,
            );
        }
        // This node's own final report about `node`, copied to the ref naming the user
        let report = signed_commit(
            &repo,
            &key,
            REPORT_BLOB,
            &report_json(&user, &vector.id, &node),
        );
        set(&at(&user), report);
        // A carrier's takeover notice, copied
        let notice = format!(
            r#"{{"act":"writer","by":"{}","id":"{}","v":1}}"#,
            carrier.to_human(),
            vector.id
        );
        set(TAKEOVER, signed_commit(&repo, &key, TAKEOVER_BLOB, &notice));
        let read = read(&repo, &user).expect("a stranger's refs do not fail the read");
        assert_eq!(read.reports, Vec::new());
        assert_eq!(read.alarms, Vec::<NodeId>::new());
        assert_eq!(read.notices, Vec::new());
        assert_eq!(read.ignored.len(), 7, "{:?}", read.ignored);
    }

    /// An object storage cannot read could be the report that names the node about to be
    /// pushed for, so the read fails and the push with it.
    #[test]
    fn a_report_whose_objects_storage_cannot_read_fails_the_read() {
        let vector = vector();
        let key = ed25519_dalek::SigningKey::from_bytes(&seed(&vector.user_secret_key));
        let user = PublicKey::from(key.verifying_key().to_bytes());
        let by: NodeId = vector.by.parse().expect("by");
        let node: NodeId = vector.node.parse().expect("node");
        // A flipped type in a pack entry's header, which only the hash catches, in the commit,
        // the tree and the blob in turn
        for which in 0..3 {
            let (dir, repo) = repo();
            let commit = signed_commit(&repo, &key, REPORT_BLOB, &vector.body);
            repo.reference(
                &format!(
                    "refs/namespaces/{}/{PREFIX}{}",
                    by.to_human(),
                    node.to_human()
                ),
                commit,
                true,
                "test",
            )
            .expect("ref");
            let tree = repo
                .find_commit(commit)
                .and_then(|commit| commit.tree())
                .expect("the tree");
            let target = [
                commit,
                tree.id(),
                tree.get(0).expect("the report entry").id(),
            ][which];
            drop(tree);
            drop(repo);
            let git = |args: &[&str]| {
                std::process::Command::new("git")
                    .arg("-C")
                    .arg(dir.path())
                    .args(args)
                    .output()
                    .expect("git")
            };
            assert!(git(&["repack", "-a", "-d", "-q"]).status.success());
            let pack_dir = dir.path().join("objects/pack");
            let index = std::fs::read_dir(&pack_dir)
                .expect("the packs")
                .map(|entry| entry.expect("an entry").path())
                .find(|path| path.extension().is_some_and(|ext| ext == "idx"))
                .expect("the index");
            let shown = std::process::Command::new("git")
                .arg("show-index")
                .stdin(std::fs::File::open(&index).expect("the index"))
                .output()
                .expect("git show-index");
            let offset: usize = String::from_utf8(shown.stdout)
                .expect("text")
                .lines()
                .find(|line| line.contains(&target.to_string()))
                .and_then(|line| line.split_whitespace().next()?.parse().ok())
                .expect("the offset");
            let pack = index.with_extension("pack");
            let mut permissions = std::fs::metadata(&pack).expect("the pack").permissions();
            #[allow(clippy::permissions_set_readonly_false)]
            permissions.set_readonly(false);
            std::fs::set_permissions(&pack, permissions).expect("writable");
            let mut bytes = std::fs::read(&pack).expect("the pack");
            // Commit 1, tree 2, blob 3 in the entry's type bits, swapped for another
            let flipped = match (bytes[offset] >> 4) & 7 {
                1 | 2 => 3,
                _ => 1,
            };
            bytes[offset] = (bytes[offset] & 0x8f) | (flipped << 4);
            std::fs::write(&pack, &bytes).expect("corrupted");
            let repo = raw::Repository::open_bare(dir.path()).expect("the repo");
            assert!(read(&repo, &user).is_err(), "object {which}");
        }
    }
}

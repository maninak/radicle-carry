//! Stop requests, final reports and takeover notices: the refs under `refs/carry/` a node of
//! the user's publishes, signed with the user's key.
//!
//! `refs/carry/hold/<NID>` points at a commit with no parent whose tree holds one blob, `hold`:
//! `{"by":"<namespace NID>","id":"<16 random bytes, hex>","node":"<NID>","v":1}`, canonical JSON,
//! signed with the user's key as a COB change is (one SSH signature over the raw tree oid in
//! `gpgsig`). In another node's namespace it is a stop request, which pauses the node the ref
//! name gives. In the user's namespace it is the writing node's final report.
//!
//! `refs/carry/takeover` is the same shape with one blob `takeover`:
//! `{"act":"writer"|"new-key","by":"<namespace NID>","id":"<hex>","v":1}`. It says the node
//! whose namespace holds it plans to take over in a day, and rad carry only shows it.

use std::path::Path;
use std::process::Stdio;

use radicle::crypto::{ExtendedSignature, PublicKey};
use radicle::git::Oid;
use radicle::git::raw;
use radicle::identity::RepoId;
use radicle::node::NodeId;
use serde::Deserialize;

use crate::error::{Context as _, Error};

/// The prefix of a stop ref. The node it names follows it.
pub const PREFIX: &str = "refs/carry/hold/";

/// A takeover notice's ref.
pub const TAKEOVER: &str = "refs/carry/takeover";

const HOLD_BLOB: &str = "hold";
const TAKEOVER_BLOB: &str = "takeover";

/// A stop request: a valid signature by the user over a tree in the namespace of `by`, naming
/// `node` by its ref name.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Request {
    pub by: NodeId,
    pub node: NodeId,
    /// The tree the user signed, which `add` answers.
    pub tree: Oid,
    pub commit: Oid,
    /// Whether the body is a v1 body this build reads in full. One it cannot read pauses all
    /// the same, since a stop that loosens nothing is the safe reading.
    pub is_unread: bool,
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
    pub requests: Vec<Request>,
    /// Stop refs naming the user's own key, which is this writing node: ignored, and an alarm,
    /// since a carrier cannot stop the writing node. Each is the namespace that tried.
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
struct HoldBody {
    by: String,
    id: String,
    node: String,
}

#[derive(Deserialize)]
struct NoticeBody {
    act: String,
    by: String,
    id: String,
}

/// Reads every `refs/carry/` ref in the repo's namespaces but the user's own.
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
        // The user's namespace holds this node's own final reports
        if by == *user {
            continue;
        }
        let Some(target) = reference.target() else {
            read.ignored.push(format!("{name} is not a direct ref"));
            continue;
        };
        if refname == TAKEOVER {
            match signed_blob(repo, target, user, TAKEOVER_BLOB) {
                Ok((_, body)) => read.notices.push(Notice {
                    by,
                    commit: target.into(),
                    act: body.as_deref().and_then(|body| notice_act(body, &by)),
                }),
                Err(reason) => read.ignored.push(format!("{name} at {target}: {reason}")),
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
        let (tree, body) = match signed_blob(repo, target, user, HOLD_BLOB) {
            Ok(signed) => signed,
            Err(reason) => {
                read.ignored.push(format!("{name} at {target}: {reason}"));
                continue;
            }
        };
        // Only now, so a ref signed by someone else raises no alarm
        if node == *user {
            read.alarms.push(by);
            continue;
        }
        let is_unread = match body.as_deref().map(|body| hold_body(body, &by, &node)) {
            Some(Ok(Body::V1)) => false,
            Some(Ok(Body::Unread)) | None => true,
            Some(Err(reason)) => {
                read.ignored.push(format!("{name} at {target}: {reason}"));
                continue;
            }
        };
        read.requests.push(Request {
            by,
            node,
            tree,
            commit: target.into(),
            is_unread,
        });
    }
    Ok(read)
}

enum Body {
    V1,
    /// A version above 1, or a body this build cannot read.
    Unread,
}

/// Reads a hold body in the namespace of `by` under the ref naming `node`. A v1 body whose
/// `by` or `node` differs is refused, and any other body pauses as one this build cannot read.
fn hold_body(body: &[u8], by: &NodeId, node: &NodeId) -> Result<Body, &'static str> {
    let Ok(Version { v: 1 }) = serde_json::from_slice::<Version>(body) else {
        return Ok(Body::Unread);
    };
    let Ok(fields) = serde_json::from_slice::<HoldBody>(body) else {
        return Ok(Body::Unread);
    };
    if fields.by != by.to_human() {
        return Err("its body names another node as its writer");
    }
    if fields.node != node.to_human() {
        return Err("its body names another node than its ref");
    }
    if !is_id(&fields.id) {
        return Ok(Body::Unread);
    }
    Ok(Body::V1)
}

fn notice_act(body: &[u8], by: &NodeId) -> Option<String> {
    let Ok(Version { v: 1 }) = serde_json::from_slice::<Version>(body) else {
        return None;
    };
    let fields = serde_json::from_slice::<NoticeBody>(body).ok()?;
    let is_known = matches!(fields.act.as_str(), "writer" | "new-key");
    (is_known && fields.by == by.to_human() && is_id(&fields.id)).then_some(fields.act)
}

/// 16 bytes as 32 lowercase hex digits.
fn is_id(id: &str) -> bool {
    id.len() == 32
        && id
            .bytes()
            .all(|byte| matches!(byte, b'0'..=b'9' | b'a'..=b'f'))
}

/// The tree and the `blob` entry of a commit the user signed, the entry `None` when the tree
/// has no such blob. A commit that is not the user's alone fails.
fn signed_blob(
    repo: &raw::Repository,
    commit: raw::Oid,
    user: &PublicKey,
    blob: &str,
) -> Result<(Oid, Option<Vec<u8>>), &'static str> {
    let signed = repo
        .find_commit(commit)
        .map_err(|_| "it is not a commit held here")?;
    let tree = signed.tree_id();
    let (signature, _) = repo
        .extract_signature(&commit, Some("gpgsig"))
        .map_err(|_| "it carries no gpgsig")?;
    let pem = signature
        .as_str()
        .map_err(|_| "its gpgsig is not text")?
        .to_owned();
    // One SSH signature, as a COB change carries. Two would make which one counts a choice
    if pem.matches("-----BEGIN SSH SIGNATURE-----").count() != 1 {
        return Err("it does not carry exactly one SSH signature");
    }
    let (key, sig) = ExtendedSignature::from_pem(pem.as_bytes())
        .map_err(|_| "its gpgsig is not an SSH signature")?
        .into_pair();
    if key != *user {
        return Err("another key signed it");
    }
    if !crate::stamp::verify(&key, tree.as_bytes(), &sig.to_bytes()) {
        return Err("its signature does not verify");
    }
    let tree_object = repo
        .find_tree(tree)
        .map_err(|_| "its tree is not held here")?;
    let body = match tree_object.get_name(blob) {
        Some(entry) if entry.filemode() & 0o170000 == 0o100000 => Some(
            repo.find_blob(entry.id())
                .map_err(|_| "its blob is not held here")?
                .content()
                .to_vec(),
        ),
        _ => None,
    };
    Ok((tree.into(), body))
}

/// The canonical v1 hold body.
pub fn hold_json(by: &NodeId, id: &str, node: &NodeId) -> String {
    format!(
        r#"{{"by":"{}","id":"{id}","node":"{}","v":1}}"#,
        by.to_human(),
        node.to_human()
    )
}

/// 16 random bytes as hex, a report's id.
pub fn new_id() -> Result<String, Error> {
    use std::io::Read as _;
    let mut bytes = [0u8; 16];
    std::fs::File::open("/dev/urandom")
        .and_then(|mut random| random.read_exact(&mut bytes))
        .context("reading random bytes for the report's id")?;
    Ok(bytes.iter().map(|byte| format!("{byte:02x}")).collect())
}

/// Writes a final report's commit into `repo`: no parent, one blob `hold` naming `node`, the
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
    let body = hold_json(user, id, node);
    write_signed(
        repo,
        HOLD_BLOB,
        &body,
        user,
        alias,
        time,
        &format!("Report {}\n", node.to_human()),
        signature,
    )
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
    let pem = signature(tree_oid.as_bytes())?
        .to_pem()
        .context("encoding the report's signature")?;
    let commit = repo
        .commit_signed(content, pem.trim_end(), Some("gpgsig"))
        .context("writing the report's signed commit")?;
    Ok(commit.into())
}

/// Publishes `commit`, a final report about `node` held in `scratch`, in the user's namespace
/// of `rid` through `git push`, so heartwood signs the refs and announces them.
pub fn publish(
    scratch: &Path,
    rid: RepoId,
    user: &PublicKey,
    node: &NodeId,
    commit: Oid,
) -> Result<(), Error> {
    let url = format!("{}/{user}", rid.to_string().replacen("rad:", "rad://", 1));
    // Forced, as the ref is this node's own and a report is final: whatever it held is replaced
    let output = crate::push::git_from_env()
        .args([
            "-c",
            "core.hooksPath=/dev/null",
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
    reported: &crate::config::Reported,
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
        .context("unlocking the key to sign the report")?;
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
    let held = match repo.backend.refname_to_id(&name) {
        Ok(oid) => Some(Oid::from(oid)),
        Err(err) if err.code() == raw::ErrorCode::NotFound => None,
        Err(err) => return Err(err).context("reading the report's ref"),
    };
    if held == Some(commit) {
        return Ok(());
    }
    drop(repo);
    publish(&scratch, rid, &user, &reported.nid, commit)
}

#[cfg(test)]
mod tests {
    use super::*;

    const VENDORED: &str = include_str!("../tests/fixtures/stop-request-vectors.vendored");

    #[derive(Deserialize)]
    #[serde(rename_all = "camelCase")]
    struct Vector {
        user_secret_key: String,
        by: String,
        node: String,
        id: String,
        body: String,
        tree: String,
        commit_oid: String,
        commit: String,
    }

    fn vector() -> Vector {
        let (_, body) = crate::rule::vendored_body(VENDORED);
        serde_json::from_str(body).expect("the stop request vector parses")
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

    /// Writes `body` under `blob` as a request commit signed by `key`, as Grove does.
    fn request(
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
    fn the_report_commit_is_byte_for_byte_the_request_carrier_nodes_write() {
        let vector = vector();
        let key = ed25519_dalek::SigningKey::from_bytes(&seed(&vector.user_secret_key));
        let user = PublicKey::from(key.verifying_key().to_bytes());
        let by: NodeId = vector.by.parse().expect("by");
        let node: NodeId = vector.node.parse().expect("node");
        assert_eq!(hold_json(&by, &vector.id, &node), vector.body);
        let (_dir, repo) = repo();
        let commit = write_signed(
            &repo,
            HOLD_BLOB,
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
    fn a_stop_ref_pauses_only_what_the_user_signed_and_its_ref_names() {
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
        // A v1 request, as written
        set(
            &by,
            &at(&node),
            request(&repo, &key, HOLD_BLOB, &vector.body),
        );
        // The same body under another node's ref: refused, as its body names another node
        set(
            &by,
            &at(&other),
            request(&repo, &key, HOLD_BLOB, &vector.body),
        );
        // Signed by another key: ignored
        set(
            &other,
            &at(&node),
            request(
                &repo,
                &thief,
                HOLD_BLOB,
                &hold_json(&other, &vector.id, &node),
            ),
        );
        // A body of a later version pauses the node its ref names
        set(
            &other,
            &at(&other),
            request(&repo, &key, HOLD_BLOB, r#"{"v":2}"#),
        );
        // A request naming the user's own key raises the alarm and pauses nothing
        set(
            &other,
            &at(&user),
            request(
                &repo,
                &key,
                HOLD_BLOB,
                &hold_json(&other, &vector.id, &user),
            ),
        );
        // The user's own namespace holds this node's reports, never a request
        set(
            &user,
            &at(&other),
            request(
                &repo,
                &key,
                HOLD_BLOB,
                &hold_json(&user, &vector.id, &other),
            ),
        );
        let read = read(&repo, &user).expect("read");
        let paused: Vec<(NodeId, NodeId, bool)> = read
            .requests
            .iter()
            .map(|request| (request.by, request.node, request.is_unread))
            .collect();
        assert_eq!(paused, vec![(by, node, false), (other, other, true)]);
        assert_eq!(read.alarms, vec![other]);
        assert_eq!(read.ignored.len(), 2, "{:?}", read.ignored);
    }
}

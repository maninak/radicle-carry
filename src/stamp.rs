//! Reading the node stamp: the `node` blob a carrier node puts in each change it makes, which
//! names that node and carries its own signature over what the change contains.
//!
//! The blob is `{"nid":"z6Mk…","sig":"z…","v":1}`. `sig` is the node key's Ed25519 signature
//! over the payload [`payload`] builds, which binds the repo, the COB type, the object, the
//! manifest and the actions in order, so a stamp lifted onto another change does not verify.
//! The signature made with your Radicle CLI's private key over the change's tree covers the stamp in turn.

use radicle::crypto::PublicKey;
use radicle::git::Oid;
use radicle::git::raw;
use radicle::identity::RepoId;
use serde::Deserialize;
use serde::de::IgnoredAny;

/// The name of the stamp's entry in a change's tree.
pub const ENTRY: &str = "node";

/// The first line of the signed payload, which also names its version.
const DOMAIN: &str = "radicle-node-stamp/1";

/// The one version this reader knows.
const VERSION: u64 = 1;

const SIGNATURE_BYTES: usize = 64;

/// What a change's stamp says.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Read {
    /// A valid v1 stamp of this node.
    Node(PublicKey),
    /// A stamp of a version above 1, which this build cannot judge, so a merge waits.
    Newer,
    /// No stamp.
    Unstamped,
    /// A stamp that is not valid, which counts as no stamp. The caller logs it.
    Bad {
        reason: &'static str,
        /// The node the stamp claims, when it names one in the right form.
        claims: Option<PublicKey>,
    },
}

/// Which change a stamp sits on.
#[derive(Debug, Clone, Copy)]
pub struct Scope<'a> {
    pub rid: RepoId,
    pub type_name: &'a str,
    /// The COB the change belongs to, or `None` for its root change.
    pub object: Option<Oid>,
}

/// What a change contains that its stamp binds.
#[derive(Debug, Clone)]
pub struct Content {
    pub manifest: Oid,
    pub actions: Vec<Oid>,
}

/// The bytes a stamp signs, one line each, every line ending in a newline.
pub fn payload(scope: &Scope<'_>, content: &Content) -> Vec<u8> {
    let object = scope.object.map(|oid| oid.to_string()).unwrap_or_default();
    let mut lines = vec![
        DOMAIN.to_owned(),
        scope.rid.to_string(),
        scope.type_name.to_owned(),
        object,
        content.manifest.to_string(),
    ];
    lines.extend(content.actions.iter().map(Oid::to_string));
    lines
        .iter()
        .map(|line| format!("{line}\n"))
        .collect::<String>()
        .into_bytes()
}

/// The version alone, read with the stamp's other fields declared, so a repeated `nid` or
/// `sig` fails as serde fails it, even on a stamp whose version is newer.
#[derive(Deserialize)]
struct Version {
    v: u64,
    #[serde(default)]
    #[allow(dead_code)]
    nid: Option<IgnoredAny>,
    #[serde(default)]
    #[allow(dead_code)]
    sig: Option<IgnoredAny>,
}

#[derive(Deserialize)]
struct Fields {
    nid: String,
    sig: String,
}

/// Reads a stamp blob for the change `scope` and `content` describe.
pub fn read_blob(blob: &[u8], scope: &Scope<'_>, content: &Content) -> Read {
    let bad = |reason, claims| Read::Bad { reason, claims };
    // A version past u64, a float, a string or a negative number fails here, as it fails serde
    let Ok(version) = serde_json::from_slice::<Version>(blob) else {
        return bad(
            "its stamp is not a JSON object with an integer version",
            None,
        );
    };
    if version.v > VERSION {
        return Read::Newer;
    }
    if version.v != VERSION {
        return bad("its stamp has a version this reader does not know", None);
    }
    let Ok(fields) = serde_json::from_slice::<Fields>(blob) else {
        return bad("its stamp lacks a string nid or sig", None);
    };
    let Some(nid) = canonical_nid(&fields.nid) else {
        return bad("its stamp names no Node ID in the z6Mk form", None);
    };
    let Some(signature) = canonical_signature(&fields.sig) else {
        return bad(
            "its stamp has no 64-byte signature in the z form",
            Some(nid),
        );
    };
    if !verify(&nid, &payload(scope, content), &signature) {
        return bad(
            "its stamp signature does not verify for this repo, object and actions",
            Some(nid),
        );
    }
    Read::Node(nid)
}

/// A Node ID written the one way it prints, so two spellings never name one node.
fn canonical_nid(nid: &str) -> Option<PublicKey> {
    let key = nid.parse::<PublicKey>().ok()?;
    (key.to_human() == nid).then_some(key)
}

/// A `z` multibase base58btc signature of 64 bytes, in the one spelling base58 has for them.
fn canonical_signature(sig: &str) -> Option<[u8; SIGNATURE_BYTES]> {
    let (base, bytes) = multibase::decode(sig).ok()?;
    if base != multibase::Base::Base58Btc || multibase::encode(base, &bytes) != sig {
        return None;
    }
    bytes.try_into().ok()
}

/// Ed25519 under RFC 8032's strict rules, which carrier nodes verify by too, so a signature
/// one side accepts the other never refuses.
pub fn verify(key: &PublicKey, message: &[u8], signature: &[u8; SIGNATURE_BYTES]) -> bool {
    let Ok(key) = ed25519_dalek::VerifyingKey::from_bytes(&key.into_inner()) else {
        return false;
    };
    key.verify_strict(message, &ed25519_dalek::Signature::from_bytes(signature))
        .is_ok()
}

/// Reads the stamp of `change`, a change of COB `object` of type `type_name` in `rid`, from
/// `tree`, the tree its signature covers as heartwood's loader read it. libgit2 never parses the
/// commit, because a stranger can commit a change the user signed again with headers in
/// an order heartwood reads and libgit2 refuses, and that would fail the read.
///
/// An object missing from storage is an error, because it can still arrive and the stamp
/// should then be read again, never taken as absent.
pub fn read(
    repo: &raw::Repository,
    rid: RepoId,
    type_name: &str,
    object: Oid,
    change: Oid,
    tree: Oid,
) -> Result<Read, raw::Error> {
    let tree = repo.find_tree(tree.into())?;
    // `get_name` is libgit2's lookup, which carrier nodes reproduce
    let (Some(entry), Some(manifest)) = (tree.get_name(ENTRY), tree.get_name("manifest")) else {
        return Ok(Read::Unstamped);
    };
    if is_gitlink(manifest.filemode()) {
        return Ok(Read::Unstamped);
    }
    if entry.filemode() & 0o170000 != 0o100000 {
        return Ok(Read::Bad {
            reason: "its stamp entry is not a blob",
            claims: None,
        });
    }
    let Some(actions) = actions(&tree) else {
        return Ok(Read::Bad {
            reason: "it has an action index that Radicle releases read differently",
            claims: None,
        });
    };
    let blob = repo.find_blob(entry.id())?;
    let scope = Scope {
        rid,
        type_name,
        object: (change != object).then_some(object),
    };
    let content = Content {
        manifest: manifest.id().into(),
        actions,
    };
    Ok(read_blob(blob.content(), &scope, &content))
}

fn is_gitlink(mode: i32) -> bool {
    mode & 0o170000 == 0o160000
}

/// The action blobs of a change in the order of their indexes. `None` unless the numbered
/// entries are blobs named 0 up with no gap or repeat, at most 127, because Radicle releases
/// differ on any other numbering and a stamp covers the blobs, not their names. 1.10 reads an
/// index as an `i8` and applies what it can, so it applies `-1` and `01` and leaves out 128.
/// 1.11 refuses the whole change for a sign, a leading zero, a gap or a numbered tree, and
/// applies 128 after 0 to 127. Carrier nodes do the same.
fn actions(tree: &raw::Tree<'_>) -> Option<Vec<Oid>> {
    let mut by_index = std::collections::BTreeMap::new();
    for entry in tree {
        let Ok(name) = entry.name() else { continue };
        let digits = name.strip_prefix(['+', '-']).unwrap_or(name);
        if digits.is_empty() || !digits.bytes().all(|byte| byte.is_ascii_digit()) {
            continue;
        }
        let index = name.parse::<i8>().ok()?;
        if index.to_string() != name || entry.kind() != Some(raw::ObjectType::Blob) {
            return None;
        }
        if by_index.insert(index, Oid::from(entry.id())).is_some() {
            return None;
        }
    }
    let is_contiguous = by_index
        .keys()
        .copied()
        .eq((0..=i8::MAX).take(by_index.len()));
    is_contiguous.then(|| by_index.into_values().collect())
}

#[cfg(test)]
mod tests {
    use super::*;

    use serde::Deserialize;

    const VENDORED: &str = include_str!("../tests/fixtures/node-stamp-vectors.vendored");

    #[derive(Deserialize)]
    #[serde(rename_all = "camelCase")]
    struct Vectors {
        payload: String,
        node_id: String,
        cases: Vec<Case>,
    }

    #[derive(Deserialize)]
    #[serde(rename_all = "camelCase")]
    struct Case {
        name: String,
        rid: String,
        type_name: String,
        object_id: Option<String>,
        manifest: String,
        actions: Vec<String>,
        blob: String,
        expect: Option<serde_json::Value>,
    }

    fn vectors() -> Vectors {
        let (_, body) = crate::rule::vendored_body(VENDORED);
        let Ok(vectors) = serde_json::from_str(body) else {
            panic!("the vendored stamp vectors do not parse");
        };
        vectors
    }

    fn oid(hex: &str) -> Oid {
        let Ok(oid) = hex.parse() else {
            panic!("{hex} is no oid")
        };
        oid
    }

    #[test]
    fn every_shared_stamp_vector_reads_as_it_expects() {
        let vectors = vectors();
        assert!(vectors.cases.len() >= 20, "the vector list lost its cases");
        for case in &vectors.cases {
            let Ok(rid) = case.rid.parse::<RepoId>() else {
                panic!("{}: bad rid", case.name)
            };
            let scope = Scope {
                rid,
                type_name: &case.type_name,
                object: case.object_id.as_deref().map(oid),
            };
            let content = Content {
                manifest: oid(&case.manifest),
                actions: case.actions.iter().map(|a| oid(a)).collect(),
            };
            let read = read_blob(case.blob.as_bytes(), &scope, &content);
            let got = match &read {
                Read::Node(nid) => Some(serde_json::json!({ "nid": nid.to_human() })),
                Read::Newer => Some(serde_json::json!("newer")),
                Read::Unstamped | Read::Bad { .. } => None,
            };
            assert_eq!(got, case.expect, "{}: read {read:?}", case.name);
        }
    }

    #[test]
    fn the_payload_is_the_one_carrier_nodes_sign() {
        let vectors = vectors();
        let first = &vectors.cases[0];
        let Ok(rid) = first.rid.parse::<RepoId>() else {
            panic!("bad rid")
        };
        let scope = Scope {
            rid,
            type_name: &first.type_name,
            object: first.object_id.as_deref().map(oid),
        };
        let content = Content {
            manifest: oid(&first.manifest),
            actions: first.actions.iter().map(|a| oid(a)).collect(),
        };
        assert_eq!(payload(&scope, &content), vectors.payload.as_bytes());
        assert_eq!(
            read_blob(first.blob.as_bytes(), &scope, &content),
            Read::Node(
                vectors
                    .node_id
                    .parse()
                    .unwrap_or_else(|_| panic!("bad nid"))
            )
        );
    }

    #[test]
    fn a_change_tree_binds_its_numbered_actions_in_number_order() {
        let dir = tempfile::tempdir().unwrap_or_else(|e| panic!("{e}"));
        let repo = raw::Repository::init_bare(dir.path()).unwrap_or_else(|e| panic!("{e}"));
        let blob = |bytes: &[u8]| repo.blob(bytes).unwrap_or_else(|e| panic!("{e}"));
        let manifest = blob(b"{\"typeName\":\"xyz.radicle.patch\",\"version\":1}");
        let actions: Vec<_> = (0..11u8).map(|index| blob(&[index])).collect();
        let seed = [7u8; 32];
        let key = ed25519_dalek::SigningKey::from_bytes(&seed);
        let nid = PublicKey::from(key.verifying_key().to_bytes());
        let rid: RepoId = "rad:zp3u5PhN9wrNpsGCwfkeedq6MYc"
            .parse()
            .unwrap_or_else(|_| panic!("bad rid"));
        let object = oid("aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa");
        // Numeric order, where a name sort would put 10 before 2
        let content = Content {
            manifest: manifest.into(),
            actions: actions.iter().copied().map(Oid::from).collect(),
        };
        let scope = Scope {
            rid,
            type_name: "xyz.radicle.patch",
            object: Some(object),
        };
        use ed25519_dalek::Signer as _;
        let sig = key.sign(&payload(&scope, &content)).to_bytes();
        let stamp = format!(
            "{{\"nid\":\"{}\",\"sig\":\"{}\",\"v\":1}}",
            nid.to_human(),
            multibase::encode(multibase::Base::Base58Btc, sig)
        );
        let mut tree = repo.treebuilder(None).unwrap_or_else(|e| panic!("{e}"));
        for (name, id) in [
            ("manifest", manifest),
            ("embeds", blob(b"not an action")),
            (ENTRY, blob(stamp.as_bytes())),
        ] {
            tree.insert(name, id, 0o100644)
                .unwrap_or_else(|e| panic!("{e}"));
        }
        for (index, action) in actions.iter().enumerate() {
            tree.insert(index.to_string(), *action, 0o100644)
                .unwrap_or_else(|e| panic!("{e}"));
        }
        let who = raw::Signature::now("t", "t@t").unwrap_or_else(|e| panic!("{e}"));
        let read_tree = |tree: raw::Oid| {
            let tree = repo.find_tree(tree).unwrap_or_else(|e| panic!("{e}"));
            let change = repo
                .commit(None, &who, &who, "change", &tree, &[])
                .unwrap_or_else(|e| panic!("{e}"));
            read(
                &repo,
                rid,
                "xyz.radicle.patch",
                object,
                change.into(),
                tree.id().into(),
            )
            .unwrap_or_else(|e| panic!("{e}"))
        };
        let stamped = tree.write().unwrap_or_else(|e| panic!("{e}"));
        assert_eq!(read_tree(stamped), Read::Node(nid));
    }

    /// A stamp covers the action blobs in order and not their names, so whoever has the
    /// user's private key can number a stamped change again and the stamp still verifies.
    #[test]
    fn only_actions_numbered_from_0_with_no_gap_or_repeat_count() {
        let dir = tempfile::tempdir().unwrap_or_else(|e| panic!("{e}"));
        let repo = raw::Repository::init_bare(dir.path()).unwrap_or_else(|e| panic!("{e}"));
        let odb = repo.odb().unwrap_or_else(|e| panic!("{e}"));
        let blob = repo.blob(b"act").unwrap_or_else(|e| panic!("{e}"));
        let empty = odb
            .write(raw::ObjectType::Tree, b"")
            .unwrap_or_else(|e| panic!("{e}"));
        // Written raw, because a tree builder keeps one entry of a name
        let read = |entries: &[(&str, &str, raw::Oid)]| {
            let mut bytes = Vec::new();
            for (mode, name, id) in entries {
                bytes.extend(format!("{mode} {name}\0").bytes());
                bytes.extend(id.as_bytes());
            }
            let id = odb
                .write(raw::ObjectType::Tree, &bytes)
                .unwrap_or_else(|e| panic!("{e}"));
            // libgit2 2 refuses a tree with two entries of a name
            let tree = repo.find_tree(id).ok()?;
            assert_eq!(tree.len(), entries.len(), "libgit2 read every entry");
            actions(&tree).map(|found| found.len())
        };
        const FILE: &str = "100644";
        let mut names: Vec<String> = (0..128).map(|index| index.to_string()).collect();
        names.sort();
        let mut full: Vec<_> = names.iter().map(|n| (FILE, n.as_str(), blob)).collect();
        assert_eq!(read(&full), Some(128));
        full.push((FILE, "manifest", blob));
        assert_eq!(read(&full), Some(128));
        full.insert(32, (FILE, "128", blob));
        let one = (FILE, "0", blob);
        assert_eq!(read(&[one, ("120000", "1", blob)]), Some(2), "a symlink");
        let refused = [
            ("128 after 0 to 127", full),
            ("a gap", vec![one, (FILE, "2", blob)]),
            ("no 0", vec![(FILE, "1", blob)]),
            ("a repeat", vec![one, one]),
            (
                "a directory",
                vec![one, (FILE, "1", blob), ("40000", "2", empty)],
            ),
            (
                "a gitlink",
                vec![one, (FILE, "1", blob), ("160000", "2", blob)],
            ),
            ("a minus", vec![(FILE, "-0", blob)]),
            ("a negative", vec![(FILE, "-1", blob), one]),
            ("a plus", vec![(FILE, "+0", blob)]),
            ("a leading zero", vec![one, (FILE, "01", blob)]),
            (
                "a huge number",
                vec![one, (FILE, "99999999999999999999", blob)],
            ),
        ];
        let counted: Vec<_> = refused
            .iter()
            .filter(|(_, entries)| read(entries).is_some())
            .map(|(what, _)| *what)
            .collect();
        assert_eq!(counted, Vec::<&str>::new());
    }
}

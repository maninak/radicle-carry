//! Stands in for a Grove carrier in `tests/two_nodes.sh`: signs a patch Merge with the
//! profile's key and publishes it in another node's namespace, as Grove does on a phone.
//!
//! `carry_sim sign <rid> <patch> <revision> <commit> <scratch-storage>` runs as the signer
//! (`RAD_HOME` of that profile) and prints the patch tip it wrote in the scratch storage.
//! `carry_sim comment <rid> <patch> <revision> <scratch-storage>` does the same for a comment by
//! the profile's key, which takes every tip the scratch storage has as a parent.
//! `carry_sim revise <rid> <patch> <base> <head> <scratch-storage>` adds a revision by the
//! profile's key, whose head commit the scratch storage must have.
//! `carry_sim redact <rid> <patch> <revision> <comment> <scratch-storage>` deletes a comment
//! on that revision as the profile's key.
//! `carry_sim publish <rid> <patch> <tip> <scratch-storage>` runs as the carrier, takes that
//! tip into the carrier's own namespace, signs its refs and announces them.
//! `carry_sim issue <rid> <title> <scratch-storage>` opens an issue as the profile's key and
//! prints its id, which is also its tip, and
//! `carry_sim publish-issue <rid> <issue> <tip> <scratch-storage>` publishes it as `publish`
//! does a patch.
//! `carry_sim report <rid> <by> <node> <scratch-storage>` runs as the user and writes a report
//! from node `by` naming node `node`, printing its commit, and
//! `carry_sim publish-report <rid> <node> <commit> <scratch-storage>` runs as `by` and
//! publishes it at `refs/carry/reports/<node>` in its own namespace.
//!
//! With `CARRY_SIM_STAMP_HOME` set to a node's `RAD_HOME`, `sign`, `comment`, `revise`,
//! `redact` and `issue` stamp the change with that node's private key, as a carrier node names
//! itself in each change it writes, and sign the change again with the profile's key. With
//! `CARRY_SIM_TREE_ONLY` set too, they sign it as Radicle 1.10.3 and an older Grove do, over
//! its tree alone.

use std::env;
use std::process::{Command, ExitCode};

use radicle::Profile;
use radicle::cob::cache::NoCache;
use radicle::cob::patch::{self, PatchId, RevisionId};
use radicle::cob::store::access::WriteAs;
use radicle::git::{self, Oid};
use radicle::identity::RepoId;
use radicle::node::{Handle as _, Node};
use radicle::storage::git::Storage;
use radicle::storage::{ReadRepository as _, ReadStorage as _, SignRepository as _};

fn main() -> ExitCode {
    let args: Vec<String> = env::args().skip(1).collect();
    let result = match args
        .iter()
        .map(String::as_str)
        .collect::<Vec<_>>()
        .as_slice()
    {
        ["sign", rid, patch, revision, commit, scratch] => {
            sign(rid, patch, revision, commit, scratch)
        }
        ["comment", rid, patch, revision, scratch] => revision
            .parse::<Oid>()
            .map_err(Into::into)
            .and_then(|revision| write(rid, patch, scratch, Op::Comment(revision.into()))),
        ["revise", rid, patch, base, head, scratch] => base
            .parse::<Oid>()
            .and_then(|base| Ok((base, head.parse::<Oid>()?)))
            .map_err(Into::into)
            .and_then(|(base, head)| write(rid, patch, scratch, Op::Revise(base, head))),
        ["redact", rid, patch, revision, comment, scratch] => revision
            .parse::<Oid>()
            .and_then(|revision| Ok((revision, comment.parse::<Oid>()?)))
            .map_err(Into::into)
            .and_then(|(revision, comment)| {
                write(rid, patch, scratch, Op::Redact(revision.into(), comment))
            }),
        ["publish", rid, patch, tip, scratch] => publish(
            rid,
            &format!("refs/cobs/xyz.radicle.patch/{patch}"),
            tip,
            scratch,
        ),
        ["issue", rid, title, scratch] => issue(rid, title, scratch),
        ["publish-issue", rid, issue, tip, scratch] => publish(
            rid,
            &format!("refs/cobs/xyz.radicle.issue/{issue}"),
            tip,
            scratch,
        ),
        ["report", rid, by, node, scratch] => report(rid, by, node, scratch),
        ["publish-report", rid, node, commit, scratch] => {
            publish(rid, &format!("refs/carry/reports/{node}"), commit, scratch)
        }
        _ => Err("usage: carry_sim sign|comment|revise|redact|publish|issue|publish-issue|report|publish-report ...".into()),
    };
    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(err) => {
            eprintln!("carry_sim: {err}");
            ExitCode::FAILURE
        }
    }
}

type Result<T> = std::result::Result<T, Box<dyn std::error::Error>>;

fn sign(rid: &str, patch: &str, revision: &str, commit: &str, scratch: &str) -> Result<()> {
    let revision = RevisionId::from(revision.parse::<Oid>()?);
    let commit: Oid = commit.parse()?;
    write(rid, patch, scratch, Op::Merge(revision, commit))
}

enum Op {
    Merge(RevisionId, Oid),
    Comment(RevisionId),
    Revise(Oid, Oid),
    Redact(RevisionId, Oid),
}

/// Runs `op` on the patch as the profile's key in the scratch storage, and prints the patch
/// tip it leaves in the profile's namespace there.
fn write(rid: &str, patch: &str, scratch: &str, op: Op) -> Result<()> {
    let profile = Profile::load()?;
    let rid: RepoId = rid.parse()?;
    let patch: PatchId = patch.parse()?;
    let signer = profile.signer()?;
    let storage = Storage::open(
        scratch,
        git::UserInfo {
            alias: profile.config.alias().clone(),
            key: *profile.id(),
        },
    )?;
    let repo = storage.repository(rid)?;
    let mut patches = patch::Patches::open(&repo, WriteAs::new(&signer))?;
    let mut cache = NoCache;
    let mut handle = patches.get_mut(&patch, &mut cache)?;
    match op {
        Op::Merge(revision, commit) => {
            let _merged = handle.merge(revision, commit)?;
        }
        Op::Comment(revision) => {
            handle.comment(revision, "a comment on top", None, None, [])?;
        }
        Op::Revise(base, head) => {
            handle.update("a newer revision", base, head)?;
        }
        Op::Redact(revision, comment) => {
            handle.comment_redact(revision, comment)?;
        }
    }
    let refname = format!(
        "refs/namespaces/{}/refs/cobs/xyz.radicle.patch/{patch}",
        profile.id()
    );
    let mut tip = repo.backend.refname_to_id(&refname)?;
    if let Ok(home) = env::var("CARRY_SIM_STAMP_HOME") {
        tip = stamp(
            &repo.backend,
            rid,
            "xyz.radicle.patch",
            *patch,
            tip,
            &home,
            &signer,
        )?;
        repo.backend
            .reference(&refname, tip, true, "carry_sim: stamp the change")?;
    }
    println!("{tip}");
    Ok(())
}

/// Opens an issue as the profile's key in the scratch storage, and prints its id, which is also
/// the tip it leaves in the profile's namespace there.
fn issue(rid: &str, title: &str, scratch: &str) -> Result<()> {
    let profile = Profile::load()?;
    let rid: RepoId = rid.parse()?;
    let signer = profile.signer()?;
    let storage = Storage::open(
        scratch,
        git::UserInfo {
            alias: profile.config.alias().clone(),
            key: *profile.id(),
        },
    )?;
    let repo = storage.repository(rid)?;
    let mut issues = radicle::cob::issue::Cache::no_cache(&repo, &signer)?;
    let opened = issues.create(radicle::cob::Title::new(title)?, "", &[], &[], [])?;
    let mut id: Oid = **opened.id();
    let prefix = format!(
        "refs/namespaces/{}/refs/cobs/xyz.radicle.issue",
        profile.id()
    );
    if let Ok(home) = env::var("CARRY_SIM_STAMP_HOME") {
        // The first change is the issue, so stamping it gives the issue a new id
        let stamped = stamp(
            &repo.backend,
            rid,
            "xyz.radicle.issue",
            id,
            id.into(),
            &home,
            &signer,
        )?;
        repo.backend
            .find_reference(&format!("{prefix}/{id}"))?
            .delete()?;
        id = stamped.into();
        repo.backend.reference(
            &format!("{prefix}/{id}"),
            stamped,
            true,
            "carry_sim: stamp the change",
        )?;
    }
    println!("{id}");
    Ok(())
}

/// Adds a `node` entry to the change `tip`, signed by the key under `home` over the repo, the
/// object, the manifest and the action blobs, then signs the commit again with `signer`, as a
/// carrier node writes a change. Returns the new change.
fn stamp(
    repo: &git::raw::Repository,
    rid: RepoId,
    type_name: &str,
    object: Oid,
    tip: git::raw::Oid,
    home: &str,
    signer: &radicle::profile::Signer,
) -> Result<git::raw::Oid> {
    let key = radicle::crypto::ssh::Keystore::new(&std::path::Path::new(home).join("keys"))
        .secret_key(radicle::profile::env::passphrase())?
        .ok_or("no key to stamp with")?;
    let nid = *key.as_ref();
    let dalek = ed25519_dalek::SigningKey::from_keypair_bytes(&key.to_keypair_bytes())?;
    let commit = repo.find_commit(tip)?;
    let tree = commit.tree()?;
    let is_tree_only = env::var_os("CARRY_SIM_TREE_ONLY").is_some();
    let mut manifest = radicle::cob::Manifest::new(type_name.parse()?, Default::default());
    if !is_tree_only {
        manifest = manifest.with_dual_signatures();
    }
    let manifest = repo.blob(&serde_json::to_vec(&manifest)?)?;
    let mut actions = std::collections::BTreeMap::new();
    for entry in &tree {
        if let Some(number) = entry.name().ok().and_then(|name| name.parse::<i8>().ok()) {
            actions.insert(number, entry.id());
        }
    }
    let object = if Oid::from(tip) == object {
        String::new()
    } else {
        object.to_string()
    };
    let mut payload = format!("radicle-node-stamp/1\n{rid}\n{type_name}\n{object}\n{manifest}\n");
    for action in actions.values() {
        payload.push_str(&format!("{action}\n"));
    }
    let signature = ed25519_dalek::Signer::sign(&dalek, payload.as_bytes());
    let body = format!(
        r#"{{"nid":"{}","sig":"{}","v":1}}"#,
        nid.to_human(),
        multibase::encode(multibase::Base::Base58Btc, signature.to_bytes())
    );
    let blob = repo.blob(body.as_bytes())?;
    let mut builder = repo.treebuilder(Some(&tree))?;
    builder.insert("node", blob, 0o100644)?;
    builder.insert("manifest", manifest, 0o100644)?;
    let new_tree = builder.write()?;
    // Signed over the commit and then over its tree, as Grove and Radicle 1.11.0 sign
    let odb = repo.odb()?;
    let change = String::from_utf8(odb.read(tip)?.data().to_vec())?;
    let (headers, message) = change
        .split_once("\n\n")
        .ok_or("the change has no message")?;
    let (headers, _) = headers
        .split_once("\ngpgsig ")
        .ok_or("the change is not signed")?;
    let headers = headers.replacen(&tree.id().to_string(), &new_tree.to_string(), 1);
    let sign = |bytes: &[u8]| -> Result<String> {
        let pem = radicle::crypto::ExtendedSignature::try_sign(signer, bytes)?.to_pem()?;
        let pem = pem.trim_end().replace("\r\n", "\n");
        Ok(format!("\ngpgsig {}", pem.replace('\n', "\n ")))
    };
    let over_commit = if is_tree_only {
        String::new()
    } else {
        sign(format!("{headers}\n\n{message}").as_bytes())?
    };
    let over_tree = sign(new_tree.as_bytes())?;
    let change = format!("{headers}{over_commit}{over_tree}\n\n{message}");
    Ok(odb.write(git::raw::ObjectType::Commit, change.as_bytes())?)
}

/// Writes a report from `by` naming `node`, signed by the profile's key, in the scratch
/// storage, and prints its commit.
fn report(rid: &str, by: &str, node: &str, scratch: &str) -> Result<()> {
    let profile = Profile::load()?;
    let rid: RepoId = rid.parse()?;
    let signer = profile.signer()?;
    let storage = Storage::open(
        scratch,
        git::UserInfo {
            alias: profile.config.alias().clone(),
            key: *profile.id(),
        },
    )?;
    let repo = storage.repository(rid)?;
    let repo = &repo.backend;
    let id: String = (0..16).map(|_| format!("{:02x}", rand_byte())).collect();
    let body = format!(r#"{{"by":"{by}","id":"{id}","node":"{node}","v":1}}"#);
    let blob = repo.blob(body.as_bytes())?;
    let mut builder = repo.treebuilder(None)?;
    builder.insert("report", blob, 0o100644)?;
    let tree = repo.find_tree(builder.write()?)?;
    let who = git::raw::Signature::now(
        profile.config.alias().as_str(),
        &format!("did:key:{}", profile.id().to_human()),
    )?;
    let buffer = repo.commit_create_buffer(&who, &who, &format!("Pause {node}\n"), &tree, &[])?;
    let pem =
        radicle::crypto::ExtendedSignature::try_sign(&signer, tree.id().as_bytes())?.to_pem()?;
    let commit = repo.commit_signed(
        std::str::from_utf8(&buffer)?,
        pem.trim_end(),
        Some("gpgsig"),
    )?;
    println!("{commit}");
    Ok(())
}

fn rand_byte() -> u8 {
    use std::io::Read as _;
    let mut byte = [0u8; 1];
    // A test helper, so a read that fails leaves a zero, which still makes a valid id
    let _ = std::fs::File::open("/dev/urandom").and_then(|mut file| file.read_exact(&mut byte));
    byte[0]
}

fn publish(rid: &str, reference: &str, tip: &str, scratch: &str) -> Result<()> {
    let profile = Profile::load()?;
    let rid: RepoId = rid.parse()?;
    let urn = rid.to_string();
    let z = urn.trim_start_matches("rad:");
    let repo = profile.storage.repository(rid)?;
    let target = format!("refs/namespaces/{}/{reference}", profile.id());
    // No `+`, so the carrier's own patch history only ever advances
    let status = Command::new("git")
        .arg("--git-dir")
        .arg(repo.path())
        .args(["fetch", "--quiet", "--no-tags"])
        .arg(format!("{scratch}/{z}"))
        .arg(format!("{tip}:{target}"))
        // A report is a parentless commit, so a later one replaces it
        .status()?;
    if !status.success() {
        return Err("git fetch of the signed change failed".into());
    }
    repo.sign_refs(&profile.signer()?)?;
    let mut node = Node::new(profile.home.socket_from_env());
    node.announce_refs_for(rid, [*profile.id()])?;
    Ok(())
}

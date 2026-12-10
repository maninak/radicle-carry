//! Stands in for a Grove carrier in `tests/two_nodes.sh`: signs a patch Merge with the
//! profile's key and publishes it in another node's namespace, as Grove does on a phone.
//!
//! `carry_sim sign <rid> <patch> <revision> <commit> <scratch-storage>` runs as the signer
//! (`RAD_HOME` of the key holder) and prints the patch tip it wrote in the scratch storage.
//! `carry_sim comment <rid> <patch> <revision> <scratch-storage>` does the same for a comment by
//! the profile's key, which takes every tip the scratch storage holds as a parent.
//! `carry_sim revise <rid> <patch> <base> <head> <scratch-storage>` adds a revision by the
//! profile's key, whose head commit the scratch storage must hold.
//! `carry_sim publish <rid> <patch> <tip> <scratch-storage>` runs as the carrier, takes that
//! tip into the carrier's own namespace, signs its refs and announces them.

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
        ["publish", rid, patch, tip, scratch] => publish(rid, patch, tip, scratch),
        _ => Err("usage: carry_sim sign|comment|revise|publish ...".into()),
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
    }
    let tip = repo.backend.refname_to_id(&format!(
        "refs/namespaces/{}/refs/cobs/xyz.radicle.patch/{patch}",
        profile.id()
    ))?;
    println!("{tip}");
    Ok(())
}

fn publish(rid: &str, patch: &str, tip: &str, scratch: &str) -> Result<()> {
    let profile = Profile::load()?;
    let rid: RepoId = rid.parse()?;
    let urn = rid.to_string();
    let z = urn.trim_start_matches("rad:");
    let repo = profile.storage.repository(rid)?;
    let target = format!(
        "refs/namespaces/{}/refs/cobs/xyz.radicle.patch/{patch}",
        profile.id()
    );
    // No `+`, so the carrier's own patch history only ever moves forward
    let status = Command::new("git")
        .arg("--git-dir")
        .arg(repo.path())
        .args(["fetch", "--quiet", "--no-tags"])
        .arg(format!("{scratch}/{z}"))
        .arg(format!("{tip}:{target}"))
        .status()?;
    if !status.success() {
        return Err("git fetch of the signed change failed".into());
    }
    repo.sign_refs(&profile.signer()?)?;
    let mut node = Node::new(profile.home.socket_from_env());
    node.announce_refs_for(rid, [*profile.id()])?;
    Ok(())
}

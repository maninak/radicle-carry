//! Stands in for a Grove carrier in `tests/two_nodes.sh`: signs a patch Merge with the
//! profile's key and publishes it in another node's namespace, as Grove does on a phone.
//!
//! `carry_sim sign <rid> <patch> <revision> <commit> <scratch-storage>` runs as the signer
//! (`RAD_HOME` of the key holder) and prints the patch tip it wrote in the scratch storage.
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
        ["publish", rid, patch, tip, scratch] => publish(rid, patch, tip, scratch),
        _ => Err("usage: carry_sim sign|publish ...".into()),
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
    let profile = Profile::load()?;
    let rid: RepoId = rid.parse()?;
    let patch: PatchId = patch.parse()?;
    let revision = RevisionId::from(revision.parse::<Oid>()?);
    let commit: Oid = commit.parse()?;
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
    let _merged = handle.merge(revision, commit)?;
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

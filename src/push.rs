//! Pushing a carried merge with heartwood's own `git push rad`, and the checks after it.

use std::collections::HashSet;
use std::fs;
use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use radicle::Profile;
use radicle::crypto::PublicKey;
use radicle::git::Oid;
use radicle::git::fmt::Qualified;
use radicle::identity::RepoId;
use radicle::storage::git::Repository;
use radicle::storage::{ReadRepository as _, ReadStorage as _, RemoteRepository as _};

use crate::carried::{self, Carried};
use crate::config::Config;
use crate::copy::{self, Unchosen};
use crate::error::{Context as _, Error};
use crate::node;
use crate::rule::Objects as _;

/// What one push did, judged after it whatever git reported.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AfterPush {
    /// main advanced to the commit, signed, with a fresh Merge by the user of the revision.
    Pushed,
    /// main advanced to the commit and is signed, but the push wrote no Merge by the user.
    PushedWithoutMerge,
    /// main did not advance. `push_error` is git's error when the push failed.
    NotAdvanced { push_error: Option<String> },
    /// main moved somewhere other than the commit and is signed there.
    MovedElsewhere { to: Oid },
    /// main advanced unsigned and went back to its signed value.
    Restored { push_error: Option<String> },
    /// main moved unsigned and was left as is, for the reason given.
    LeftUnsigned { reason: &'static str },
}

/// What one push did, and what it published as yours that no live node of yours chose. Each
/// is its own result, so an error judging one still reports the other.
pub struct Pushed {
    pub after: Result<AfterPush, Error>,
    pub published: Result<Vec<Unchosen>, Error>,
}

/// The refs read before the push and compared after it.
struct Before {
    branch: Option<Oid>,
    /// What the user's signed refs say the branch is.
    signed: Option<Oid>,
    sigrefs: Option<Oid>,
    patch_changes: HashSet<Oid>,
    /// The user had no branch and the canonical head already held the commit, so the push's
    /// range is empty and it writes no Merge.
    is_held_by_canonical: bool,
}

/// What the user's signed refs say `branch` is. A namespace with no signed refs yet signs
/// nothing, and any other read failure is an error, because reading it as "nothing signed"
/// would have the restore delete the branch.
fn signed_tip(
    repo: &Repository,
    user: &PublicKey,
    branch: &Qualified,
    sigrefs: Option<Oid>,
) -> Result<Option<Oid>, Error> {
    match repo.remote(user) {
        Ok(remote) => Ok(remote.refs.get(branch)),
        Err(_) if sigrefs.is_none() => Ok(None),
        Err(err) => Err(err).context("reading the user's signed refs"),
    }
}

pub fn sigrefs_ref(user: &PublicKey) -> String {
    format!("refs/namespaces/{user}/refs/rad/sigrefs")
}

fn branch_ref(user: &PublicKey, branch: &Qualified) -> String {
    format!("refs/namespaces/{user}/{branch}")
}

/// git with the inherited environment minus every `GIT_*` variable, because one such as
/// `GIT_NAMESPACE` or `GIT_OBJECT_DIRECTORY` would point the write somewhere this code never
/// checks. Callers set the ones they mean.
pub fn git_from_env() -> Command {
    let mut command = Command::new("git");
    for (key, _) in std::env::vars_os() {
        // Windows takes a variable's name in any case
        if key
            .to_string_lossy()
            .to_ascii_uppercase()
            .starts_with("GIT_")
        {
            command.env_remove(key);
        }
    }
    command
}

/// The git setting that turns hooks off, for a git run in `git_dir`. Windows has no
/// `/dev/null`, so there it names a folder in this repo that nothing creates.
pub fn no_hooks(git_dir: &Path) -> String {
    if cfg!(windows) {
        format!("core.hooksPath={}", git_dir.join("no-hooks").display())
    } else {
        "core.hooksPath=/dev/null".to_owned()
    }
}

fn ref_oid(repo: &Repository, name: &str) -> Option<Oid> {
    repo.backend.refname_to_id(name).ok().map(Oid::from)
}

/// A bare repo of rad carry's own whose alternates point at the repo's storage, so `git push`
/// has every object without copying one.
pub fn scratch(
    carry_dir: &Path,
    rid: &RepoId,
    storage: &Path,
    branch: &str,
) -> Result<PathBuf, Error> {
    let urn = rid.to_string();
    let dir = carry_dir
        .join("scratch")
        .join(urn.trim_start_matches("rad:"));
    if !dir.join("HEAD").exists() {
        crate::config::make_dir(carry_dir).context("creating rad carry's folder")?;
        fs::create_dir_all(&dir).context("creating the scratch repo")?;
        let status = git_from_env()
            .args(["init", "--bare", "--quiet", "--initial-branch", branch])
            .arg(&dir)
            .status()
            .context("running git init")?;
        if !status.success() {
            return Err(Error::msg("creating the scratch repo", "git init failed"));
        }
    }
    let alternates = dir.join("objects").join("info").join("alternates");
    fs::create_dir_all(alternates.parent().unwrap_or(&dir)).context("creating objects/info")?;
    fs::write(
        &alternates,
        format!("{}\n", storage.join("objects").display()),
    )
    .context("writing the scratch repo's alternates")?;
    Ok(dir)
}

/// Whether the user's signed refs name the user's default branch where it is.
pub fn is_branch_signed(repo: &Repository, user: &PublicKey) -> Result<bool, Error> {
    let branch = repo
        .default_branch()
        .context("reading the default branch")?
        .to_owned();
    let tip = carried::branch_tip(repo, user, &branch)?;
    let sigrefs = ref_oid(repo, &sigrefs_ref(user));
    Ok(signed_tip(repo, user, &branch, sigrefs)? == tip)
}

/// Pushes `carried` to the user's default branch with `git push rad`, then checks what moved
/// and what heartwood's Merges published as yours. An error before the push means nothing
/// was pushed.
pub fn push(
    profile: &Profile,
    carry_dir: &Path,
    rid: RepoId,
    carried: &Carried,
    config: &Config,
    refusals: &node::Refusals,
) -> Result<Pushed, Error> {
    node::refuse_fork(profile, config, rid, refusals)?;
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
        .ok_or_else(|| Error::msg("reading the default branch", "not under refs/heads"))?
        .to_owned();
    let sigrefs = ref_oid(&repo, &sigrefs_ref(&user));
    // What the carried Merge saw counts as seen, because the push's own Merge takes the tips
    // as parents, and the carried Merge it then reaches is not one this push wrote
    let mut patch_changes = carried::reachable(
        &repo,
        ref_oid(&repo, &carried::patch_ref(&user, &carried.patch)),
    )?;
    patch_changes.extend(carried::reachable(&repo, Some(carried.entry))?);
    let branch_before = carried::branch_tip(&repo, &user, &branch)?;
    let is_held_by_canonical = match (branch_before, repo.canonical_head()) {
        (None, Ok((_, canonical))) => {
            carried::Objects(&repo).is_ancestor(&carried.commit, &canonical)?
        }
        _ => false,
    };
    let patch_tips = copy::own_patch_tips(&repo, &user)?;
    let before = Before {
        branch: branch_before,
        signed: signed_tip(&repo, &user, &branch, sigrefs)?,
        sigrefs,
        patch_changes,
        is_held_by_canonical,
    };
    let scratch = scratch(carry_dir, &rid, repo.path(), &short)?;
    let url = format!("{}/{user}", rid.to_string().replacen("rad:", "rad://", 1));
    // Hooks and push signing are off, because a global pre-push hook or a gpg prompt would
    // otherwise run unattended as the user
    let output = git_from_env()
        .args([
            "-c",
            &no_hooks(&scratch),
            "-c",
            "push.gpgSign=false",
            "push",
        ])
        .arg(&url)
        .arg(format!("{}:refs/heads/{short}", carried.commit))
        .env("GIT_DIR", &scratch)
        .current_dir(&scratch)
        .stdin(Stdio::null())
        .output()
        .context("running git push")?;
    let push_error = (!output.status.success()).then(|| {
        let stderr = String::from_utf8_lossy(&output.stderr);
        last_lines(&stderr, 6)
    });
    drop(repo);

    // Storage is opened again, so the reads see what the push wrote
    let repo = profile
        .storage
        .repository(rid)
        .context("opening the repo after the push");
    let (after, published) = match repo {
        Ok(repo) => (
            after_push(profile, &repo, user, &branch, carried, &before, push_error),
            copy::published(&repo, &user, config, &patch_tips),
        ),
        Err(err) => {
            let text = err.to_string();
            (
                Err(err),
                Err(Error::msg("reading what the push published", text)),
            )
        }
    };
    Ok(Pushed { after, published })
}

/// Judges what the push moved, from storage opened after it.
fn after_push(
    profile: &Profile,
    repo: &Repository,
    user: PublicKey,
    branch: &Qualified,
    carried: &Carried,
    before: &Before,
    push_error: Option<String>,
) -> Result<AfterPush, Error> {
    let after = carried::branch_tip(repo, &user, branch)?;
    if after == before.branch {
        return Ok(AfterPush::NotAdvanced { push_error });
    }
    let signed = signed_tip(repo, &user, branch, before.sigrefs)?;
    let Some(moved) = after else {
        // The branch vanished, which a push never does, so it is left for the user
        return Err(Error::msg(
            "checking the push",
            "the user's branch disappeared",
        ));
    };
    if signed != Some(moved) {
        return settle_unsigned(
            repo.path(),
            &Refs {
                sigrefs: sigrefs_ref(&user),
                branch: branch_ref(&user, branch),
            },
            before,
            Moved {
                to: moved,
                commit: carried.commit,
                push_error,
            },
            || node::running(profile).is_some(),
        );
    }
    if moved != carried.commit {
        return Ok(AfterPush::MovedElsewhere { to: moved });
    }
    let wrote_merge = carried::wrote_merge(
        repo,
        &user,
        &carried.patch,
        &carried.revision,
        &before.patch_changes,
    )?;
    Ok(signed_push(wrote_merge, before))
}

/// Names a push that advanced main to the commit, signed.
fn signed_push(wrote_merge: bool, before: &Before) -> AfterPush {
    // A push onto a canonical head that already holds the commit has an empty range, so it
    // writes no Merge, and the carrier's own Merge counts once main holds the commit
    if wrote_merge || before.is_held_by_canonical {
        AfterPush::Pushed
    } else {
        AfterPush::PushedWithoutMerge
    }
}

/// The user's refs read and restored after a push, by full name.
struct Refs {
    sigrefs: String,
    branch: String,
}

/// Where an unsigned push left main, and the commit it was asked to advance main to.
struct Moved {
    to: Oid,
    commit: Oid,
    push_error: Option<String>,
}

/// Decides what to do with a main the push moved without signing it, and does it.
fn settle_unsigned(
    git_dir: &Path,
    refs: &Refs,
    before: &Before,
    moved: Moved,
    is_node_running: impl FnOnce() -> bool,
) -> Result<AfterPush, Error> {
    // Only an advance this push made, from a main that was signed, is put back. Anything else
    // may be the user's own push that has not signed yet, or a move already unsigned before
    // this push, and putting it back would throw that away.
    if moved.to != moved.commit || before.branch != before.signed {
        return Ok(AfterPush::LeftUnsigned {
            reason: "not by this push alone from a signed value",
        });
    }
    if !is_node_running() {
        return Ok(AfterPush::LeftUnsigned {
            reason: "the node stopped before it could go back",
        });
    }
    let restore = restore_unsigned(
        git_dir,
        &refs.sigrefs,
        before.sigrefs,
        &refs.branch,
        moved.to,
        before.signed,
    )?;
    Ok(match restore {
        Restore::Restored => AfterPush::Restored {
            push_error: moved.push_error,
        },
        Restore::SigrefsMoved => AfterPush::LeftUnsigned {
            reason: "something else signed since",
        },
    })
}

fn last_lines(text: &str, count: usize) -> String {
    let lines: Vec<&str> = text
        .lines()
        .filter(|line| !line.trim().is_empty())
        .collect();
    lines[lines.len().saturating_sub(count)..].join("\n")
}

/// What became of a main that advanced without being signed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Restore {
    Restored,
    /// `rad/sigrefs` is no longer what it was before the push, so main was left as is.
    SigrefsMoved,
}

const ZERO: &str = "0000000000000000000000000000000000000000";

/// Puts `branch` back from `advanced` to its `signed` value (deleting it when nothing signed it)
/// in one ref transaction that first verifies `sigrefs` still holds `sigrefs_before`, because
/// a write that signed the advanced branch meanwhile would be left naming a branch that is gone.
pub fn restore_unsigned(
    git_dir: &Path,
    sigrefs: &str,
    sigrefs_before: Option<Oid>,
    branch: &str,
    advanced: Oid,
    signed: Option<Oid>,
) -> Result<Restore, Error> {
    let expected = sigrefs_before.map_or(ZERO.to_owned(), |oid| oid.to_string());
    let update = match signed {
        Some(signed) => format!("update {branch} {signed} {advanced}\n"),
        None => format!("delete {branch} {advanced}\n"),
    };
    let script = format!("start\nverify {sigrefs} {expected}\n{update}prepare\ncommit\n");
    // Hooks are off, as for the push, because a reference-transaction hook would run here too
    let mut child = git_from_env()
        .args(["-c", &no_hooks(git_dir), "update-ref", "--stdin"])
        .env("GIT_DIR", git_dir)
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .context("running git update-ref")?;
    child
        .stdin
        .take()
        .ok_or_else(|| {
            Error::msg(
                "restoring the default branch",
                "no stdin for git update-ref",
            )
        })?
        .write_all(script.as_bytes())
        .context("writing the ref transaction")?;
    let output = child
        .wait_with_output()
        .context("waiting for git update-ref")?;
    if output.status.success() {
        return Ok(Restore::Restored);
    }
    let read = git_from_env()
        .args(["rev-parse", "--verify", "--quiet", sigrefs])
        .env("GIT_DIR", git_dir)
        .output()
        .context("reading rad/sigrefs")?;
    // `--verify --quiet` fails silently only for a missing ref, so a failure with sigrefs read
    // before is a failed read, not a move
    if !read.status.success() && sigrefs_before.is_some() {
        return Err(Error::msg(
            "restoring the default branch",
            format!(
                "the transaction failed ({}) and rad/sigrefs could not be read again",
                String::from_utf8_lossy(&output.stderr).trim()
            ),
        ));
    }
    let now = String::from_utf8_lossy(&read.stdout).trim().to_owned();
    let before = sigrefs_before
        .map(|oid| oid.to_string())
        .unwrap_or_default();
    if now != before {
        return Ok(Restore::SigrefsMoved);
    }
    Err(Error::msg(
        "restoring the default branch",
        String::from_utf8_lossy(&output.stderr).trim().to_owned(),
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    const SIGREFS: &str = "refs/namespaces/u/refs/rad/sigrefs";
    const MAIN: &str = "refs/namespaces/u/refs/heads/main";

    /// Runs git in `dir` with no user or system config, so the test sees only its own repo.
    fn git(dir: &Path, args: &[&str]) -> String {
        let output = Command::new("git")
            .args(args)
            .env("GIT_DIR", dir)
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_AUTHOR_NAME", "t")
            .env("GIT_AUTHOR_EMAIL", "t@t")
            .env("GIT_COMMITTER_NAME", "t")
            .env("GIT_COMMITTER_EMAIL", "t@t")
            .output()
            .expect("git runs");
        assert!(output.status.success(), "git {args:?}: {output:?}");
        String::from_utf8_lossy(&output.stdout).trim().to_owned()
    }

    /// A bare repo with main advanced from a signed commit to an unsigned one, and sigrefs set.
    fn repo() -> (tempfile::TempDir, Oid, Oid, Oid) {
        let scratch = tempfile::tempdir().expect("a temp dir");
        let dir = scratch.path();
        git(
            dir,
            &["init", "--bare", "--quiet", "--initial-branch", "main"],
        );
        let tree = "4b825dc642cb6eb9a060e54bf8d69288fbee4904";
        let signed = git(dir, &["commit-tree", tree, "-m", "signed"]);
        let advanced = git(dir, &["commit-tree", tree, "-p", &signed, "-m", "advanced"]);
        let sigrefs = git(dir, &["commit-tree", tree, "-m", "sigrefs"]);
        git(dir, &["update-ref", MAIN, &advanced]);
        git(dir, &["update-ref", SIGREFS, &sigrefs]);
        let oid = |hex: &str| hex.parse::<Oid>().expect("an oid");
        (scratch, oid(&signed), oid(&advanced), oid(&sigrefs))
    }

    fn refs() -> Refs {
        Refs {
            sigrefs: SIGREFS.to_owned(),
            branch: MAIN.to_owned(),
        }
    }

    /// What was read before a push that advanced main from `branch`, signed as `signed`.
    fn before(branch: Oid, signed: Oid, sigrefs: Oid) -> Before {
        Before {
            branch: Some(branch),
            signed: Some(signed),
            sigrefs: Some(sigrefs),
            patch_changes: HashSet::new(),
            is_held_by_canonical: false,
        }
    }

    #[test]
    fn a_push_onto_a_canonical_head_holding_the_commit_counts_the_carrier_merge() {
        let (_dir, signed, _advanced, sigrefs) = repo();
        let no_branch = Before {
            branch: None,
            signed: None,
            sigrefs: Some(sigrefs),
            patch_changes: HashSet::new(),
            is_held_by_canonical: true,
        };
        // A branch the push advanced but wrote no Merge on stays a problem
        assert_eq!(
            [
                signed_push(false, &no_branch),
                signed_push(false, &before(signed, signed, sigrefs)),
            ],
            [AfterPush::Pushed, AfterPush::PushedWithoutMerge]
        );
    }

    #[test]
    fn a_main_this_push_alone_advanced_unsigned_goes_back_to_its_signed_value() {
        let (dir, signed, advanced, sigrefs) = repo();
        let outcome = settle_unsigned(
            dir.path(),
            &refs(),
            &before(signed, signed, sigrefs),
            Moved {
                to: advanced,
                commit: advanced,
                push_error: None,
            },
            || true,
        )
        .expect("the restore runs");
        assert_eq!(outcome, AfterPush::Restored { push_error: None });
        assert_eq!(git(dir.path(), &["rev-parse", MAIN]), signed.to_string());
    }

    #[test]
    fn a_main_this_push_did_not_alone_advance_from_signed_or_with_the_node_stopped_is_left_as_is() {
        for case in [
            "main was unsigned before",
            "moved elsewhere",
            "the node stopped",
        ] {
            let (dir, signed, advanced, sigrefs) = repo();
            // The sigrefs commit stands in for any commit other than the two
            let (branch, commit, is_running) = match case {
                "main was unsigned before" => (sigrefs, advanced, true),
                "moved elsewhere" => (signed, sigrefs, true),
                _ => (signed, advanced, false),
            };
            let outcome = settle_unsigned(
                dir.path(),
                &refs(),
                &before(branch, signed, sigrefs),
                Moved {
                    to: advanced,
                    commit,
                    push_error: None,
                },
                || is_running,
            )
            .expect("the decision runs");
            assert!(
                matches!(outcome, AfterPush::LeftUnsigned { .. }),
                "{case}: {outcome:?}"
            );
            assert_eq!(
                git(dir.path(), &["rev-parse", MAIN]),
                advanced.to_string(),
                "{case}"
            );
        }
    }

    #[test]
    fn an_unsigned_main_is_left_as_is_once_sigrefs_moved_since_the_read() {
        let (dir, signed, advanced, sigrefs) = repo();
        let tree = "4b825dc642cb6eb9a060e54bf8d69288fbee4904";
        let resigned = git(
            dir.path(),
            &["commit-tree", tree, "-p", &sigrefs.to_string(), "-m", "x"],
        );
        git(dir.path(), &["update-ref", SIGREFS, &resigned]);
        let restore = restore_unsigned(
            dir.path(),
            SIGREFS,
            Some(sigrefs),
            MAIN,
            advanced,
            Some(signed),
        )
        .expect("the restore runs");
        assert_eq!(restore, Restore::SigrefsMoved);
        assert_eq!(git(dir.path(), &["rev-parse", MAIN]), advanced.to_string());
    }
}

# Security

## Reporting a vulnerability

Email **security@radicle.tools**. Please do not open a public issue for anything that would let someone else move a branch of yours.

<!-- Add a GitHub private security advisory link here when the repository exists. -->

Expect an acknowledgement within 72 hours and an assessment within a week. If a fix is warranted it ships as a patch release with an advisory naming you, unless you would rather not be named.

## How to audit this

This program runs unattended on the computer that holds your Radicle key, and it writes to your default branch with that key. It loads the key only to check it can sign, and heartwood's own `git push rad` does the signing. What can go wrong is that it pushes a merge you did not mean to push, or pushes one while you believe it is off.

| Read this | To satisfy yourself that |
|---|---|
| `src/config.rs` | The list of carriers lives in one file under the Radicle home, is read afresh on every pass, and is written atomically through a rename. The list decides where `rad carry` looks, not who may sign. Every patch change takes all the tips its writer saw as parents, so a Merge signed with your key on a device you never listed is pushed once a listed carrier writes anything on that patch after it. Blocking that path would also block a listed carrier's own Merges, which follow other changes in the same way. The barrier is your key's unlock, which every device that signs a Merge holds. `forget` removes a carrier and records it, so a Merge a forgotten carrier's refs hold is not found through a listed carrier's later change either. That exclusion reads the forgotten carrier's refs as they are now, so a holder of its unlock who rewinds them, or copies the Merge into another namespace first, gets past it. |
| `src/rule.rs` | The rule is one pure function with no input from the environment, so the cases its tests run are the whole of it. A merge is pushed only as a fast-forward of the exact revision shown, only if that is the newest revision by the patch's author or by you, and only when a listed carrier holds it. Anything else waits or is refused with a reason. `tests/fixtures/carrier-merge-cases.vendored` is a copy of the case list the Grove side tests against. A test holds the copy to the sha256 in its own header, which catches a hand edit and nothing more. `just cases-drift <grove checkout>` compares it with the list Grove has committed, and is the check that the two still agree. |
| `src/carried.rs` | A merge is found by reading storage and nothing else, through the namespaces of listed carriers, which reach a Merge another node published once they write after it (the `src/config.rs` row). A Merge only unlisted namespaces reach is read for `rad carry status` and never pushed. What is read is treated as hostile input. The commit and the revision come out of a peer's signed refs and are checked against the rule. |
| `src/push.rs` | A merge is written only by heartwood's own `git push rad <commit>:refs/heads/<default>` from a scratch repository whose alternates point at storage, so heartwood's code writes the canonical refs, a Merge on each patch whose revision head the push brings into your branch, and the signed refs, and this program does not reimplement any of it. After the push it checks that the signed refs name the new commit, and if the branch moved without being signed it puts it back to its signed value, or deletes it when nothing signed it, in one `git update-ref` transaction. It does that only when this push alone moved it from a signed value, the node still runs, and the signed refs are still the ones it read first. Hooks are off for the push. |
| `src/node.rs` | Nothing is written unless the node answers on its control socket, a repository is pushed to only when the node seeds it with scope `all`, the repository is fetched fresh before the rule is judged, and the seeding policy is read and never written. |
| `src/service.rs` | The unit it installs is the one in `packaging/systemd/rad-carry.service`, runs in your user session and not at boot, and `systemctl --user stop rad-carry` or `rad carry service uninstall` stops it. A unit lingering after a reboot would have no agent holding your key. The NixOS module (`nix/module.nix`) is the one exception. It sets up a system service that starts with the node at boot and signs with the key and passphrase credentials `services.radicle` gives the node. The passphrase sits in that service's environment, where root and the `radicle` user's processes can read it. `sudo systemctl stop rad-carry` stops it only until the node next starts, so to turn it off set `services.radicle.carry.enable = false` and rebuild. To forget a lost carrier there, follow `docs/nixos.md`. |
| `src/run.rs` | A merge is judged again on every event that changed a ref it depends on and on a backoff of 30 s, 1, 2, 4, 8 min, then every 15 min, never more often, and each pass asks the node whether it is running before anything is fetched or written. A main that holds the commit while your signed refs do not is reported as an error, never settled as pushed. |
| `src/state.rs` | `status` and `log` say what was pushed, what is waiting and why, and what failed, so a push nobody watched can be found afterwards. |
| `src/main.rs` | The command line does what its help says: `add` and `forget` are the only commands that change the list, and `run` is the only one that pushes anything. |

Five invariants those files exist to hold:

- A merge is pushed only if the rule says so on a view fetched after the merge was seen. A failed fetch waits and retries, and never pushes on a stale view.
- It never pushes while the node is stopped. Stopping the node or `systemctl --user stop rad-carry` stops it from writing as you. Under the NixOS module `sudo systemctl stop rad-carry` lasts only until the node next starts, so turn it off with `services.radicle.carry.enable = false` and a rebuild.
- It changes no heartwood configuration and no seeding policy. The only policy it changes is the follow `add` makes and the unfollow `forget` makes, through the node's control socket, which keeps them in the node's own policy database. It writes nothing in storage beyond what `git push rad` writes (your branch, your signed refs, a Merge on each patch whose revision head the push brings into your branch, and the canonical refs heartwood updates from them), and putting your branch back when that push moved it unsigned (the `src/push.rs` row). Before each push it asks the node to fetch the repository, as `rad sync --fetch` does, and the node writes what that fetch brings.
- A passphrase is never in `argv` and never in a log. The key is read the way the Radicle CLI reads it, from `RAD_PASSPHRASE` or the ssh agent.
- `unsafe` is forbidden crate-wide, `unwrap` is a denied lint, and CI fails on either. No telemetry, no update check, no upload.

Two checks to run:

```sh
just repro                              # build it twice, get one binary
./packaging/release/verify.sh <dir>     # what you downloaded is what was signed
```

Run the second one from a clone, not from the copy beside the download, because it trusts the `allowed_signers` next to itself.

## What it does not protect against

- **A machine that is already compromised.** If something can read your Radicle key, it does not need this program.
- **A stolen carrier node that passes its own check.** A carrier you listed can ask for a merge of any commit that is a fast-forward of your default branch. That includes code someone else wrote, signed as you, so `forget` a carrier the moment its node is lost.
- **A peer's patch that names a commit it did not write.** heartwood's own push closes every open patch whose revision head is in the pushed range, whoever made the revision. That is heartwood's behaviour, and this program does not guard against it.
- **The promise itself.** What the README says about pushing a merge is a description of behaviour under the licence's as-is terms, and is not a guarantee.

## Supported versions

The newest release. Older ones get fixes only if a report explains why the newest cannot be adopted. Each release is pinned to one Radicle release, and a Radicle release that changes what a push does needs a release of this program.

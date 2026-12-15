# Security

## Reporting a vulnerability

Email **security@radicle.tools**, or open a [private security advisory](https://github.com/maninak/rad-carry/security/advisories/new) on GitHub. Please do not open a public issue for anything that would let someone else move a branch of yours.

Expect an acknowledgement within 72 hours and an assessment within a week. If a fix is warranted it ships as a patch release with an advisory naming you, unless you would rather not be named.

## How to audit this

This program runs unattended on the computer that holds your Radicle key, and it writes to your default branch with that key. It loads the key only to check it can sign, and heartwood's own `git push rad` does the signing. What can go wrong is that it pushes a merge you did not mean to push, or pushes one while you believe it is off.

| Read this | To satisfy yourself that |
|---|---|
| `src/config.rs` | Your nodes' standing (added, paused, removed, reported) is read afresh on every pass and written atomically under `carry/lock`, which a push holds from its last read of standing until it is done, so a stop typed at a given moment is seen by every push that starts after it. A version 1 config reads as version 2 with nothing paused or reported. A newer version, or a set-aside Merge that does not parse, fails the read, and nothing is pushed. |
| `src/stamp.rs` | A change counts as made by a node only when its `node` blob is a version 1 stamp in the one canonical spelling and that node's key signs, under strict Ed25519, the repository, the object, the manifest and the actions in order, so a stamp copied onto another change does not verify. A newer version waits, and anything else counts as no stamp and is logged. `tests/fixtures/node-stamp-vectors.vendored` is Grove's vector list. |
| `src/hold.rs` | A stop ref counts only when its commit has no parent, carries exactly one SSH signature, by your key, over its tree, and that tree holds nothing but the one regular blob the ref names, so no COB change you signed can stand in for one. An object storage cannot read makes the repository unread. One naming your own key is ignored and raised as an alarm. A body this build cannot read still pauses the node the ref name gives, and nothing read from the network lifts a pause. The writer of the final report is checked to write, byte for byte, the request commit in Grove's vectors (`tests/fixtures/stop-request-vectors.vendored`), and differs from it only in its message. |
| `src/rule.rs` | The rule is one pure function with no input from the environment, so the cases its tests run are the whole of it. A merge is pushed only as a fast-forward of the exact revision shown, only if that is the newest revision by the patch's author or by you that counts (one of yours stamped by a node that is not added does not, an unstamped one does), only when its change carries the stamp of a node you added that is not paused, and, for code that needs a second node, only once two of your nodes merged it or a day has passed. Anything else waits or is refused with a reason. The case list, `tests/fixtures/carrier-merge-cases.vendored`, is a copy of Grove's. A test catches a hand edit only. `just cases-drift <grove checkout>` checks it is still Grove's. Grove's source is not public yet, so only the maintainer can run `just cases-drift`, and until then the vendored file is the list the rule here is held to. |
| `src/carried.rs` | A merge is found by reading storage and nothing else: every Merge your key signed, from every tip of every namespace, judged by the stamp of the change that holds it, so where a Merge is found decides nothing. Merges that `add` set aside are never pushed and count toward no second node. What is read is treated as hostile input. The commit and the revision come out of a peer's signed refs and are checked against the rule. |
| `src/push.rs` | A merge is written only by heartwood's own `git push rad` from a scratch repository with hooks off. After the push it checks the signed refs name the new commit. If the push moved the branch unsigned, it puts it back to its signed value, or deletes it when nothing signed it, in one `git update-ref` transaction, and only when this push alone moved it, the node still runs and the signed refs are unchanged. |
| `src/node.rs` | Nothing is written unless the node answers on its control socket, a repository is pushed to only when the node seeds it with scope `all`, the repository is fetched fresh before the rule is judged, and the seeding policy is read and never written. |
| `src/service.rs` | The unit it installs is the one in `packaging/systemd/rad-carry.service`, runs in your user session and not at boot, and `systemctl --user stop rad-carry` or `rad carry service uninstall` stops it. A unit lingering after a reboot would have no agent holding your key. The NixOS module (`nix/module.nix`) is the one exception. It starts with the node at boot and signs with the key and passphrase credentials `services.radicle` gives the node. The passphrase sits in that service's environment, where root and the `radicle` user's processes can read it. |
| `src/run.rs` | Nothing is pushed in any repository until every watched repository was fetched and its stop refs read, and what `rm` and `report` queued has been tried, after every start, every return of the node and every break in its event stream. A sweep counts only when it started while rad carry was subscribed to the node's events. Whatever the events said, each push reads every repository's stop refs from storage under `carry/lock` right before it writes, and storage it cannot list or a repository it cannot read stops the push, so a stop request the node holds is never missed. A repository that cannot be fetched or read, or that cannot be told seeded and yours or not, keeps every push waiting. The one exception is a watched repository no seed of which is known and whose storage holds no namespace but yours, as for one `rad init` made and never published, which is read without a fetch, since no request can have reached it. A merge is judged again on every event that changed a ref it depends on and on a backoff of 30 s, 1, 2, 4, 8 min, then every 15 min, never more often, and each pass asks the node whether it is running before anything is fetched or written. A default branch that holds the commit while your signed refs do not is reported as an error, never settled as pushed. |
| `src/state.rs` | `status` and `log` say what was pushed, what is waiting and why, and what failed, so a push nobody watched can be found afterwards. |
| `src/main.rs` | The command line does what its help says: `add`, `rm` and `report` are the only commands that change standing, `report` asks you to type the node's name and cannot be undone, `add` refuses a reported node and sets aside every Merge a paused or removed node had stamped on an open patch, after fetching every repository it watches, and `run` is the only one that pushes anything. `rm`, `report`, `list` and `status` load no profile and no key. |

Invariants:

1. A merge is pushed only if the rule says so on a view fetched after the merge was seen. A failed fetch waits and retries, and never pushes on a stale view.
2. It never pushes while the node is stopped. Stopping the node or `systemctl --user stop rad-carry` stops it from writing as you. Under the NixOS module `sudo systemctl stop rad-carry` lasts only until the node next starts, so turn it off with `services.radicle.carry.enable = false` and a rebuild.
3. It changes no heartwood configuration and no seeding policy. The only policies it changes are the follow `add` makes, the unfollow `rm` makes and the block `report` makes, through the node's control socket. It writes in storage only what `git push rad` writes, the put-back above, and the final report under `refs/carry/hold/` in your namespace, published with a `git push` to the `rad` remote. Before each push it asks the node to fetch, and the node writes what that brings.
4. A passphrase is never in `argv` and never in a log. The key is read the way the Radicle CLI reads it, from `RAD_PASSPHRASE` or the ssh agent.
5. `unsafe` is forbidden crate-wide, `unwrap` is a denied lint, and CI fails on either. No telemetry, no update check, no upload.

Two checks to run:

```sh
just repro                              # build it twice, get one binary
./packaging/release/verify.sh <dir>     # what you downloaded is what was signed
```

Run the second one from a clone, not from the copy beside the download, because it trusts the `allowed_signers` next to itself.

## What it does not protect against

- **A machine that is already compromised.** If something can read your Radicle key, it does not need this program.
- **A stolen carrier node before you report it.** A carrier you added can ask for a merge of any commit that is a fast-forward of your default branch, including code someone else wrote, signed as you. Code written on that node itself, or by someone with no merged patch here, waits a day, so `rad carry report` a lost carrier the moment you know. A merge of code from a known author pushes at once. Under the NixOS module, `sudo rad-carry-system report` works whether or not the service runs.
- **A stop request from a stolen node.** Any node holding your key's unlock can pause another of your nodes. A pause only holds merges back, `rad carry add` lifts it, and once you report the stolen node its requests pause nothing.
- **A stolen writing node.** This program's key is your own key, so a thief holding this computer, its unlocked key or the service's passphrase can publish a final report about your carrier and push what it likes. Moving to a new key is the way out.
- **A forged revision you then write on at this computer.** An unstamped revision of yours waits a day only while it is outside your own history of the patch. A `rad patch comment` or review you write on that patch here takes it into that history, and a stolen node's merge of it is then pushed at once. Report a lost node before you write on patches it touched.
- **What stock Radicle shows.** Stamps and stop refs are invisible to stock `rad` commands, which go on showing every change a reported node signed as yours until you take it back.
- **A peer's patch that names a commit it did not write.** heartwood's own push closes every open patch whose revision head is in the pushed range, whoever made the revision. That is heartwood's behaviour, and this program does not guard against it.

## Supported versions

The newest release. Older ones get fixes only if a report explains why the newest cannot be adopted. Each release is pinned to one Radicle release, and a Radicle release that changes what a push does needs a release of this program.

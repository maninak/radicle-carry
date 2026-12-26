# Security

## Reporting a vulnerability

Email **security@radicle.tools**, or open a [private security advisory](https://github.com/maninak/radicle-carry/security/advisories/new) on GitHub. Please do not open a public issue for anything that would let someone else change a branch of yours or publish a change as you.

Expect an acknowledgement within 72 hours and an assessment within a week. If a fix is warranted it ships as a patch release with an advisory naming you, unless you would rather not be named.

## How to audit this

`rad carry` runs unattended beside the Radicle CLI's node and writes to your default branch with your Radicle CLI's private key. heartwood's own `git push rad` signs every push and copy. `rad carry` itself signs only the final reports of `rad carry report`.

What can go wrong is that it pushes a merge you did not mean to push, copies into your namespace a change made by a node you no longer trust, or does either while you believe it is off.

A Merge, capitalised, is the action heartwood records on a patch when it is merged.

| Read this | To satisfy yourself that |
|---|---|
| `src/config.rs` | Your nodes' standing (added, paused, removed, reported) is read afresh on every pass and written atomically under `carry/lock`. A push holds that lock from its last read of standing until it is done, so every push that starts after `rm` or `report` sees it. A newer config version, or a set-aside Merge that does not parse, stops every push. |
| `src/stamp.rs` | A change counts as made by a node only when that node's private key signed, under strict Ed25519 and in the one canonical spelling, the repository, the object, the manifest and the actions in order. The stamp does not cover the change's parents (see [A change committed again](#what-it-does-not-protect-against)). A newer stamp version waits, and anything else counts as no stamp. |
| `src/report.rs` | A report counts only when its commit has no parent and exactly one SSH signature, made with your Radicle CLI's private key, over a tree that contains only the one blob its ref names, so no other change you signed can stand in for one. One with a malformed commit or tree is ignored and logged, since a stranger can write one, and so is one whose tree or blob is missing here. One whose body cannot be read still pauses the node, and one whose commit cannot be read stops every push. One naming the Radicle CLI's own node is ignored and raised as an alarm. Nothing read from the network lifts a pause. |
| `src/rule.rs` | [The merge rule](#the-merge-rule-in-full) is one pure function with no input from the environment, so the cases its tests run are the whole of it. The case list is a copy of Grove's, whose source is not public yet. |
| `src/carried.rs` | A merge is found by reading storage only: every Merge signed with your Radicle CLI's private key, in every namespace, judged by the stamp of the change that contains it, so where a Merge is found decides nothing. A Merge that `add` set aside is never pushed and counts toward no second node. |
| `src/copy.rs` | A change to an issue or patch is copied only when it, and every change of yours your history lacks that would come with it, carries the stamp of an added, unpaused node, and only from that node's own namespace, which only it can write. The copy has no `+`, so git refuses anything but a fast-forward. [Below](#when-rad-carry-does-not-copy-a-change) is what stays out. |
| `src/push.rs` | A merge is written only by `git push rad`, from a scratch repository with hooks off. Right before it, under `carry/lock`, `merge_would_publish` in `src/copy.rs` applies rule 7 below. After it, `published` checks every patch the push changed, and shows what slipped in as `✗` in `rad carry status` until you run `rad carry status --clear`. If the push advanced the branch without a signature, the branch is put back, unless the node stopped or something else changed the branch or your signed refs. |
| `src/node.rs` | Nothing is written unless the node answers on its control socket and seeds the repository, with scope `all` for a merge, which also needs a fresh fetch. Each push, copy and report first waits until your seeds show no newer work of yours (see [A restored home that is behind](#what-it-does-not-protect-against)). |
| `src/probe.rs` | The second node that asks your seeds runs with a throwaway key, no address to listen on and no peer but the seed it asks. It is given no private key of yours, writes only in `carry/ask`, and starts only for a repository whose identity on this computer is public. After a restore that identity can be out of date, for one made private since. |
| `src/service.rs` | The installed unit is `packaging/systemd/rad-carry.service`. It runs in your user session, and `systemctl --user stop rad-carry` or `rad carry service uninstall` stops it. The NixOS module (`nix/module.nix`) starts at boot instead and signs with the credentials `services.radicle` gives the node. The passphrase sits in that service's environment, where root and the `radicle` user's processes can read it. |
| `src/run.rs` | After every start, every return of the node and every break in its event stream, nothing is pushed until every watched repository was fetched and its reports read. Every report is read again from storage right before each push and copy. A repository that cannot be fetched or read keeps every push waiting. The one exception is a repository no seed keeps and no other node wrote to, which is read without a fetch while no carrier is added. |
| `src/state.rs` | `status` and `log` say what was pushed, what is waiting and why, and what failed, so a push nobody watched can be found afterwards. `status.json` also has when each wait for a second node began, and the authors who no longer wait. Without it, those waits start over. |
| `src/main.rs` | Only `add`, `rm` and `report` change a node's standing, apart from the reports `run` reads, and only `run` pushes a merge or a copy. `report` cannot be undone and asks you to type the node's name. `add` refuses a reported node. For a paused or removed one it sets aside every Merge that node stamped whose commit your default branch lacks, and it refuses until every repository was fetched, as one may have a merge not seen yet. |

Invariants:

1. A merge is pushed only if the rule says so on a view fetched after the merge was seen. A failed fetch waits and retries.
2. It never pushes while the Radicle CLI's node is stopped.
3. It changes no heartwood configuration and no seeding policy. The only policies it changes are the follow `add` makes, the unfollow `rm` makes and the block `report` makes.
4. In storage it writes only what `git push rad` writes, a branch it puts back, and the final report under `refs/carry/reports/` in your namespace.
5. A passphrase is never in `argv` and never in a log. Your Radicle CLI's private key is read as `rad` reads it, from `RAD_PASSPHRASE` or the ssh agent.
6. `unsafe` is forbidden crate-wide, `unwrap` is a denied lint, and CI fails on either. No telemetry, no update check, no upload.

Two checks to run:

```sh
just repro                              # build the release binary twice and check both have the same hash (needs cross 0.2.5 and docker)
./packaging/release/verify.sh <dir>     # what you downloaded is what was signed
```

Run the second one from a clone, not from the copy beside the download, because it trusts the `allowed_signers` next to itself.

## The merge rule in full

`rad carry` pushes a merge only when all of these pass:

1. The merge was signed with your Radicle CLI's private key and carries the stamp of a node you added (a stamp is that node's own signature on the change). One from a paused or never added node waits until you add it. One from a node you removed or reported is refused.
2. The patch is open or a draft, and targets the default branch. If it is marked as merged, but fewer delegates than the threshold merged the same revision at its head and the default branch doesn't have the commit the merge names, the merge is refused and marked `!` in `rad carry status`. If the Radicle library leaves out a change that could be a newer revision or have closed the patch, the merge waits.
3. The merged revision is the newest one by the patch's author or by you. A revision of yours stamped by a node counts only while that node is added. One without a readable stamp counts, since the Radicle CLI does not stamp. So does one stamped with your own Node ID, as Grove does while it is your writing node. So anyone with your Radicle CLI's private key, a lost node included, can get your merge refused by pushing a newer revision. If that node is lost, report it before you merge again. Merging from the Radicle CLI instead would publish every revision on that patch as yours.
4. The merge names that revision's head, and your identity is allowed to advance the default branch.
5. Your default branch is an ancestor of that commit, so the push is a fast-forward.
6. Code that needs a second node waits until you also merge it from another node of yours, or for a day, whichever is shorter. The day starts once nothing else on this computer keeps the merge waiting, keeps running if something does later, and starts again if the merge is refused meanwhile. Such code is a revision of yours pushed from the node that merged it, one of yours with no node stamp, or stamped with your own Node ID, that your own history of the patch lacks, or a revision by an author who is not a delegate and whose code `rad carry` has not yet pushed in this repository after such a wait.
7. No patch this push touches, in any state, has a change the push would publish as yours that `rad carry` cannot vouch for: one signed by a node you reported, paused, removed or never added, one with no stamp or an unreadable stamp, or one this computer cannot read or verify. heartwood's push makes every node's changes on such a patch part of your history, so the merge waits and `rad carry status` names the patch and the change.

## When `rad carry` does not copy a change

Nothing a reported or never added node signed is copied, nor what a paused or removed node signed while it stays so. A node is paused when another node of yours reports it, until you add it again or report it here yourself (see [If a device is lost or stolen](README.md#if-a-device-is-lost-or-stolen)).

A patch change that contains a merge waits until `rad carry` pushes that merge. If the merge was refused, or `add` set it aside, nothing later on that patch is copied until `rad carry` pushes a later merge of it. A change a carrier makes to a patch after merging it, before it has fetched the pushed merge, will be copied only with that node's next change to the patch.

None of these is copied, nor is any later change that builds on one:

- A node's redaction or edit of a title, comment, revision or review of yours that another node wrote.
- A repeat of a change of yours, such as a reaction added, taken back and added again from one node.
- A change of yours with no stamp, or stamped with your own Node ID, that your history lacks, such as one a carrier wrote before it stamped.
- A change this computer cannot read, or one that belongs to another kind of object.

Diverged histories are not copied until a carrier that has fetched every side changes the issue or patch (see [Comments, reviews and issues](README.md#comments-reviews-and-issues)).

`rad carry status` marks each of these `!`, except a change with no stamp or with your own Node ID, one it cannot read or one of another kind, which only `rad carry log` names. Your next change to that issue or patch from the Radicle CLI would publish all of it as yours, even after you report the node. A merge pushed on that patch would also publish an added node's redaction or edit, and a repeat of its changes by anyone.

## What it does not protect against

- **A machine that is already compromised.** If something can read your Radicle CLI's private key, it does not need this program.
- **A stolen carrier node before you report it.** It can ask for a merge of any commit that is a fast-forward of your default branch, including code someone else wrote, signed as you. Code by another delegate, or by an author whose code `rad carry` pushed in that repository before, doesn't wait for a second node. Code written on that node itself, or by any other author, waits a day. What the node writes on issues and patches is copied at once, except its edits and redactions of your own work that another node wrote. It can also merge a revision of its own whose code your branch already has. The patch then reads as merged, and a merge of yours that still waits there is not pushed. `rad carry status` says that your branch does not have its commit. So run `rad carry report` the moment you know, or `sudo rad-carry-system report` under the NixOS module.
- **Two stolen nodes.** Two carriers you added that both merge a revision are the second node the rule asks for, so two stolen together push at once.
- **A report from a stolen node.** Any node that can unlock your Radicle CLI's private key can pause another of your nodes, and a thief who keeps that key can do it again from a new Node ID after you report the stolen one. A pause only stops pushes and copies of what that node signed. `rad carry add` lifts it, but sets aside the merges that node made before then, so make those again from another node of yours. Moving to a new identity ends it.
- **A stolen computer with the Radicle CLI's node.** A thief with the unlocked key or the service's passphrase can push what it likes and publish a final report about your carrier. Moving to a new identity is the way out.
- **Stock `rad` on a carrier.** A carrier with an unlocked copy of your Radicle CLI's private key can sign the refs in your namespace with stock `rad` and skip `rad carry` entirely. heartwood would then report your `rad/sigrefs` as diverged when it fetches them.
- **A forged revision you then write on at this computer.** An unstamped revision of yours waits a day only while it is outside your own history of the patch. A `rad patch comment` or review you write on that patch here takes it into that history, and a stolen node's merge of it would then be pushed at once. Report a lost node before you write on patches it touched.
- **A change committed again.** A stamp does not cover a change's parents, so a stolen node can sign one of your changes again under other parents and the stamp on it still verifies. That way it can bring back an old revision another of your nodes made and have its merge pushed without the day's wait. On issues and patches, `rad carry` does not copy a repeat, unless it reaches this computer before the original, which takes a stolen node or a node you added that built on such a copy. Radicle 1.10.3 and an older Grove sign only a change's content, so anyone can commit such a change of yours again. Radicle 1.10.3 applies it as yours, and `rad carry` counts it too, so a repeat of an old revision can get a real merge refused as if a newer revision existed. Radicle 1.11.0 and a current Grove sign the change's parents too. `rad carry` neither counts nor copies anyone else's repeat of a change signed that way, but a repeat can keep a merge waiting.
- **A change copied before you report its node.** It stays in your namespace, as part of your history. When `rad carry add` lifts a pause or adds a removed node again, everything the node signed meanwhile is copied, except the Merges that `add` sets aside and edits or redactions of your work it did not write. A Merge the node withheld until after the `add` can be pushed. So add back only a node whose signed changes you have all seen.
- **A change that reaches this node during a merge push.** A change fetched between the last check and heartwood's write is published with the merge. `rad carry status` then marks it `✗`, but it cannot be taken back. If `rad carry` stops right then, only the log says it was pushing, and nothing checks that push again.
- **A peer that keeps a merge waiting.** Any peer the node fetches can keep a merge waiting by keeping, on any patch the push touches, a change this node cannot read or verify, or a ref that points at no commit. It can also cite an identity document that isn't part of the repository's identity, in a comment or in a repeat of a change signed the way Radicle 1.10.3 does. The Radicle library leaves such a change out, and everything built on it, while Radicle 1.10.3 applies it and builds on it. If what is left out is by you, the patch's author or a delegate, and could be a newer revision or have closed the patch, the merge waits. `rad carry log` names the change or the ref. With Radicle 1.10.3, pushing that merge with `git push rad` leaves the patch open when a ref points at no commit.
- **A restored home that is behind.** Signing in a home restored from an older backup forks your sigrefs for good. `rad carry` writes nothing in a repository while one of your seeds has newer work of yours, or has not answered. It does not stop the node, `rad` or `git push`, and it misses newer work in the cases [After you restore a backup](docs/after-a-restore.md#what-it-cant-check) lists. A home restored from before a report trusts the reported node again until you repeat `rad carry report <NID>`.
- **A seed of yours that claims newer work.** What a seed announces is unverified, so a false claim by one of yours delays every write in that repository until you take the seed out of your config. Where none of your seeds is known to have a repository, any connected node that has it can delay a report there until you block it. A stolen node that is also a seed in your config can delay every push, copy and report until you report it.
- **A report only an unreachable seed has.** `rad carry` waits for each preferred seed that seeds a repository and for at least one seed. A report stored only on another seed that did not answer is missed until it reaches one that does. So is one on a seed that has turned away every fetch of the repository for 10 minutes, which counts as not having it.
- **This computer's clock.** The day a merge waits is measured by it, whether the service runs or not. If the clock was behind when a merge began to wait and is then set right, the wait can end early. If it was ahead, the wait can last up to three days.
- **What stock Radicle shows.** Stamps and reports are invisible to stock `rad` commands, which go on showing every change a reported node signed as yours.
- **Changes by peers this node does not fetch.** The copy judges only changes signed with your Radicle CLI's private key. When a carrier builds on a change by such a peer, a blocked one included, the copy puts that change into your namespace, where nodes that follow you fetch it.
- **A peer's patch that names a commit it did not write.** heartwood's push closes every open patch whose revision head is in the pushed range, whoever made the revision.

## Supported versions

The latest release. Older ones get fixes only if a report explains why the latest cannot be adopted. It runs with the Radicle releases the README names, and CI tests it with each of them on Linux. It is built on the `radicle` crate of one of them, Radicle 1.11.0. A Radicle release that changes what a push does needs a release of this program.

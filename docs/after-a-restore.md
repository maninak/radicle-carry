# After you restore a backup

What `rad carry` checks for you, what it can't, and what to do when it names a seed.

## Before you start the node

Follow [After you restore a backup](../README.md#after-you-restore-a-backup) in the README first. The Radicle CLI's node never fetches your own changes into a repository it already has, so starting it does not bring back what the backup lacks.

## What `rad carry` checks

After each start of the Radicle CLI's node or of `rad carry`, and before its first push, copy or report in a public repository, it asks your seeds which signed changes of yours they have there. It writes nothing in the repository until each seed in `preferredSeeds` of your `config.json` has answered, and each node in `node.connect` that is up or known to have the repository, and none of them has newer work of yours. `rad carry status` names the seed it waits for. For a report, `rad carry log` does. It holds back only what it writes itself, not what the node, `rad` or `git push` sign there.

A preferred seed that doesn't have a repository holds back the first push, copy or report there after each start for 10 to 20 minutes, so keep `rad carry` running, also after `rad carry report`.

To ask your seeds, `rad carry` runs a second `radicle-node` for a few seconds with a throwaway key. Other nodes keep an entry for it named `rad-carry`, and may list it for the repository for a while.

## What it can't check

If your config names no seed, which is how `rad auth` leaves it, `rad carry` does not check for newer work of yours before a push or a copy, and a report needs only one node that has the repository to answer. Add a seed you use to `preferredSeeds`, then restart the node.

After a restore, check each private repository yourself. `rad carry`'s second node can't ask about those, because a seed shows a private repository only to nodes on its allow list. `rad carry` still waits for each of your seeds known to have the repository, and writes nothing while one has announced newer work of yours. That can miss newer work, because the Radicle CLI's node keeps only the last thing each seed announced there, which may be someone else's change. On a home restored without `node.db`, it also cannot know of a seed that is down.

In a public repository, `rad carry` cannot know of newer work that only a `node.connect` node has, if that node is off and the restored `node.db` does not name it as having the repository. So start such a node first and check with `rad node status` that the Radicle CLI's node is connected to it, or put it in `preferredSeeds`.

A virtual machine rolled back to a snapshot that was taken while it ran restarts nothing, so `rad carry` does not ask again. After such a rollback, restart the Radicle CLI's node and `rad carry` first.

## When a seed has newer work of yours

If the named node is not in `preferredSeeds` or `node.connect`, its claim is unproven. Check the repository as in step 2 below. If nothing is missing, run `rad block <NID>`, unless it is one of your own nodes.

1. If you never restored a backup and only one node runs with your Radicle CLI's private key, a stolen node may have that key. Report the stolen node (see [If a device is lost or stolen](../README.md#if-a-device-is-lost-or-stolen)), on each of your other nodes too, as its report waits here with everything else in that repository. Your Radicle CLI's private key may be exposed, so move to a new identity.
2. Otherwise stop `rad carry` and the Radicle CLI's node, and stop for good a node any other computer runs with the same private key. Check the repository as in [step 4 of RESTORE.md](https://github.com/maninak/radicle-backup/blob/master/assets/RESTORE.md#4-before-you-start-the-node-or-write-in-a-repository), with the named seed first. Then start both again.
3. If `rad carry` then still names that seed, write nothing in the repository and do step 2 again. If it names the seed once more after the check said KEEP a second time, or after you put that seed's own copy in place, the seed announces a split or false history. Only then, take it out of `preferredSeeds` and `node.connect`, put another in its place, and restart the node.

## When a seed is gone for good

When `rad carry` waits for a seed that is gone for good, check the repository against your other seeds as in step 2 above. If nothing is missing, take that seed out of `preferredSeeds` and `node.connect`, put another in its place, and restart the node.

## When a fetch from a seed failed

When `rad carry` says a fetch from a seed failed, it writes nothing in that repository until one works, as the seed may have newer work or a stop request it could not read. If the reason says that a delegate's `rad/sigrefs` has diverged, that delegate's own history is split between this computer and the seed, so ask that delegate to repair it. Otherwise run `rad sync --fetch --seed <NID> <RID>` to see whether the failure lasts, and check the seed if it is yours. You cannot leave a seed out for one repository only. Taking it out of `preferredSeeds` and `node.connect` drops it for every repository, so do that only after you checked the repository as in step 2 above.

## When a seed shows a repository to the Radicle CLI's node only

`rad carry` can't tell whether that seed has newer work of yours, so it writes nothing there. Check the repository with that seed as in step 2 above. If nothing is missing and the message stays, take the seed out of `preferredSeeds` and `node.connect`, which drops it for every repository, put another in its place, and restart the node.

## When a report is not published yet

A report first waits for your seeds like a push does, and `rad carry log` names the seed. Once it is written here, `rad carry report` and `rad carry status` say it is not out until one of your seeds is known to have it. If a seed took it while the Radicle CLI's node was stopped, they keep saying that until your next change in that repository. A seed that has the repository with scope `followed`, where you are no delegate, never takes your work unless it follows you, so run `rad follow <your Node ID>` on it.

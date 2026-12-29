# Changelog

All notable changes to this project are documented here. The format follows [Keep a Changelog](https://keepachangelog.com/en/1.1.0/), and this project uses [semantic versioning](https://semver.org/spec/v2.0.0.html).

## [0.4.1] - 2026-12-29

### Fixed

- Pushes, copies and reports in a public repository no longer keep waiting when one of your seeds is as busy as `seed.radicle.at`. `rad carry` first asks your seeds for newer work of yours, and that now takes seconds instead of running out of time. If you run the service, restart it after you update: `systemctl --user restart rad-carry`.

## [0.4.0] - 2026-12-26

### Changed

- On Windows, the download is now a `.zip`, which PowerShell unpacks with `Expand-Archive`. It was a `.tar.gz`.
- `rad carry` is now built on the library of Radicle 1.11.0, and still runs with Radicle 1.10.3. With either, it no longer counts a copy someone else makes of a change you signed with Radicle 1.11.0 or a current Grove.
- A merge now waits when `rad carry` can't verify a change that could stop it, such as you archiving the patch. `rad carry log` names the change.

### Fixed

- A patch you pushed while Grove was your writing node can be merged from Grove after you switch to the Radicle CLI. `rad carry` left such a merge waiting for a node that `rad carry add` refuses, since it is your own. If nothing else holds such a merge, it goes ahead after this update.
- A newer revision you pushed that way now stops a merge of an older one.

## [0.3.2] - 2026-12-25

### Added

- A Windows build for x86_64. `rad carry` has no service there, so start it with `rad carry run`.
- A FreeBSD build for x86_64, not tested on FreeBSD yet. `rad carry` has no service there either, so run `rad carry run` from your own service manager.

### Changed

- The first time `rad carry` pushes an author's code in a repository, it waits until you merge it from another node too, or for a day. After that, merges of that author's code don't wait for this, and neither does code by another delegate.
- That day starts once nothing else on this computer keeps the merge waiting, and starts again if the merge is refused meanwhile.
- Reports are read from and written to `refs/carry/reports/<NID>`, as a blob named `report`. `config.json` lists paused nodes under `paused`.
- `rad carry status` shows a merge under "Won't be pushed" when the delegates merged the patch at another commit.

### Fixed

- When a repository that no other node is known to have keeps every push waiting, `rad carry status` names it and the command that ends the wait.
- A merge that waits for a day is pushed within a minute or so of the day's end, even when nothing else changes in the repository.

### Security

- `rad carry report` and `rad carry status` now also list your newest revision on a patch marked as merged, if the reported node pushed it, your default branch doesn't have it and no other delegate merged a revision of it at its head. `report` exits 3 then, as for open revisions.
- When a patch is marked as merged, but fewer delegates than the threshold merged the same revision at its head, `rad carry status` marks your merge of it `!` and says what to do.
- A change of yours whose actions are numbered in a way Radicle 1.10 and 1.11 read differently isn't copied, and a merge that would publish one waits.

## [0.3.1] - 2026-12-25

### Changed

- `rad carry` is now tested with Radicle 1.11.0 as well as 1.10.3. Radicle 1.11.0 needs Git 2.47 and OpenSSH 9.5 or newer.
- The README and [After you restore a backup](./docs/after-a-restore.md) are shorter.

## [0.3.0] - 2026-12-23

### Changed

- After each start of the Radicle CLI's node or of `rad carry`, `rad carry` asks your seeds for newer work of yours before it first writes in a public repository. If one of your preferred seeds doesn't have the repository, that first write waits 10 to 20 minutes. `rad carry` runs `radicle-node` to ask, so if `rad carry status` says it is missing, follow the step it names.
- Messages say "the Radicle CLI's node" in place of "this node" and "your node", which could also mean a carrier.
- `rad carry status` says a change is not copied where it said the change stays held.
- A takeover notice is shown as taking effect a day after the notice, not within a day.
- `rad carry report` says how to revoke the reported node's access to a private repository.

### Fixed

- `rad carry` no longer writes in a repository while one of your seeds is known to have newer work of yours than this computer, as after you restore a backup. Writing there split your history for good, and seeds then refused your later changes. Pushes, copies and reports now wait until your seeds have answered, and `rad carry status` says why. If your config names no seed, which is how `rad auth` leaves it, pushes and copies are not checked for newer work. Add a seed you use to `preferredSeeds`, then restart your node. What the Radicle CLI's node, `rad` and `git push` sign does not wait. Restore with `rad backup` 0.7.0 or newer, and see [what `rad carry` checks and what it cannot](./docs/after-a-restore.md).
- A node you reported now stays reported after you restore a backup made after the report that has your repositories but not `rad carry`'s own settings. `rad carry status` counts the repositories that lack the report, and running `rad carry report <NID>` again publishes it there.
- `rad carry report` and `rad carry status` no longer count a report, a push or a copy as out before one of your seeds is known to have it. Until then they say so and exit 3. A seed that has the repository with scope `followed`, where you are no delegate, takes it only after `rad follow <your Node ID>` there.
- `rad carry` prints a Node ID at the start of a message as it is. It began with a capital Z, so it could not be copied into a command.
- A seed that doesn't answer no longer slows down every repository in turn, and `rad carry status` no longer says the service stopped while it is still working through them.
- A seed you add to `config.json` now counts from the next time the Radicle CLI's node starts, without restarting `rad carry`. `rad carry` stops, and its log says why, if your profile doesn't load at that point or your Radicle home was replaced by one with a different key. The service starts again by itself. If you run `rad carry run` yourself, start it again.
- On NixOS, don't give `services.radicle` a copy of a private key that a node on another computer runs with ([details](./docs/nixos.md)). Two such nodes split your history, and seeds then refuse one of them. The docs didn't warn about it.

## [0.2.0] - 2026-12-17

### Added

- `rad carry` copies into your namespace the comments, issues and patch changes that nodes you added signed in repositories you are a delegate of, so a node that ran `rad clone` sees them without following the carrier ([details](./README.md#comments-reviews-and-issues)). It holds back what it cannot vouch for and marks it in `rad carry status`.
- `rad carry status --clear` clears the `✗` rows that say a push published a change none of your nodes chose.

### Changed

- `rad carry run` pushes only once each of your preferred seeds that seeds the repository has answered. A seed that turned away every fetch for 10 minutes stops counting for that repository.
- With a carrier added, a repository no seed holds keeps every push waiting.
- `rad carry add` takes back a paused or removed node only once your preferred seeds have answered, and sets aside every merge it made meanwhile.
- `rad carry report` lists the private repositories the node can still read and the changes it signed as you, and exits 3 while either list has an entry.
- A merge waits while its patch holds a change of yours from a node you removed or never added, such as a Grove whose node key changed.
- A merge refused for a newer revision warns that merging it from the Radicle CLI would publish every revision on that patch as yours.
- `add`, `rm` and `service install` say how to undo them.

### Fixed

- `rad carry add` also sets aside a returning node's merges on closed patches, so opening one again no longer pushes them.
- A merge `rad carry add` set aside while its push waited is no longer pushed.
- `rad carry status` no longer unlocks your Radicle CLI's private key, so it no longer warns of a wrong `RAD_PASSPHRASE`.
- The x86_64 Linux release binary is now reproducible.

### Security

- A merge no longer publishes as yours a change signed as you by a reported, paused, removed or never added node on that patch. It waits, marked `!` in `rad carry status`, as it does when a change on the patch cannot be verified. 0.1.0 published it. A change fetched during the push still gets through, and `rad carry status` shows it with `✗`, and exits 3, until you run `rad carry status --clear`.

## [0.1.0] - 2026-12-15

### Added

- `rad carry` pushes a patch Merge you signed on a carrier node, such as Grove on another device, as a fast-forward of your default branch ([details](./README.md#how-it-works)).
- It pushes only a Merge signed by a node you added. Code that needs a second node waits until another node of yours merges it too, or for a day.
- `add`, `rm` and `list` manage the carrier nodes you trust.
- `report` blocks a lost or stolen node, refuses what it signed and publishes a final report in every repository you are a delegate of ([details](./README.md#if-a-device-is-lost-or-stolen)).
- Another node of yours, such as Grove, can pause a lost one with a stop request.
- `status` and `log` show what was pushed, what waits and why, with a fix for each problem. `status` exits `3` when it needs you.
- `service install` sets up a systemd user unit ([details](./README.md#running-in-the-background)).
- A NixOS module, `services.radicle.carry`, for nixpkgs 26.05 or later.
- `docs/formats.md` specifies the node stamp, the stop request and the takeover notice for other clients.
- A man page and bash, zsh and fish completions.
- Signed releases, `.deb` packages from <https://apt.radicle.tools>, tarballs for Linux and macOS, and a Nix flake.
- Reproducible builds from source with `just repro`.
- An audit map in `SECURITY.md`.

[Unreleased]: https://github.com/maninak/radicle-carry/compare/v0.4.1...HEAD
[0.4.1]: https://github.com/maninak/radicle-carry/releases/tag/v0.4.1
[0.4.0]: https://github.com/maninak/radicle-carry/releases/tag/v0.4.0
[0.3.2]: https://github.com/maninak/radicle-carry/releases/tag/v0.3.2
[0.3.1]: https://github.com/maninak/radicle-carry/releases/tag/v0.3.1
[0.3.0]: https://github.com/maninak/radicle-carry/releases/tag/v0.3.0
[0.2.0]: https://github.com/maninak/radicle-carry/releases/tag/v0.2.0
[0.1.0]: https://github.com/maninak/radicle-carry/releases/tag/v0.1.0

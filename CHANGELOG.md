# Changelog

All notable changes to this project are documented here. The format follows [Keep a Changelog](https://keepachangelog.com/en/1.1.0/), and this project uses [semantic versioning](https://semver.org/spec/v2.0.0.html).

## [Unreleased]

### Changed

- `rad carry` now needs `radicle-node` on its `PATH`. It starts a second one for a few seconds with a throwaway key to ask your seeds for newer work of yours, and other nodes keep an entry for it named `rad-carry` for a while. If `rad carry status` says `radicle-node` is missing, run `rad carry service install` again.
- Messages say "the Radicle CLI's node" in place of "this node" and "your node", which could also mean a carrier.
- `rad carry status` says a change is not copied where it said the change stays held.
- A takeover notice is shown as taking effect a day after the notice, not within a day.
- `rad carry report` says how to revoke the reported node's access to a private repository.

### Fixed

- `rad carry` no longer writes in a repository while one of your seeds is known to have newer work of yours than this computer, as after you restore a backup, or while a seed of yours known to have the repository has not answered. Writing there split your history for good, and seeds then refused it. Restore with `rad backup` 0.7.0 or newer, and see [what `rad carry` checks and what it cannot](./README.md#after-you-restore-a-backup).
- A node you reported stays reported when a restored backup lost your carriers' config but your own report is in storage. `rad carry status` counts the repositories that lack the report, and `rad carry report <NID>` run again publishes it there.
- `rad carry report` now waits to publish in a repository until your seeds that have it have answered, and while one of them has newer work of yours. `rad carry status` says why it waits.
- `rad carry report` and `rad carry status` no longer count a report, a push or a copy as out before one of your seeds is known to have it. Until then they say so and exit 3. A seed that keeps the repository with scope `followed`, where you are no delegate, takes it only after `rad follow <your Node ID>` there.
- `rad carry` prints a Node ID at the start of a message as it is. It began with a capital Z, so it could not be copied into a command.
- `rad carry status` marks a push or a copy that only waits for a seed to answer with `!`, not as failed. Where a fetch from the seed failed, it says why.
- A seed that does not answer is asked once per pass over your repositories, and `rad carry status` no longer calls the service stopped while a long pass runs. It still can while the service waits for a long `rad carry report` to finish.
- `rad carry` reads your `config.json` again each time your node starts, so a seed you added there counts from then on. If your profile does not load at that point, `rad carry` stops. It also stops if your Radicle home is replaced by one with a different key. Its log says why. The service starts again by itself. If you run `rad carry run` yourself, start it again.
- The NixOS docs say that only one running node may have your Radicle CLI's private key as its own.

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
- `report` blocks a lost or stolen node, refuses what it signed and publishes a final report in every repository you are a delegate of ([details](./README.md#if-you-lose-a-phone)).
- Another node of yours, such as Grove, can pause a lost one with a stop request.
- `status` and `log` show what was pushed, what waits and why, with a fix for each problem. `status` exits `3` when it needs you.
- `service install` sets up a systemd user unit ([details](./README.md#running-in-the-background)).
- A NixOS module, `services.radicle.carry`, for nixpkgs 26.05 or later.
- `docs/formats.md` specifies the node stamp, the stop request and the takeover notice for other clients.
- A man page and bash, zsh and fish completions.
- Signed releases, `.deb` packages from <https://apt.radicle.tools>, tarballs for Linux and macOS, and a Nix flake.
- Reproducible builds from source with `just repro`.
- An audit map in `SECURITY.md`.

[Unreleased]: https://github.com/maninak/radicle-carry/compare/v0.2.0...HEAD
[0.2.0]: https://github.com/maninak/radicle-carry/releases/tag/v0.2.0
[0.1.0]: https://github.com/maninak/radicle-carry/releases/tag/v0.1.0

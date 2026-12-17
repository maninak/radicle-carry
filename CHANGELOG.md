# Changelog

All notable changes to this project are documented here. The format follows [Keep a Changelog](https://keepachangelog.com/en/1.1.0/), and this project uses [semantic versioning](https://semver.org/spec/v2.0.0.html).

## [Unreleased]

### Added

- `rad carry` copies into your namespace what a node you added signed on issues and patches, such as a comment or an issue opened in Grove on your phone, so a node that ran `rad clone` sees it without following the carrier, in repositories you are a delegate of. It copies nothing a reported or never added node signed with your Radicle CLI's private key, nor what a paused or removed node signed while it stays so, and holds back redactions and edits of your work, repeats and diverged histories, each marked in `rad carry status` ([details](./README.md#comments-reviews-and-issues)).

- `rad carry status --clear` clears the `✗` rows that say a push published a change no live node of yours chose, printing each one it clears. `rad carry log` keeps them.

### Changed

- Before it pushes anything, and again before each merge it pushes, `rad carry run` waits until each of your preferred seeds that seeds a repository answers its fetch, not only one connected seed, and `rad carry status` names a preferred seed that did not. `rad carry add` refuses to take back a paused or removed node until each of those seeds has answered, so that it sets aside every merge that node made in the meantime. With a carrier added, a repository only on this computer now keeps every push waiting until a seed holds it or you stop seeding it, and `rad carry log` says how. Adding the first carrier while `rad carry run` runs makes it read every repository again before it pushes or copies anything.
- A preferred seed that no longer keeps a repository, as after a seed prunes it, stops counting for that repository at the first try after it has turned away every fetch for 10 minutes, so another seed's answer is enough. When it was the only seed you knew of and a carrier is added, `rad carry status` says so and how to fetch the repository from another seed or stop seeding it. A preferred seed that does not answer still keeps every push waiting, and `rad carry status` and `rad carry log` say which of the two it is, and to take a seed that stays unreachable out of your preferred seeds.
- `rad carry report` lists each private repository whose identity still lets the reported node read it, with the `rad id update` command that stops that, and each issue and patch where the node signed changes as you that your namespace lacks, and exits 3 while either list has an entry. A report blocks the node but does not take it off an allow list.
- A merge now waits while its patch holds a change of yours from a node you removed or never added, such as a Grove whose node key changed. Adding that node would let it through, and would copy into your namespace everything else it signed that passes the copy checks.
- `rad carry status` rows under Waiting give the reason without repeating the heading. `add`, `rm` and `service install` say how to undo them, and `report` mentions other delegates only for a repository whose identity needs more than one delegate's signature.
- A merge `rad carry status` lists as refused because a newer revision came after it now warns that merging it from the Radicle CLI instead would publish every revision on that patch as yours.

### Fixed

- `rad carry add` sets aside a returning node's merges on patches closed at the time too, so opening such a patch again no longer pushes a merge the node made while it was paused or removed. It lists only the ones on patches that may be open, with a count of the rest.
- A merge that `rad carry add` set aside while a push of it waited for another `rad carry` command to finish is no longer pushed.
- `rad carry status` no longer unlocks your Radicle CLI's private key to tell whether this shell reaches it, so it no longer warns of a wrong `RAD_PASSPHRASE`. The service still says so.
- The x86_64 Linux release binary is reproducible, as 0.1.0's was not. A cross build embedded the path of the builder's std source once cross had added `rust-src`, so a rebuild gave different bytes. CI now builds it twice on every change, and `just repro` fails on a binary that names the builder's std source or checkout.

### Security

- A merge `rad carry` pushes no longer publishes as yours a change that a reported, paused, removed or never added node signed with your Radicle CLI's private key on that patch, or on another patch with a revision the push brings in. heartwood's push makes every node's newest change on such a patch part of your history, so the merge now waits, and `rad carry status` marks it `!` and says what pushing it would publish. It also waits while any peer's change on such a patch cannot be read or verified, or a change of yours has no node stamp. 0.1.0 pushed it and published that change. A change the node fetches during the push is still taken in, and `rad carry` now names it after the push, in `rad carry log`, which names every patch where it found one, and with `✗` in `rad carry status`. No later push clears that row. It stays, and `rad carry status` exits 3, until you run `rad carry status --clear`.

## [0.1.0] - 2026-12-15

### Added

- `rad carry` pushes a patch Merge you signed on a carrier node, such as Grove on another device, as a fast-forward of your default branch, with heartwood's own `git push rad` ([details](./README.md#how-it-works)). It pushes only to repositories the Radicle CLI's node seeds with scope `all`, and only while that node runs.
- A Merge is pushed only when the change that holds it names a node you added, signed with that node's private key. One from a node you never added waits until you add it. Code that needs a second node waits until another node of yours merges it too, or a day after `rad carry` first saw it. That is a revision of yours pushed from the node that merges it or from no node of yours, or a patch whose author is not a delegate and has no merged patch here.
- `add`, `rm` and `list`: the carrier nodes you trust, by Node ID and a name. `add` follows the node. `rm` refuses what that node signed, and unfollows it unless you followed it before `add`. `rm` and `list` work while the Radicle CLI's node is stopped, and `rm` queues what needs it.
- `report`: stops a lost or stolen node for good ([details](./README.md#if-you-lose-a-phone)). It asks you to type the node's name, refuses everything that node ever signed, blocks it, publishes a final report in every repository you are a delegate of, and lists the revisions it pushed that are still open. It works while the Radicle CLI's node is stopped, and queues what needs it.
- Another node of yours, such as Grove on a second device, can pause a lost one by publishing a stop request. `rad carry` then pushes nothing that node signed until you `report` it or `add` it again. Once `add` lifts it, that request pauses nothing again, even sent again by a node of yours whose node key changed. That `add` sets aside every Merge the node had stamped on a patch that is open or cannot be read. Merge again to push one. After `rad carry` starts, and each time the Radicle CLI's node comes back, it pushes nothing until it has fetched every repository you seed and are a delegate of and read every repository's stop requests.
- `status` and `log`: what was pushed, what waits and why, and what failed, by repository name and patch title, with a command that fixes each problem it can name. `status` exits `3` when anything in it needs you, and works while the Radicle CLI's node is stopped. Colour appears only on a terminal, and `NO_COLOR=1` turns it off.
- `service install`: a systemd user unit that starts and stops with heartwood's `radicle-node.service` when that unit is enabled and running, and otherwise starts at every login ([details](./README.md#running-in-the-background)). It warns and exits `3` when the service cannot reach your Radicle CLI's private key.
- A NixOS module, `services.radicle.carry`, runs `rad carry` beside the node of nixpkgs' `services.radicle`, and `sudo rad-carry-system` runs `add`, `rm`, `report`, `list` and `status` for it. It needs nixpkgs 26.05 or later.
- `docs/formats.md` specifies the node stamp, the stop request and the takeover notice, so another client can write them, and documents the files `rad carry` keeps.
- A man page and bash, zsh and fish completions for `rad-carry`, from `rad-carry man` and `rad-carry completions <shell>` and in every package. `--help` and the man page name where to report a vulnerability.
- Signed releases: `sha256sums.txt` carries an ssh signature that `packaging/release/verify.sh` checks against `packaging/release/allowed_signers`.
- Packages: `.deb` for amd64 and arm64 from the signed apt repository at <https://apt.radicle.tools>, tarballs for Linux and macOS, and a Nix flake.
- Reproducible builds from source: `just repro` builds twice and compares the hashes. The prebuilt release binaries are not yet proven reproducible.
- An audit map in `SECURITY.md`: each file, and what it has to convince a reviewer of.

[Unreleased]: https://github.com/maninak/radicle-carry/compare/v0.1.0...HEAD
[0.1.0]: https://github.com/maninak/radicle-carry/releases/tag/v0.1.0

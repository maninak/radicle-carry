# Changelog

All notable changes to this project are documented here. The format follows [Keep a Changelog](https://keepachangelog.com/en/1.1.0/), and this project uses [semantic versioning](https://semver.org/spec/v2.0.0.html).

## [Unreleased]

### Added

- Output that reads at a glance. `rad carry status` leads with a verdict, groups merges as waiting, won't be pushed, errors and done, shows the repository name and patch title, and names a command for each problem it can fix. Colour appears only on a terminal, and `NO_COLOR` turns it off. `rad carry status` exits 3 when anything in it is marked `!` or `✗`, and its first line carries the worst mark. `rad carry list` now shows how long ago each carrier was added and ends each row with the node ID. `rad carry rm` with the node stopped now exits 0, since the removal succeeded. `rad carry rm` leaves a block you set in place, and with the node stopped it prints the unfollow command only for a carrier it still follows. `rad carry service install` warns and exits 3 when the service cannot reach a key. `rad carry log` shows `✗` in place of the word "error".
- `rad carry --help` and the man page name where to report a vulnerability, so a finder reads it before reaching for a public issue.
- A man page and bash, zsh and fish completions (for `rad-carry`, the binary `rad carry` runs, since `rad carry <TAB>` is rad's own), in every package (Debian, RPM, Nix, Homebrew, AUR), in the release tarballs under `generated/`, and from `just install-local`. `rad-carry man` and `rad-carry completions <shell>` print them.
- A NixOS module, `services.radicle.carry`, that runs `rad carry` as a system service beside the node of nixpkgs' `services.radicle`, with a `rad-carry-system` command to add, list and remove carriers. It needs nixpkgs 26.05 or later.
- The merge step: `rad carry` pushes a merge you signed on a carrier node as a fast-forward of your default branch, in a repository your node seeds with scope `all`. Nothing of it is published yet.

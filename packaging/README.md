# Packaging

What ships, how it is built, and what is not wired up yet.

CI builds the `.deb`, the tarballs, the Windows `.zip` and the Nix flake on every push to master, and a version tag publishes the `.deb`, the tarballs and the `.zip`.

| Channel | State | Built by |
|---|---|---|
| `.deb` (amd64, arm64) | Released on every version tag | `just deb` locally, the `packages` job on every push to master and on a tag |
| Signed apt repository | Published on every version tag. Shared with radicle-backup | `packaging/apt/publish.sh`, run by the `apt` job |
| Tarballs (linux musl and macOS on x86_64 and aarch64, FreeBSD on x86_64) | Released on every version tag | the `binaries` job |
| Windows `.zip` (x86_64) | Released on every version tag | the `binaries` job |
| Signed `sha256sums.txt` | Signed on every version tag | `packaging/release/sign.sh`, run by the `release` job |
| Nix flake | Built twice and its NixOS module VM-tested in CI | `nix build`, checked twice by the `nix` job |
| crates.io | Published on every version tag | the `crate` job |
| `.rpm` | Metadata written, needs `cargo generate-rpm` in CI | `just rpm` locally |
| Homebrew | Template only, needs a tap repository | `packaging/homebrew/render.sh` |
| AUR | Template only, needs an AUR account and repository | `packaging/aur/render.sh` |

`rad carry service install` writes a systemd user unit and refuses elsewhere. On macOS and FreeBSD `rad carry run` goes under your own service manager, and on Windows you start it in a terminal. The man page and the bash, zsh and fish completions (for `rad-carry`, the binary `rad carry` runs, since `rad carry <TAB>` is rad's own completion) come from the hidden `man` and `completions` subcommands, which `just generated` runs. The `deb`, `rpm` and Nix builds, the tarballs and the Windows `.zip` (in a `generated/` folder), the Homebrew and AUR templates and `just install-local` install or ship them.

## The generated files

`packaging/generated/` has the man page, the shell completions and the Debian changelog. It is built by `just generated` and never committed.

## The service unit

`packaging/systemd/rad-carry.service` is the one unit, and the binary embeds it with `include_str!`, so `rad carry service install` writes the same text the package ships. The `.deb` and `.rpm` install it under `/usr/lib/systemd/user/` and leave it disabled, because a package must not start something that signs with a private key the moment it is installed. There is no timer, because the service is a loop and not a job.

## The apt repository

A static tree in a Cloudflare R2 bucket, served at <https://apt.radicle.tools> and shared with radicle-backup. Each publish rebuilds the indexes from the whole pool, so the two packages coexist. `publish.sh` explains how it builds the indexes and why it uploads them in the order it does, and the apt section of radicle-backup's `packaging/README.md` shows how to judge a tree with apt itself.

## Release signatures

Every release ships `sha256sums.txt` and `sha256sums.txt.sig`, an ssh signature made by the key in `packaging/release/allowed_signers` under the namespace `radicle.tools`. It is radicle-backup's key, so the two projects share one set of trusted signers.

```sh
./packaging/release/sign.sh   <directory with sha256sums.txt>   # RELEASE_SIGNING_KEY, or the agent
./packaging/release/verify.sh <directory with both files>          # what a downloader runs
```

The signing keys live as CI secrets, and neither is the private key of a Radicle identity: both are read unattended, and a Radicle identity cannot be reissued. A release missing them still builds and publishes every artifact they do not sign or host, and the run says which it skipped.

## Reproducible builds

`just repro` builds the x86_64 musl release binary twice through cross, the second under its own `CARGO_HOME`, compares the hashes and fails if either binary names the std source or the checkout. It needs cross 0.2.5 and docker, as a release build does. CI runs it on every change in the `reproducible` job, and the `nix` job builds the flake twice. What makes it reproducible is a pinned toolchain in `rust-toolchain.toml`, `codegen-units = 1` and fat LTO, `SOURCE_DATE_EPOCH` taken from the commit, and `--remap-path-prefix` for the checkout and the std source, which cross adds from its second run on (the macOS and Windows builds also remap the cargo registry, which cross mounts at a fixed path anyway). `LIBZ_SYS_STATIC=1` makes `libz-sys` build its own zlib, because it links the host's whenever one is installed and the bytes would then depend on the builder's machine. The cross images are pinned by digest in `Cross.toml`. A cross build mounts the host toolchain, and cross adds the `rust-src` component on every run after the first, so `just build-cross` also remaps the std source it mounts at `/rust/lib/rustlib/src/rust`. The remapping goes through `CARGO_ENCODED_RUSTFLAGS` and not `RUSTFLAGS`, because `RUSTFLAGS` splits on whitespace and a checkout path may contain a space. Inside the cross container the checkout, the cargo home and the target directory sit at fixed paths, so the C code that `radicle` links in (libgit2, sqlite) names no builder path. That stops being true if cross mounts the checkout at its host path, which it does for a path dependency outside the workspace or a volume in `Cross.toml`, and neither exists here. Run on the 0.1.0 source with this recipe, it gives the binary inside the 0.1.0 release's `rad-carry-x86_64-unknown-linux-musl.tar.gz`, sha256 `226355c58a1dbde49b9bee8892757c4351a79f7c49aefe7f486936cbb0f40a4e`. The `v0.1.0` tag's own recipe predates the std source remap, so rebuild 0.1.0 with the `justfile` and `Cross.toml` of a later commit. The aarch64, macOS, Windows and FreeBSD binaries are not rebuilt twice.

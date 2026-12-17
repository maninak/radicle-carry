# radicle-carry

[![Support maninak](https://img.shields.io/badge/Support-Donate-F6C915)](https://maninak.com/donate)

[![version](https://img.shields.io/github/v/release/maninak/radicle-carry?sort=semver&label=version&color=44CC11)](https://github.com/maninak/radicle-carry/releases/latest)
[![License: MIT OR Apache-2.0](https://img.shields.io/badge/license-MIT%20OR%20Apache--2.0-orange.svg)](#license)
[![Rust](https://img.shields.io/badge/rust-000000.svg?logo=rust&logoColor=white)](./Cargo.toml)
[![rad: - z2vj8AW1HqtMjqPBxTT85NJHKys1P](https://img.shields.io/static/v1?label=rad%3A&message=z2vj8AW1HqtMjqPBxTT85NJHKys1P&color=6666FF&cacheSeconds=64800)](https://app.radicle.at/nodes/seed.radicle.at/rad:z2vj8AW1HqtMjqPBxTT85NJHKys1P)
[![radicle.tools artifact](https://img.shields.io/badge/radicle.tools-artifact-ff1aff?labelColor=15161c)](https://radicle.tools)

**Auto-push carrier-signed changes to the Radicle network from your Radicle CLI's node. `rad carry`.**

A carrier node, such as Grove on your phone or laptop, can sign changes with your Radicle CLI's private key, but that alone does not move your default branch forward. `rad carry` runs beside the Radicle CLI's node, e.g. on your laptop, sees a change a carrier signed once the Radicle CLI's node has fetched it, checks it, and pushes it with heartwood's own `git push rad`, all without you having to do it manually.

```sh
rad carry add z6Mk<your carrier NID> --name chrome-phone # add the carrier and follow its NID
rad carry service install                                # run it as a systemd user unit
rad carry                                                # what was pushed, what waits and why
```

## Install

The x86_64 Linux release binary is reproducible. CI rebuilds it twice on every change, and `just repro` does the same locally with cross and docker. The aarch64 and macOS binaries are not yet proven reproducible ([packaging/README.md](packaging/README.md)).

`rad` runs `rad-carry` from `PATH` as `rad carry`, so it, `rad`, `radicle-node` and `git-remote-rad` have to be on `PATH`, at Radicle 1.10.3, the release the `radicle` crate is pinned to ([Cargo.toml](Cargo.toml)).

<details>
<summary><b>Debian, Ubuntu and derivatives</b></summary>

```sh
curl -fsSL https://apt.radicle.tools/pubkey.asc | sudo tee /etc/apt/keyrings/radicle-tools.asc > /dev/null &&
echo "deb [signed-by=/etc/apt/keyrings/radicle-tools.asc] https://apt.radicle.tools stable main" | sudo tee /etc/apt/sources.list.d/radicle-tools.list > /dev/null &&
sudo apt update &&
sudo apt install radicle-carry
```

Updates arrive through `apt upgrade`. The package also installs the man page and the bash, zsh and fish completions for `rad-carry`.

</details>

<details>
<summary><b>NixOS</b></summary>

```nix
inputs.rad-carry.url = "github:maninak/radicle-carry";
```

`rad-carry.packages.<system>.default` is the tool, with its man page and completions. With nixpkgs 26.05 or later and a node that `services.radicle` runs, add `rad-carry.nixosModules.default`, set `services.radicle.carry.enable = true;`, and add a carrier with `sudo rad-carry-system add z6Mk<your carrier's NID> --name chrome-phone`. [docs/nixos.md](docs/nixos.md) covers the flake input, credentials, turning it off and reporting a lost carrier.

</details>

<details>
<summary><b>Prebuilt binary</b></summary>

```sh
mkdir rad-carry-download && cd rad-carry-download &&
for f in rad-carry-x86_64-unknown-linux-musl.tar.gz sha256sums.txt sha256sums.txt.sig; do
  curl -fsSLO "https://github.com/maninak/radicle-carry/releases/latest/download/$f"
done
```

Every release ships `sha256sums.txt` and a signature beside it, and `verify.sh` in the same release verifies both. It trusts the `allowed_signers` next to itself, and the copy in the release came from the same place as the binary, so run the one from a Radicle clone, from the directory you downloaded into:

```sh
rad clone rad:z2vj8AW1HqtMjqPBxTT85NJHKys1P ../radicle-carry-src &&
../radicle-carry-src/packaging/release/verify.sh .
```

Once it passes, install:

```sh
tar -xzf rad-carry-x86_64-unknown-linux-musl.tar.gz &&
sudo install -m 755 rad-carry-x86_64-unknown-linux-musl/rad-carry /usr/local/bin/
```

For aarch64 Linux or macOS, put `aarch64-unknown-linux-musl`, `x86_64-apple-darwin` or `aarch64-apple-darwin` in place of `x86_64-unknown-linux-musl` in each command. Each tarball also holds the man page and the shell completions in `generated/`.

</details>

<details>
<summary><b>From source</b></summary>

```sh
cargo install --locked radicle-carry
```

`--locked` matters because the lock file is seeded from heartwood's, and an unlocked resolve picks different crates. To build a checkout instead:

```sh
rad clone rad:z2vj8AW1HqtMjqPBxTT85NJHKys1P   # or git clone https://github.com/maninak/radicle-carry
cd radicle-carry
cargo install --locked --path .
```

The Rust floor is `rust-version` in [Cargo.toml](Cargo.toml), and `cargo` says so if yours is older.

</details>

<details>
<summary><b>Tab completion</b></summary>

The Debian package and the Nix flake install completions for bash, fish and zsh already. Everywhere else, run the one line for your shell.

bash:

```sh
rad-carry completions bash | sudo tee /etc/bash_completion.d/rad-carry > /dev/null
```

zsh:

```sh
echo 'command -v compdef rad-carry >/dev/null && source <(rad-carry completions zsh)' >> ~/.zshrc
```

fish:

```sh
rad-carry completions fish > ~/.config/fish/completions/rad-carry.fish
```

Completion fires on `rad-carry <TAB>`, not on `rad carry <TAB>`.

</details>

## Usage

```sh
rad carry add <NID> [--name <name>]  # add a carrier, follow its NID, record whether it was followed already
rad carry rm <NID>                   # remove a node you wiped, and unfollow it unless you followed it before add
rad carry report <NID>               # report a lost or stolen node: final, refuses all it ever signed
rad carry list                       # the nodes you added, paused and reported
rad carry status                     # the service and node, then the merges waiting, won't be pushed, errors and done (the default)
rad carry status --clear             # clear the ✗ rows that say a push published a change no live node of yours chose
rad carry log                        # every push and every error, newest last
rad carry run                        # push merges and copy carriers' changes until stopped (what the service runs)
rad carry service install|uninstall  # the systemd user unit
```

A bare `rad carry` prints the status and never pushes anything.

`rm`, `report`, `list` and `status` work with the node stopped, and `add` needs it running. What needs the node is queued and will run when it starts, before anything is pushed.

Exit codes are 0 for success, 1 for a failure, 2 for a usage error, and 3 when you are needed: `rad carry status` marks anything with `!` or `✗`, `rad carry report` lists revisions the node pushed that are still open or changes it signed as you that your namespace lacks, or `rad carry service install` finishes but the service cannot reach your ssh-agent.

### Example output

`rad carry status` shows what waits, what was refused and what was pushed:

![rad carry status, in colour](docs/example-status.svg)

`rad carry log` keeps a line each time a merge changes state:

![rad carry log, in colour](docs/example-log.svg)

## How it works

![How rad carry works: you merge a patch in Grove, your carrier, in a phone or laptop browser. Grove signs the merge with your Radicle CLI's private key, but Grove cannot move the default branch without rad carry. Seed nodes replicate the merge to the Radicle CLI's node on your computer, and rad carry checks it against the rules below, then runs git push rad. The default branch moves and is announced to the other nodes seeding the repository. If a merge waits or is refused, rad carry status says why.](docs/how-it-works.svg)

`rad carry` pushes a merge only when all of these pass, in this order:

1. The merge was signed with your Radicle CLI's private key, and the change that holds it names a node you added, signed with that node's private key. That signed name is the change's node stamp. One from a node you never added waits until you add it, and `rad carry status` shows it as from a node you have not added. One from a node you removed or reported is refused.
2. The patch is open or a draft, and targets the default branch.
3. The merged revision is the newest one by the patch's author or by you. A revision of yours stamped by a node counts only while that node is added. One with no stamp, or with a stamp this build cannot read, counts as your newest revision, since the Radicle CLI does not stamp, so a merge of an older one waits. So anyone holding your Radicle CLI's private key, a lost node included, can make your merge wait by pushing a newer revision. Report the node first. A merge from the Radicle CLI takes in every revision anyone pushed to that patch, as yours.
4. The merge names that revision's head, and your identity is allowed to move the default branch.
5. Your default branch is an ancestor of that commit, so the push is a fast-forward.
6. Code that needs a second node waits: a revision of yours pushed from the node that merged it, one of yours from no named node, or a patch whose author is not a delegate and has no merged patch here. It will be pushed once you also merge it from another node of yours, or a day after `rad carry` first saw the merge, whichever comes first. The day runs by this computer's clock, whether the service runs or not.
7. No patch with a revision this push brings in, whatever its state, holds under any node a change of yours that a node you reported, paused, removed or never added signed, a change of yours with no node stamp or with one this build cannot read, or a change this node cannot read or verify. heartwood's merge makes every node's changes on an open or draft patch it merges part of your history, so the merge waits, and `rad carry status` names the patch and the change.

A merge that is not ready yet waits and is retried. One that fails a check is refused. `rad carry status` says which of the two happened and why. `rad carry` pushes only to repositories the Radicle CLI's node seeds with scope `all`, as `rad init` sets them, and for any other it names `rad seed <rid> --scope all`.

### Comments, reviews and issues

A carrier publishes what it signs under its own NID, and a node that ran `rad clone` fetches only the repository's delegates and the nodes it follows. Such a node would not see an issue you opened on your phone, or a comment you wrote there, until you next changed that issue or patch from the Radicle CLI.

So when a node you added signs an issue or patch change with your Radicle CLI's private key, `rad carry` copies it from that node's namespace into yours with `git push rad`, as a fast-forward of your ref. Once the service runs, that includes every such change the node signed before you added it. A node that fetches only the delegates and the nodes it follows will then see it in repositories you are a delegate of, and elsewhere if it follows you.

A patch change that holds a merge `rad carry` has not pushed waits until `rad carry` pushes that merge. A change a carrier makes to a patch after merging it, before it has fetched the merge `rad carry` pushed, will be copied only with that node's next change to the patch. If `rad carry` refused that merge, or `add` set it aside, nothing later on that patch is copied, and `rad carry status` marks the patch `!`.

An issue or patch whose history here and a carrier's, or two carriers', have diverged, as when you also changed it from the Radicle CLI in the meantime, is not copied, and `rad carry status` marks it `!`. It stays held until a carrier that has fetched every other side changes it. A change to it from the Radicle CLI would clear it too, but would publish as yours, for good, every change of yours on it that this computer holds, whichever node signed it, so first check that `rad carry report` names none on it, and that no paused node and no device of yours you never added has changed it.

These are not copied, and `rad carry status` marks each `!`:

- A node's redaction or edit of a title, comment, revision or review of yours it did not make itself.
- Doing the same thing twice from one node, such as adding a reaction, taking it back and adding it again, or anything else that repeats a change of yours already in your namespace or in the namespace of a node you added.

While one is held, nothing that node writes later on that issue or patch is copied. A change to it from the Radicle CLI would publish each as yours, even after you report the node.

Nothing a reported or never added node signed with your Radicle CLI's private key is copied, nor what a paused or removed node signed while it stays so. A node is paused when another node of yours publishes a stop request for it (see [If you lose a phone](#if-you-lose-a-phone)). Once `rad carry add` lifts the pause or adds the node again, everything it signed meanwhile will be copied, except a merge your default branch lacks, which `add` sets aside so that `rad carry` never pushes it to your default branch. The next merge `rad carry` pushes of that patch will take it into your history, where heartwood ignores it while your default branch lacks its commit.

`rad carry log` says why for each change it leaves out, once per start.

## Running in the background

`rad carry` pushes and copies only while the Radicle CLI's node runs, and pushes what waited once the node answers again.

`rad carry service install` needs systemd. Anywhere else, run `rad carry run` from your own service manager.

`rad carry service install` ties the service to heartwood's user unit `radicle-node.service` when that unit is enabled and running, so the two start and stop together. Otherwise the service starts at every login and waits while the node is down, which suits a node started with `rad node start`. Run `rad carry service install` again after you enable or disable `radicle-node.service`, or after you start it if it was stopped at install, so the service follows.

`rad carry` reads your Radicle CLI's private key as `rad` does, from an ssh agent holding it or from `RAD_PASSPHRASE`. If the service cannot reach your agent, `rad carry service install` prints the command that passes it in.

<details>
<summary>Push before you log in</summary>

To push before you log in, for example after a reboot with lingering on, give the service your passphrase as an encrypted credential. It needs systemd 256 or newer, and anything that runs as you can still decrypt it, so it is your call:

```sh
systemd-ask-password -n 'Radicle passphrase:' | systemd-creds encrypt --user --name=rad-passphrase - ~/.config/rad-carry/passphrase.cred
systemctl --user edit rad-carry
```

and in the editor, with the path `systemctl --user cat rad-carry` shows on its `ExecStart` line:

```ini
[Service]
LoadCredentialEncrypted=rad-passphrase:%h/.config/rad-carry/passphrase.cred
ExecStart=
ExecStart=/bin/sh -c 'RAD_PASSPHRASE="$$(cat "$$CREDENTIALS_DIRECTORY/rad-passphrase")" exec /path/to/rad-carry run'
```

To undo it, run `systemctl --user revert rad-carry`, then `rad carry service install` again, and delete `~/.config/rad-carry/passphrase.cred`.

</details>

## If you lose a phone

Don't stress, you are most likely fine. A lost phone is locked and its storage encrypted, and anyone who got past that would still need your Radicle CLI's private key to sign a merge. A carrier node keeps its copy of that key encrypted once you protect it with a passkey or a passphrase.

If you never protected that key on the carrier, treat your Radicle CLI's private key as exposed. `rad carry report` stops what `rad carry` would push or copy, not what a finder signs elsewhere with your Radicle CLI's private key and publishes.

Report it anyway, before anything else, because an added carrier can ask for a fast-forward of your default branch to any commit a patch's newest revision names. `rad carry report <NID>` stops a lost carrier for good, for everything it signed before and after, and works with the node stopped. What was already copied into your namespace stays published, as a change others fetched cannot be pulled back. `rad carry report` lists each issue and patch where the node signed changes as you that your namespace lacks.

`rad carry report` blocks the node and publishes a final report in every repository you are a delegate of, so your other nodes will stop trusting it too. A report does not take the node off the allow list of a private repository, so `rad carry report` prints, for each one whose identity lets that node read it, the `rad id update` command that does.

`rad carry rm <NID>` is for a node you wiped yourself.

Another node of yours can pause a lost one from afar, by publishing a stop request. `rad carry` has no command for it, and [docs/formats.md](docs/formats.md) gives the format a client writes. `rad carry` will then push and copy nothing that node signed until you report it or `rad carry add` it again. [SECURITY.md](SECURITY.md) has the rest.

## Formats

`rad carry` reads and writes three small formats, which only a client holding your Radicle CLI's private key can write: a node stamp in each change, which names the node that made it and is signed with that node's private key, a stop request or a final report under `refs/carry/hold/<NID>`, and a takeover notice under `refs/carry/takeover`, which says another node of yours plans to take over writing or move you to a new identity, and which `rad carry` only shows.

Each has a version. A reader that meets a version it does not know never loosens anything. A stamp it cannot read makes the merge wait, and a pause or report it cannot read still pauses the node its ref name gives. [docs/formats.md](docs/formats.md) gives every field, and the files `rad carry` keeps in `<RAD_HOME>/carry/`.

## Development

```sh
just check    # cargo fmt --check, the SECURITY.md audit map, the naming, message, shellcheck and cross-file pin checks, the README examples check, clippy, then the tests: what CI runs, in that order
just integration [scratch dir]   # tests/two_nodes.sh: six local nodes on 127.0.0.1, merges carried, pushed, refused and waiting, about ten minutes
```

[CONTRIBUTING.md](CONTRIBUTING.md) covers the rest of the workflow, including refreshing Grove's case list in [tests/fixtures/](tests/fixtures/).

## Support

If this tool is useful to you:

- 💛 Chip in with a [donation](https://maninak.com/donate).
- 🌱 `rad seed rad:z2vj8AW1HqtMjqPBxTT85NJHKys1P` to keep a copy on the network, and ⭐ star it on [GitHub](https://github.com/maninak/radicle-carry).

## License

MIT OR Apache-2.0, at your option. Bundle it, fork it, repackage it, vendor it into a distribution. The Recursive font in [docs/fonts/](docs/fonts/) and embedded in [docs/how-it-works.svg](docs/how-it-works.svg) is under the SIL OFL 1.1, see [docs/recursive-OFL.txt](docs/recursive-OFL.txt).

---

[![A radicle.tools artifact - homegrown apps and tools for Radicle](https://radicle.tools/badge/artifact.svg)](https://radicle.tools)

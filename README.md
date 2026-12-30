# radicle-carry

[![Support maninak](https://img.shields.io/badge/Support-Donate-F6C915)](https://maninak.com/donate)

[![version](https://img.shields.io/github/v/release/maninak/radicle-carry?sort=semver&label=version&color=44CC11)](https://github.com/maninak/radicle-carry/releases/latest)
[![License: MIT OR Apache-2.0](https://img.shields.io/badge/license-MIT%20OR%20Apache--2.0-orange.svg)](#license)
[![Rust](https://img.shields.io/badge/rust-000000.svg?logo=rust&logoColor=white)](./Cargo.toml)
[![Seeds on Radicle](https://stats.radicle.at/repos/rad:z2vj8AW1HqtMjqPBxTT85NJHKys1P.svg)](https://stats.radicle.at/repos/rad:z2vj8AW1HqtMjqPBxTT85NJHKys1P)
[![radicle.tools artifact](https://img.shields.io/badge/radicle.tools-artifact-ff1aff?labelColor=15161c)](https://radicle.tools)

**Auto-push carrier-signed changes to the Radicle network from your Radicle CLI's node. `rad carry`.**

A carrier node, such as [Grove](https://radicle.tools/grove) on your phone or laptop, can sign changes with your Radicle CLI's private key, but that alone does not advance your default branch. `rad carry` runs beside the Radicle CLI's node, e.g. on your laptop, sees a change a carrier signed once the Radicle CLI's node has fetched it, checks it, and pushes it with heartwood's own `git push rad`, all without you having to do it manually.

📖 **[Multi-Device Identities for Radicle](https://maninak.com/blog/multi-device-identities-for-radicle/)** explains how your phone and computers become one identity, what happens when you merge from any of them, and what to do if one is stolen.

```sh
rad carry add <your carrier NID> --name chrome-phone # add the carrier and follow its NID
rad carry service install                                # run it as a systemd user unit
rad carry                                                # what was pushed, what waits and why
```

`<your carrier NID>` is the carrier's Node ID (`z6Mk…`), which the carrier shows for its own node. If the carrier runs the Radicle CLI, `rad self --nid` on the carrier prints it.

## Install

Put `rad-carry` on your `PATH` so `rad carry` finds it. It also needs `rad`, `radicle-node` and `git-remote-rad` on `PATH`.

<details>
<summary><b>Debian, Ubuntu and derivatives</b></summary>

```sh
curl -fsSL https://apt.radicle.tools/pubkey.asc | sudo tee /etc/apt/keyrings/radicle-tools.asc > /dev/null &&
echo "deb [signed-by=/etc/apt/keyrings/radicle-tools.asc] https://apt.radicle.tools stable main" | sudo tee /etc/apt/sources.list.d/radicle-tools.list > /dev/null &&
sudo apt update &&
sudo apt install radicle-carry
```

Updates arrive through `apt upgrade`. After one, run `systemctl --user restart rad-carry`, because the service keeps running the old version until then. The package also installs the man page and the bash, zsh and fish completions for `rad-carry`.

</details>

<details>
<summary><b>NixOS</b></summary>

```nix
inputs.rad-carry.url = "github:maninak/radicle-carry";
```

`rad-carry.packages.<system>.default` is the tool, with its man page and completions. With nixpkgs 26.05 or later and a node that `services.radicle` runs, add `rad-carry.nixosModules.default`, set `services.radicle.carry.enable = true;`, and add a carrier with `sudo rad-carry-system add <your carrier NID> --name chrome-phone`. [docs/nixos.md](docs/nixos.md) covers the flake input, credentials, turning it off and reporting a lost carrier.

</details>

<details>
<summary><b>Prebuilt binary</b></summary>

```sh
mkdir rad-carry-download && cd rad-carry-download &&
for f in rad-carry-x86_64-unknown-linux-musl.tar.gz sha256sums.txt sha256sums.txt.sig; do
  curl -fsSLO "https://github.com/maninak/radicle-carry/releases/latest/download/$f"
done
```

Check the signed checksums with `verify.sh` from a Radicle clone, not the copy in the release, because that one comes from the same place as the binary. From the directory you downloaded into:

```sh
rad clone rad:z2vj8AW1HqtMjqPBxTT85NJHKys1P ../radicle-carry-src &&
../radicle-carry-src/packaging/release/verify.sh .
```

Once it passes, install:

```sh
tar -xzf rad-carry-x86_64-unknown-linux-musl.tar.gz &&
sudo install -m 755 rad-carry-x86_64-unknown-linux-musl/rad-carry /usr/local/bin/
```

To update, do the same again in a new directory, then restart the service if you run it: `systemctl --user restart rad-carry`.

For aarch64 Linux, macOS or FreeBSD, put `aarch64-unknown-linux-musl`, `x86_64-apple-darwin`, `aarch64-apple-darwin` or `x86_64-unknown-freebsd` in place of `x86_64-unknown-linux-musl` in each command. On FreeBSD, these commands need the `bash`, `curl` and `sudo` packages. Each tarball also has the man page and the shell completions in `generated/`. [packaging/README.md](packaging/README.md) says how to reproduce the x86_64 Linux binary.

</details>

<details>
<summary><b>Windows</b></summary>

Install it on the side where your Radicle CLI is, because it runs beside the Radicle CLI's node.

**In WSL**, install it as on Linux.

**On Windows itself**, build Radicle from source first, because it has no Windows release yet, only test installers from its CI. Then run this in PowerShell. It puts `rad-carry.exe` beside your `rad.exe`:

```powershell
Invoke-WebRequest https://github.com/maninak/radicle-carry/releases/latest/download/rad-carry-x86_64-pc-windows-msvc.zip -UseBasicParsing -OutFile rad-carry-x86_64-pc-windows-msvc.zip
Expand-Archive rad-carry-x86_64-pc-windows-msvc.zip . -Force
Copy-Item rad-carry-x86_64-pc-windows-msvc\rad-carry.exe (Split-Path (Get-Command rad).Source)
```

- `rad carry service install` needs systemd, so start it with `rad carry run` in a terminal and leave it open. Stop it before you update.
- To check the download, do this before the `Copy-Item` line: put `sha256sums.txt` and `sha256sums.txt.sig` from the [release page](https://github.com/maninak/radicle-carry/releases/latest) in the same folder as the `.zip`, then run `verify.sh` in Git Bash, as under Prebuilt binary.

</details>

<details>
<summary><b>From source</b></summary>

```sh
cargo install --locked radicle-carry
```

Keep `--locked`, because the lock file is copied from heartwood's, and without it `cargo` picks different crates. To build a checkout instead:

```sh
rad clone rad:z2vj8AW1HqtMjqPBxTT85NJHKys1P   # or git clone https://github.com/maninak/radicle-carry
cd radicle-carry
cargo install --locked --path .
```

</details>

<details>
<summary><b>Tab completion</b></summary>

The Debian package and the Nix flake install completions already. Everywhere else, run the line for your shell.

bash:

```sh
rad-carry completions bash | sudo tee /etc/bash_completion.d/rad-carry > /dev/null
```

zsh, which needs `compinit` to run earlier in `~/.zshrc`:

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
rad carry add <NID> [--name <name>]  # add a carrier by its Node ID (NID) and follow it
rad carry rm <NID>                   # remove a node you wiped, and unfollow it unless you followed it before add
rad carry report <NID>               # report a lost or stolen node: final, refuses all it ever signed
rad carry list                       # the nodes you added, and which are paused or reported
rad carry status                     # the service and node, then the merges waiting, won't be pushed, errors and done (the default)
rad carry status --clear             # clear the ✗ rows that say a push published a change none of your added, unpaused nodes chose
rad carry log                        # every push and every error, newest last
rad carry run                        # push merges and copy what carriers signed on issues and patches, until stopped (what the service runs)
rad carry service install|uninstall  # the systemd user unit
```

A bare `rad carry` prints the status and never pushes anything.

`rm`, `report`, `list` and `status` work with the Radicle CLI's node stopped, and `add` needs it running. What needs that node is queued until it starts.

Exit codes: 0 success, 1 failure, 2 usage error, 3 when you are needed, and the output says for what.

### Example output

`rad carry status`:

![rad carry status, in colour](docs/example-status.svg)

`rad carry log`:

![rad carry log, in colour](docs/example-log.svg)

## How it works

![How rad carry works: you merge a patch in Grove, your carrier, in a phone or laptop browser. Grove signs the merge with your Radicle CLI's private key, but Grove cannot advance the default branch without rad carry. Seed nodes replicate the merge to the Radicle CLI's node on your computer, and rad carry checks it against the rules below, then runs git push rad. The default branch advances and is announced to the other nodes seeding the repository. If a merge waits or is refused, rad carry status says why.](docs/how-it-works.svg)

`rad carry` pushes a merge only when all of these pass, in this order:

1. It is signed with your Radicle CLI's private key, records the Node ID of a node you added, and carries a signature made with that node's own private key. A merge from a node you never added waits until you add it, and one from a node you removed or reported is refused.
2. The patch is open or a draft, and targets the default branch.
3. The merged revision is the patch's latest revision by its author or by you.
4. The merge names that revision's head, and your identity may advance the default branch.
5. The push is a fast-forward of your default branch.
6. The first time `rad carry` pushes an author's code in a repository, it waits until you merge it from another node too, or for a day. After that, merges of that author's code don't wait for this, and neither does code by another delegate. A revision of your own merged from the node that pushed it always waits the same way.
7. The push takes nothing with it that `rad carry` cannot vouch for. While a patch the push touches has a change of yours that no added, unpaused node chose, or one this computer cannot verify, the merge waits and `rad carry status` names the patch and the change.

[SECURITY.md](SECURITY.md#the-merge-rule-in-full) gives each rule in full.

A merge that is not ready yet is retried. One that fails a check is refused. `rad carry` pushes only to repositories the Radicle CLI's node seeds with scope `all`, as `rad init` sets them, and for any other it names `rad seed <rid> --scope all`.

### Comments, reviews and issues

`rad carry` copies into your namespace each issue or patch change that a node you added signs with your Radicle CLI's private key, also those it signed before you added it. Nodes that fetch only the repository's delegates and the nodes they follow then see it too, in repositories you are a delegate of, and elsewhere if they follow you.

It copies nothing that a node you reported, paused, removed or never added signed. `rad carry status` or `rad carry log` names what it does not copy, and [SECURITY.md](SECURITY.md#when-rad-carry-does-not-copy-a-change) lists each case.

An issue or patch whose history has diverged, as when you changed it on a carrier and from the Radicle CLI in the meantime, is not copied until a carrier that has fetched every other side changes it. A change to it from the Radicle CLI would clear it too, but it would publish as yours, for good, every change of yours on it that this computer has, whichever node signed it. Before that, check that `rad carry status` and `rad carry log` name nothing else on it that `rad carry` did not copy.

## Running in the background

`rad carry` pushes and copies only while the Radicle CLI's node runs. `rad carry service install` needs systemd. In WSL, keep a terminal open, because WSL can stop once you close the last one, and `rad carry` stops with it, even as a service. Without systemd there, use `rad carry run`. On Windows without WSL, keep your Radicle home in your user folder, so other accounts cannot read what `rad carry` stores there. Anywhere else, run it from your own service manager.

`rad carry service install` ties the service to heartwood's user unit `radicle-node.service` when that unit is enabled and running. Run it again after you enable or disable that unit, and after you start it if it was stopped when you installed.

`rad carry` reads your Radicle CLI's private key as `rad` does, from an ssh agent that has it or from `RAD_PASSPHRASE`. If the service cannot reach your agent, `rad carry service install` prints the command that passes it in. To push before you log in, as after a reboot with lingering on, see [docs/push-before-login.md](docs/push-before-login.md).

### After you restore a backup

Restore with [`rad backup`](https://github.com/maninak/radicle-backup) 0.7.0 or newer. It installs the copy that has more of your work and names each repository you still have to check. [Step 4 of its RESTORE.md](https://github.com/maninak/radicle-backup/blob/master/assets/RESTORE.md#4-before-you-start-the-node-or-write-in-a-repository) shows how to check one.

If you restored your home another way, check every repository as in that step before you start its node or `rad carry`. If the restored copy lacks changes you made after the backup, the next change signed there, even by the node itself, forks your sigrefs (the signed list of what you publish) for good, and seeds then refuse your later changes.

If you reported a node after the backup was made, run `rad carry report <NID>` again before you start `rad carry`. The restored copy does not know of that report.

After each start of the node or of `rad carry`, before `rad carry` first writes in a public repository, it asks your seeds for newer work of yours, and writes nothing there while one has some or has not answered. It does not stop what the node, `rad` or `git push` sign. It can't ask about a private repository, so check those as above. If your config names no seed, `rad carry` can't check before a push or a copy ([what to do](docs/after-a-restore.md#what-it-cant-check)).

Before you start the node, read [what `rad carry` can't check](docs/after-a-restore.md#what-it-cant-check) if you use a `node.connect` node that is often off, or rolled back a virtual machine. The same page says what to do when `rad carry` names a seed.

## If a device is lost or stolen

Don't stress, you are most likely fine. A locked phone's storage is encrypted, and so is a laptop's if you turned on disk encryption. Anyone who gets past that still needs your Radicle CLI's private key to sign a merge. A carrier node keeps its copy of that key encrypted once you protect it with a passkey or a passphrase.

If you never protected that key on the carrier, treat your Radicle CLI's private key as exposed. `rad carry report` stops what `rad carry` would push or copy, not what a finder signs elsewhere with your Radicle CLI's private key and publishes. The way out is moving to a new identity (see [SECURITY.md](SECURITY.md#what-it-does-not-protect-against)).

A report you make with `rad carry report` is public and permanent. It is published in every repository you are a delegate of, and `rad carry add` refuses that node from then on, so a device you find again needs a new carrier node. Whether or not you protected the key, report a lost carrier first, because until then it can still ask `rad carry` to push. `rad carry report <NID>` stops a lost carrier for good, for everything it signed before and after. What was already copied into your namespace stays published.

The report waits while one of your seeds has newer work of yours or has not answered yet, and `rad carry report` and `rad carry status` say when it is not out. Until it is, report the node on your other nodes too. [docs/after-a-restore.md](docs/after-a-restore.md) says what to do about that seed, or when the report still doesn't get out.

`rad carry report` also blocks the node, and makes your other nodes stop trusting it too. It does not take the node off the allow list of a private repository, so run the `rad id update` command it prints for each of those.

`rad carry rm <NID>` is for a node you wiped yourself.

Grove on another device can pause a lost one from afar. `rad carry` will then push and copy nothing that node signed until you report it or `rad carry add` it again. Adding it again copies into your namespace everything it signed while paused, so add back only a node whose changes you have all seen.

## Formats

[docs/formats.md](docs/formats.md) specifies the formats other clients can use to work with `rad carry`.

## Development

```sh
just check    # cargo fmt --check, the SECURITY.md audit map, the naming, message, shellcheck and cross-file pin checks, the README examples check, clippy, then the tests: what CI runs, in that order
just integration [scratch dir]   # tests/two_nodes.sh: six local nodes on 127.0.0.1, merges carried, pushed, refused and waiting, about 25 minutes
```

[CONTRIBUTING.md](CONTRIBUTING.md) covers the rest of the workflow.

## Support

If this tool is useful to you:

- 💛 Chip in with a [donation](https://maninak.com/donate).
- 🌱 `rad seed rad:z2vj8AW1HqtMjqPBxTT85NJHKys1P` to keep a copy on the network, and ⭐ star it on [GitHub](https://github.com/maninak/radicle-carry).
- 🗣️ Tell someone who still uses an identity per device and signs as myself and myself-laptop.

## License

MIT OR Apache-2.0, at your option. Bundle it, fork it, repackage it, vendor it into a distribution. The Recursive font in [docs/fonts/](docs/fonts/) and embedded in [docs/how-it-works.svg](docs/how-it-works.svg) is under the SIL OFL 1.1, see [docs/recursive-OFL.txt](docs/recursive-OFL.txt).

---

[![A radicle.tools artifact - homegrown apps and tools for Radicle](https://radicle.tools/badge/artifact.svg)](https://radicle.tools)

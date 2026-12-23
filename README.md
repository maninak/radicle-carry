# radicle-carry

[![Support maninak](https://img.shields.io/badge/Support-Donate-F6C915)](https://maninak.com/donate)

[![version](https://img.shields.io/github/v/release/maninak/radicle-carry?sort=semver&label=version&color=44CC11)](https://github.com/maninak/radicle-carry/releases/latest)
[![License: MIT OR Apache-2.0](https://img.shields.io/badge/license-MIT%20OR%20Apache--2.0-orange.svg)](#license)
[![Rust](https://img.shields.io/badge/rust-000000.svg?logo=rust&logoColor=white)](./Cargo.toml)
[![rad: - z2vj8AW1HqtMjqPBxTT85NJHKys1P](https://img.shields.io/static/v1?label=rad%3A&message=z2vj8AW1HqtMjqPBxTT85NJHKys1P&color=6666FF&cacheSeconds=64800)](https://app.radicle.at/nodes/seed.radicle.at/rad:z2vj8AW1HqtMjqPBxTT85NJHKys1P)
[![radicle.tools artifact](https://img.shields.io/badge/radicle.tools-artifact-ff1aff?labelColor=15161c)](https://radicle.tools)

**Auto-push carrier-signed changes to the Radicle network from your Radicle CLI's node. `rad carry`.**

A carrier node, such as [Grove](https://radicle.tools/grove) on your phone or laptop, can sign changes with your Radicle CLI's private key, but that alone does not move your default branch forward. `rad carry` runs beside the Radicle CLI's node, e.g. on your laptop, sees a change a carrier signed once the Radicle CLI's node has fetched it, checks it, and pushes it with heartwood's own `git push rad`, all without you having to do it manually.

```sh
rad carry add <your carrier NID> --name chrome-phone # add the carrier and follow its NID
rad carry service install                                # run it as a systemd user unit
rad carry                                                # what was pushed, what waits and why
```

`<your carrier NID>` is the carrier's Node ID (`z6Mk…`), which the carrier shows for its own node. If the carrier runs the Radicle CLI, `rad self --nid` on the carrier prints it.

## Install

Put `rad-carry` on your `PATH` so `rad carry` finds it. It also needs `rad`, `radicle-node` and `git-remote-rad` on `PATH`, at Radicle 1.10.3, the release that ships `radicle` crate 0.25.1, which [Cargo.toml](Cargo.toml) pins. Other Radicle releases are untested, and one that changes what a push does needs a new release of `rad carry`.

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

Every release ships `sha256sums.txt` and its signature. Check them with `verify.sh` from a Radicle clone, not the copy in the release, because the script trusts the `allowed_signers` file beside it, and the release copy comes from the same place as the binary. From the directory you downloaded into:

```sh
rad clone rad:z2vj8AW1HqtMjqPBxTT85NJHKys1P ../radicle-carry-src &&
../radicle-carry-src/packaging/release/verify.sh .
```

Once it passes, install:

```sh
tar -xzf rad-carry-x86_64-unknown-linux-musl.tar.gz &&
sudo install -m 755 rad-carry-x86_64-unknown-linux-musl/rad-carry /usr/local/bin/
```

For aarch64 Linux or macOS, put `aarch64-unknown-linux-musl`, `x86_64-apple-darwin` or `aarch64-apple-darwin` in place of `x86_64-unknown-linux-musl` in each command. Each tarball also holds the man page and the shell completions in `generated/`. The x86_64 Linux binary is reproducible, the others not yet proven so, and [packaging/README.md](packaging/README.md) says how to check it.

</details>

<details>
<summary><b>From source</b></summary>

```sh
cargo install --locked radicle-carry
```

`--locked` matters because the lock file is copied from heartwood's, and an unlocked resolve picks different crates. To build a checkout instead:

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

`rm`, `report`, `list` and `status` work with the Radicle CLI's node stopped, and `add` needs it running. What needs that node is queued and will run when it starts, before anything is pushed. Only the publishing of a report can come later, as it waits for your seeds that have the repository to answer.

Exit codes: 0 success, 1 failure, 2 usage error, 3 when you are needed:

- `rad carry status` shows a `!` or `✗`.
- `rad carry report` lists a private repository the reported node can still read, a revision it pushed that is still open, or a change it signed as you that your namespace lacks.
- `rad carry service install` finishes but the service cannot reach your ssh-agent.

### Example output

`rad carry status` shows what waits, what was refused and what was pushed:

![rad carry status, in colour](docs/example-status.svg)

`rad carry log` keeps a line each time a merge changes state:

![rad carry log, in colour](docs/example-log.svg)

## How it works

![How rad carry works: you merge a patch in Grove, your carrier, in a phone or laptop browser. Grove signs the merge with your Radicle CLI's private key, but Grove cannot move the default branch without rad carry. Seed nodes replicate the merge to the Radicle CLI's node on your computer, and rad carry checks it against the rules below, then runs git push rad. The default branch moves and is announced to the other nodes seeding the repository. If a merge waits or is refused, rad carry status says why.](docs/how-it-works.svg)

`rad carry` pushes a merge only when all of these pass, in this order:

1. It is signed with your Radicle CLI's private key and stamped by a node you added (a stamp is that node's own signature on the change, made with its node key). A merge from a node you never added waits until you add it, and one from a node you removed or reported is refused.
2. The patch is open or a draft, and targets the default branch.
3. The merged revision is the patch's newest, by its author or by you.
4. The merge names that revision's head, and your identity may move the default branch.
5. The push is a fast-forward of your default branch.
6. Code that needs a second node, such as your own revision merged from the node that pushed it, waits until another node of yours merges it too, or until a day has passed.
7. Nothing rides along that `rad carry` cannot vouch for. While a patch the push touches has a change of yours that no added, unpaused node chose (for paused, see [If you lose a phone](#if-you-lose-a-phone)), or one this computer cannot verify, the merge waits and `rad carry status` names the patch and the change.

[SECURITY.md](SECURITY.md#the-merge-rule-in-full) gives each rule in full.

A merge that is not ready yet waits and is retried. One that fails a check is refused, and `rad carry status` lists it under Won't be pushed. `rad carry` pushes only to repositories the Radicle CLI's node seeds with scope `all`, as `rad init` sets them, and for any other it names `rad seed <rid> --scope all`.

### Comments, reviews and issues

A carrier publishes what it signs under its own NID, and a node that ran `rad clone` fetches only the repository's delegates and the nodes it follows. Such a node would not see an issue you opened on your phone, or a comment you wrote there, until you next changed that issue or patch from the Radicle CLI.

So when a node you added signs an issue or patch change with your Radicle CLI's private key, `rad carry` copies it from that node's namespace into yours with `git push rad`, as a fast-forward of your ref. Once the service runs, that includes every such change the node signed before you added it. A node that fetches only the delegates and the nodes it follows will then see it in repositories you are a delegate of, and elsewhere if it follows you.

It copies nothing a node you reported or never added signed, nor what a paused or removed node signed while it stays so. What it does not copy, such as a node's edit of your work that another node wrote, `rad carry status` marks `!`, and [SECURITY.md](SECURITY.md#what-the-copy-holds-back) lists each case.

An issue or patch whose history here and a carrier's, or two carriers', have diverged, as when you also changed it from the Radicle CLI in the meantime, is not copied, and `rad carry status` marks it `!`. That lasts until a carrier that has fetched every other side changes it. A change to it from the Radicle CLI would clear it too, but it would publish as yours, for good, every change of yours on it that this computer has, whichever node signed it. Before that, check that `rad carry status` lists nothing else on it that `rad carry` does not copy, apart from the diverged history itself, and that `rad carry log` names no change on it that `rad carry` left out. The log says why for each change it leaves out, once per start.

## Running in the background

`rad carry` pushes and copies only while the Radicle CLI's node runs, and pushes what waited once that node answers again.

`rad carry service install` needs systemd. Anywhere else, run `rad carry run` from your own service manager.

`rad carry service install` ties the service to heartwood's user unit `radicle-node.service` when that unit is enabled and running, so the two start and stop together. Otherwise the service starts at every login and waits while the Radicle CLI's node is down, which suits a node started with `rad node start`. Run `rad carry service install` again after you enable or disable `radicle-node.service`, or after you start `radicle-node.service` if it was stopped when you installed, so the service follows.

After you restore a backup of the Radicle CLI's node, read [After you restore a backup](#after-you-restore-a-backup) before you start that node or `rad carry`.

`rad carry` reads your Radicle CLI's private key as `rad` does, from an ssh agent holding it or from `RAD_PASSPHRASE`. If the service cannot reach your agent, `rad carry service install` prints the command that passes it in. To push before you log in, as after a reboot with lingering on, see [docs/push-before-login.md](docs/push-before-login.md).

### After you restore a backup

The Radicle CLI's node never fetches your own changes into a repository it already has. So if you changed a repository after the backup, the restored copy stays behind, and the next change signed on it splits your history for good. Seeds then refuse your later changes.

Restore with [`rad backup`](https://github.com/maninak/radicle-backup) 0.6.2 or newer. It compares each repository with your seeds, installs the copy that has more of your work, and names each repository you still have to check. [Step 4 of its RESTORE.md](https://github.com/maninak/radicle-backup/blob/master/assets/RESTORE.md#4-before-you-start-the-node-or-write-in-a-repository) shows how to check one. Run `export RAD_HOME=~/.radicle` before it, with the path of the home you restored.

`rad carry` cannot make that comparison. If you restored your home another way, do not start its node or `rad carry` before you check each repository as in that step.

As a second net, `rad carry` writes nothing in a repository while one of your seeds, in `preferredSeeds` or `node.connect` of your `config.json`, is known to have newer work of yours than this computer, and `rad carry status` names that seed. A report also waits until each of those seeds known to have the repository has answered. If your config names no seed, as `rad auth` leaves it since heartwood 1.10.3, pushes and copies are not checked at all, and a report needs only one node that answers. So add a seed you use to `preferredSeeds`. The check can miss newer work, because it knows at most what a seed announced since this node last ran, and on a home restored without `node.db` it cannot know of a seed that is down. Only the check above is sure.

When `rad carry` says a seed has newer work of yours:

1. If you never restored a backup and run one node with that private key, a stolen node may have it. Report the stolen node (see [If you lose a phone](#if-you-lose-a-phone)). Its report stays queued here, and so does everything else in that repository. Your Radicle CLI's private key is exposed, so move to a new identity, and report the node on each of your other nodes yourself.
2. Otherwise stop `rad carry` and the Radicle CLI's node. If another computer runs a node with the same private key, stop that one for good. Check the repository as in [step 4 of RESTORE.md](https://github.com/maninak/radicle-backup/blob/master/assets/RESTORE.md#4-before-you-start-the-node-or-write-in-a-repository), with the named seed first. Then start the node and `rad carry` again.
3. If `rad carry` then still names that seed, write nothing in the repository and do step 2 again. If it names the seed once more after the check said KEEP a second time, or after you put that seed's own copy in place, the seed announces a split or false history. Only then take it out of `preferredSeeds` and `node.connect` in your `config.json`, and restart the node and `rad carry`. Your work in every repository can then stop reaching that seed, so if it was your only one, put another in its place.

## If you lose a phone

Don't stress, you are most likely fine. A lost phone is locked and its storage encrypted, and anyone who got past that would still need your Radicle CLI's private key to sign a merge. A carrier node keeps its copy of that key encrypted once you protect it with a passkey or a passphrase.

If you never protected that key on the carrier, treat your Radicle CLI's private key as exposed. `rad carry report` stops what `rad carry` would push or copy, not what a finder signs elsewhere with your Radicle CLI's private key and publishes. The way out is moving to a new identity (see [SECURITY.md](SECURITY.md#what-it-does-not-protect-against)).

A report is public and permanent. It publishes a final report in every repository you are a delegate of, and `rad carry add` refuses that node from then on, so a found phone needs a new carrier node. Whether or not you protected the key, report a lost carrier first, because an added carrier can ask for a fast-forward of your default branch to any commit a patch's newest revision names. `rad carry report <NID>` stops a lost carrier for good, for everything it signed before and after, and works with the Radicle CLI's node stopped. What was already copied into your namespace stays published, as a change others fetched cannot be pulled back. `rad carry report` lists each issue and patch where the node signed changes as you that your namespace lacks.

Where a seed has newer work of yours, or has the repository and has not answered yet, the report waits, and `rad carry status` names that seed. Until then, report the node on your other nodes too. If that seed is gone for good, check the repository as in [After you restore a backup](#after-you-restore-a-backup), then take the seed out of `preferredSeeds` and `node.connect`, put another in its place, and restart the node.

`rad carry report` also blocks the node, and its final report makes your other nodes stop trusting it too. A report does not take the node off the allow list of a private repository, so `rad carry report` prints the `rad id update` command that removes it, for each private repository whose identity lets that node read it.

`rad carry rm <NID>` is for a node you wiped yourself.

Grove on another device can pause a lost one from afar by publishing a stop request, once its Labs multi-device features are on. `rad carry` has no command for it ([docs/formats.md](docs/formats.md) specifies the format for other clients). `rad carry` will then push and copy nothing that node signed until you report it or `rad carry add` it again. Adding it again copies into your namespace everything it signed while paused, so add back only a node whose changes you have all seen. [SECURITY.md](SECURITY.md) has the rest.

## Formats

Node stamps, stop requests, final reports and takeover notices, and the files `rad carry` keeps in `<RAD_HOME>/carry/`, are specified in [docs/formats.md](docs/formats.md).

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
- 🗣️ Tell someone who still uses an identity per device and signs as myself and myself-laptop.

## License

MIT OR Apache-2.0, at your option. Bundle it, fork it, repackage it, vendor it into a distribution. The Recursive font in [docs/fonts/](docs/fonts/) and embedded in [docs/how-it-works.svg](docs/how-it-works.svg) is under the SIL OFL 1.1, see [docs/recursive-OFL.txt](docs/recursive-OFL.txt).

---

[![A radicle.tools artifact - homegrown apps and tools for Radicle](https://radicle.tools/badge/artifact.svg)](https://radicle.tools)

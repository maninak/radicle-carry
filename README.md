# rad-carry

[![Support maninak](https://img.shields.io/badge/Support-Donate-F6C915)](https://maninak.com/donate)

<!-- Until the repository is published, the version badge finds no release and the rad: badge holds a placeholder. Put the RID in both rad: spots at `rad init`. -->
[![version](https://img.shields.io/github/v/release/maninak/rad-carry?sort=semver&label=version&color=44CC11)](https://github.com/maninak/rad-carry/releases/latest)
[![License: MIT OR Apache-2.0](https://img.shields.io/badge/license-MIT%20OR%20Apache--2.0-orange.svg)](#license)
[![Rust](https://img.shields.io/badge/rust-000000.svg?logo=rust&logoColor=white)](./Cargo.toml)
[![rad: - not yet published](https://img.shields.io/static/v1?label=rad%3A&message=not%20yet%20published&color=6666FF&cacheSeconds=64800)](https://app.radicle.at/nodes/seed.radicle.at)
[![radicle.tools artifact](https://img.shields.io/badge/radicle.tools-artifact-ff1aff?labelColor=15161c)](https://radicle.tools)

**A handy Radicle helper that takes the changes you signed on your carrier nodes and pushes them to the Radicle network from your Radicle CLI's node. Useful once you've set up the carrier-writer Multi-Device Identity scheme. `rad carry`.**

A carrier node, such as Grove on your phone, can sign changes with your key, but it does not move your default branch. Only a node that holds your full repository and is online can push it. `rad carry` runs beside the Radicle CLI's node on your laptop, sees a change a carrier signed when the node fetches it, checks it, and pushes it with heartwood's own `git push rad`. Today the changes it pushes are patch merges.

```sh
rad carry add z6Mk<your carrier's NID> --name Pixel      # list the carrier and follow its NID
rad carry service install                                # run it as a systemd user unit
rad carry                                                # what landed, what waits and why
```

## Install

### From source

```sh
cargo install --locked --path .
```

`rad` runs it as `rad carry`, because it runs any `rad-<name>` on `PATH` as `rad <name>`. `rad`, `radicle-node` and `git-remote-rad` have to be on `PATH`, at the Radicle release the `radicle` crate is pinned to (`Cargo.toml`).

<!-- Debian, Ubuntu, prebuilt binaries and Homebrew join here once release.yml has published a version. The pipelines in .github/workflows and packaging/ build them already. -->

### On NixOS

For a node that nixpkgs' `services.radicle` runs, the flake's NixOS module runs `rad carry` beside it as `services.radicle.carry`. It needs nixpkgs 26.05 or later, and older releases fail the build with a message that says so:

```nix
{
  # TODO: the repository is not decided. Set this URL before the first publication.
  inputs.rad-carry.url = "github:maninak/rad-carry"; # add /v<version> to pin a release
  inputs.rad-carry.inputs.nixpkgs.follows = "nixpkgs"; # drop this line to build the pinned, reproducible binary

  outputs = { nixpkgs, rad-carry, ... }: {
    nixosConfigurations.seed = nixpkgs.lib.nixosSystem {
      system = "x86_64-linux";
      modules = [
        rad-carry.nixosModules.default
        {
          # your node's existing settings, which the carry service needs
          services.radicle = { enable = true; publicKey = "ssh-ed25519 AAAA..."; };
          services.radicle.carry.enable = true;
        }
      ];
    };
  };
}
```

The service `rad-carry.service` runs as the `radicle` user with `RAD_HOME=/var/lib/radicle`, and starts and stops with `radicle-node.service`. The node reads its private key from a systemd credential, never from its home, so the service is handed the same credential. A passphrase on the key works the same way. The service gets the node's passphrase credential (`dev.radicle.node.passphrase`, or the name `services.radicle.privateKeyPassphrase` sets) and passes it to `rad-carry` as `RAD_PASSPHRASE`. With no such credential the key is taken as unencrypted, and an encrypted one then makes the service exit with the fix in `journalctl -u rad-carry` and retry every 30 s. `rad-carry-system` works only while the service runs. `journalctl -u rad-carry` shows what it does.

The carrier list is not part of the configuration. The module installs `rad-carry-system`, which runs `rad-carry` as the `radicle` user with that `RAD_HOME`, inside the running service, because the node's `config.json` and public key exist only there:

```sh
sudo rad-carry-system add z6Mk<your carrier's NID> --name Pixel
sudo rad-carry-system list
sudo rad-carry-system forget z6Mk<your carrier's NID>
```

`rad carry service install` is for a node you run as your own user, and refuses here. `systemctl status rad-carry` shows the service, and every hint names the NixOS command (`sudo systemctl start radicle-node`, `sudo rad-carry-system add ...`). When the service starts, and for each merge that waits on it, a key it cannot use is logged with the fix in `journalctl -u rad-carry`. `rad-carry-system status` does not judge the key itself, because it does not run with the service's passphrase. `sudo systemctl stop rad-carry` stops it only until the node next starts. To turn it off, set `services.radicle.carry.enable = false` and rebuild.

To forget a lost carrier, run this while `rad-carry.service` runs. It unlists the carrier and, unless you followed it before `add`, unfollows it at once (a block you set stays), and the service re-reads the list on every pass:

```sh
sudo rad-carry-system forget z6Mk<the lost carrier's NID>
```

If `rad-carry.service` is not running, do not start it while the node runs, because it would land a merge before the forget. Stop the node, start `rad-carry` alone (nothing in it starts the node, so the node stays down), forget, start the node, then run the unfollow command the forget printed, if it printed one, because a forget with the node down cannot unfollow:

```sh
sudo systemctl stop radicle-node
sudo systemctl start rad-carry
sudo rad-carry-system forget z6Mk<the lost carrier's NID>
sudo systemctl start radicle-node
# then the unfollow line forget printed, if any
```

The VM test (`nix/module-test.nix`) does not yet cover landing a merge under the module.

## Usage

```
rad carry add <NID> [--name <name>]   list a carrier, follow its NID, record whether it was followed already
rad carry forget <NID>                unlist it, and unfollow it unless you followed it before add
rad carry list                        the listed carriers, when each was added
rad carry status                      the service and node, then the merges waiting, won't land, went wrong and done (the default)
rad carry log                         every landing and every error, newest last
rad carry run                         land merges until stopped (what the service runs)
rad carry service install|uninstall   the systemd user unit
```

A bare `rad carry` prints the status and never lands anything.

Exit codes are 0 for success, 1 for a failure, 2 for a usage error, and 3 when `rad carry status` marks anything with `!` or `✗`, or when `rad carry service install` finishes but the service cannot reach your ssh-agent. The first line of the report carries the worst mark of everything below it. A first line marked `✓` exits 0, even when rows below it are marked `·`. A landing that went wrong keeps the exit at 3 until the next clean landing in that repository. Storage read errors show in the status only while the service is not running. While it runs they are in `rad carry log`. A script can test for the exit code.

## What it lands

A merge lands only when every one of these holds, checked in this order, on a view of the repository fetched after the merge was seen:

1. The merge was signed with your key, and a carrier you listed with `rad carry add` holds it. The list says where `rad carry` looks, not who may sign. A Merge made on a node you never listed lands once a listed carrier writes anything on that patch after it, because every change carries the ones before it. What keeps a Merge out is your key's passphrase. Until then `rad carry status` shows it as from an unlisted node.
2. The patch is open or a draft, and targets the default branch.
3. The merged revision is still there and is the newest one by the patch's author or by you.
4. The merge names that revision's head, and your key is allowed to move the default branch.
5. Your default branch is an ancestor of that commit, so the push is a fast-forward.

A merge whose commit has not arrived yet waits. A merge that fails any other check is refused, and `rad carry status` and `rad carry log` say why. It lands only in repositories your node seeds with scope `all`, as `rad init` sets them, and for any other it names `rad seed <rid> --scope all`.

The landing is one `git push rad <commit>:refs/heads/<default>`, so the Merge in the patch, the signed refs, the canonical refs and the announcement are heartwood's own. Afterwards it checks that the signed refs name the new commit, and puts an unsigned move back to its signed value while nothing else has signed since.

## When it writes

Only while the Radicle CLI's node runs. With the node stopped it writes nothing, logs "Not writing: the Radicle CLI's node is not running (rad node start)", and lands what waited once the node answers again. It listens to the node's fetches, and retries a waiting merge after 30 s, 1, 2, 4 and 8 min, then every 15 min.

`rad carry service install` ties the service to the node when heartwood's user unit `radicle-node.service` is enabled and running. The service then starts and stops with the node. Otherwise it starts at every login and waits while the node is down, which suits a node started with `rad node start`. Install again after enabling or disabling `radicle-node.service`, or once it runs if it was stopped at install, and the service follows the change. While the node is down, `rad carry status` says how to start it in a way that brings the service back.

The key is read the way the Radicle CLI reads it, from an ssh agent holding it or from `RAD_PASSPHRASE`. The service sees your agent only if your desktop passes `SSH_AUTH_SOCK` to the systemd user manager, which `systemctl --user show-environment` shows. If it is not there, add `systemctl --user import-environment SSH_AUTH_SOCK` to a login script. `rad carry status` checks the key from the shell you run it in, and the service's own lines say when it waits for the key.

To land before you log in, for example after a reboot with lingering on, give the service your passphrase as an encrypted credential. It needs systemd 256 or newer, and anything that runs as you can still decrypt it, so it is your call:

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

## A lost phone

`rad carry forget <NID>` stops a carrier the moment its node is gone. A listed carrier can ask for a fast-forward of your default branch to any commit a patch's newest revision names, so forget a lost one before anything else. SECURITY.md has the rest.

## Development

```sh
just check    # cargo fmt --check, the SECURITY.md audit map, the naming, message, shellcheck and cross-file pin checks, clippy, then the tests: what CI runs, in that order
just integration [scratch dir]   # tests/two_nodes.sh: six local nodes on 127.0.0.1, merges carried, landed, refused and waiting, about ten minutes
```

`just vendor-cases <grove checkout>` copies Grove's carrier merge case list into `tests/fixtures/`. A test fails when the copy's bytes no longer match the sha256 in its header, which catches a hand edit and nothing more. `just cases-drift <grove checkout>` compares the copy with the list Grove has committed, and fails when they differ. CONTRIBUTING.md has the rest.

## License

MIT OR Apache-2.0, at your option. Bundle it, fork it, repackage it, vendor it into a distribution.

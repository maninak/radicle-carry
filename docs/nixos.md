# rad carry on NixOS

For a node that nixpkgs' `services.radicle` runs, the flake's NixOS module runs `rad carry` beside it as `services.radicle.carry`. It needs nixpkgs 26.05 or later.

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
sudo rad-carry-system add z6Mk<your carrier's NID> --name chrome-phone
sudo rad-carry-system list
sudo rad-carry-system forget z6Mk<your carrier's NID>
```

`rad carry service install` is for a node you run as your own user, and refuses here. `systemctl status rad-carry` shows the service, and every hint names the NixOS command (`sudo systemctl start radicle-node`, `sudo rad-carry-system add ...`). When the service starts, and for each merge that waits on it, a key it cannot use is logged with the fix in `journalctl -u rad-carry`. `rad-carry-system status` does not judge the key itself, because it does not run with the service's passphrase. `sudo systemctl stop rad-carry` stops it only until the node next starts. To turn it off, set `services.radicle.carry.enable = false` and rebuild.

To forget a lost carrier, run this while `rad-carry.service` runs. It unlists the carrier and, unless you followed it before `add`, unfollows it at once (a block you set stays), and the service re-reads the list on every pass:

```sh
sudo rad-carry-system forget z6Mk<the lost carrier's NID>
```

If `rad-carry.service` is not running, do not start it while the node runs, because it would push a merge before the forget. Stop the node, start `rad-carry` alone (nothing in it starts the node, so the node stays down), forget, start the node, then run the unfollow command the forget printed, if it printed one, because a forget with the node down cannot unfollow:

```sh
sudo systemctl stop radicle-node
sudo systemctl start rad-carry
sudo rad-carry-system forget z6Mk<the lost carrier's NID>
sudo systemctl start radicle-node
# then the unfollow line forget printed, if any
```

The VM test (`nix/module-test.nix`) does not yet cover pushing a merge under the module.

# rad carry on NixOS

For a node that nixpkgs' `services.radicle` runs, the flake's NixOS module runs `rad carry` beside it as `services.radicle.carry`. It needs nixpkgs 26.05 or later.

```nix
{
  inputs.rad-carry.url = "github:maninak/radicle-carry"; # add /v<version> to pin a release
  inputs.rad-carry.inputs.nixpkgs.follows = "nixpkgs"; # drop this line to build the pinned, reproducible binary

  outputs = { nixpkgs, rad-carry, ... }: {
    nixosConfigurations.seed = nixpkgs.lib.nixosSystem {
      system = "x86_64-linux";
      modules = [
        rad-carry.nixosModules.default
        {
          # the existing services.radicle settings, which the carry service needs
          services.radicle = { enable = true; publicKey = "ssh-ed25519 AAAA..."; };
          services.radicle.carry.enable = true;
        }
      ];
    };
  };
}
```

The service `rad-carry.service` runs as the `radicle` user with `RAD_HOME=/var/lib/radicle`, and starts and stops with `radicle-node.service`. The node reads its private key from a systemd credential, never from its home, so the service is handed the same credential. That key must be your Radicle CLI's private key, the one your carriers sign Merges with, or no Merge is ever found to push. Only one running node may have that key as its own, because two would each sign their own history of your refs, and seeds would then refuse one of them. If the Radicle CLI's node already runs on another computer, run `rad carry` there and do not copy its key here. A passphrase on the key works the same way. The service gets the node's passphrase credential (`dev.radicle.node.passphrase`, or the name `services.radicle.privateKeyPassphrase` sets) and passes it to `rad-carry` as `RAD_PASSPHRASE`. With no such credential the key is taken as unencrypted, and an encrypted one then makes the service exit with the fix in `journalctl -u rad-carry` and retry every 30 s. `rad-carry-system` runs inside the service while it runs, and runs `rm`, `report`, `list` and `status` directly while it does not. `journalctl -u rad-carry` shows what it does.

Your carriers are not part of the configuration. The module installs `rad-carry-system`, which runs `rad-carry` as the `radicle` user with that `RAD_HOME`, inside the running service, because the node's `config.json` and public key exist only there:

```sh
sudo rad-carry-system add z6Mk<your carrier's NID> --name chrome-phone
sudo rad-carry-system list
sudo rad-carry-system rm z6Mk<your carrier's NID>
```

`rad carry service install` is for a node you run as your own user, and refuses here. `systemctl status rad-carry` shows the service, and every hint names the NixOS command (`sudo systemctl start radicle-node`, `sudo rad-carry-system add ...`). When the service starts, and for each merge that waits on it, a key it cannot use is logged with the fix in `journalctl -u rad-carry`. `rad-carry-system status` does not judge the key itself, because it does not run with the service's passphrase. `sudo systemctl stop rad-carry` stops it only until the node next starts. To turn it off, set `services.radicle.carry.enable = false` and rebuild.

If a carrier's device is lost or stolen, report it. A report is final and stops everything that node signed, before and after, and `rm` is for a node you wiped yourself:

```sh
sudo rad-carry-system report z6Mk<the lost carrier's NID>
```

If `rad-carry.service` is not running, `sudo rad-carry-system rm <NID>`, `report`, `list` and `status` run directly and say so. Nothing is pushed while they run. What needs the node (the block, the unfollow, publishing the report) is queued, and will run when the node starts, before `rad-carry` pushes anything. Only the publishing of a report can come later, as it waits for your seeds that have the repository to answer.

The VM test (`nix/module-test.nix`) covers `rm` and `report` with the node down, and does not yet cover pushing a merge under the module.

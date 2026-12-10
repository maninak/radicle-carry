# `rad-carry run` as a service beside the node that nixpkgs' `services.radicle` runs, as
# `services.radicle.carry` beside its `ci`, `httpd` and `node`.
self:
{
  config,
  lib,
  pkgs,
  utils,
  ...
}:
let
  cfg = config.services.radicle.carry;
  node = config.systemd.services.radicle-node.serviceConfig;
  radHome = "/var/lib/radicle";
  # The name `services.radicle` gives the private key's credential
  keyCredential = "dev.radicle.node.secret";
  # An ImportCredential or LoadCredential entry that yields the key: `name` or `name:source`
  isKeyCredential =
    entry:
    entry == keyCredential
    || lib.hasPrefix "${keyCredential}:" entry
    || lib.hasSuffix ":${keyCredential}" entry;
  systemctl = lib.getExe' config.systemd.package "systemctl";
  # Runs `rad-carry` in the namespaces of `rad-carry.service`, which holds the profile's files
  # (`services.radicle` mounts config.json and the public key into its own units only, so the
  # host's `/var/lib/radicle` has neither). The same idea as nixpkgs' `rad-system`, which enters
  # the node's namespaces, but the node's are a chroot without rad-carry in it.
  rad-carry-system = pkgs.writeShellScriptBin "rad-carry-system" ''
    set -o allexport
    ${lib.toShellVars {
      RAD_HOME = radHome;
      HOME = radHome;
      RAD_CARRY_SYSTEM_UNIT = "1";
    }}
    pid="$(${systemctl} show -P MainPID rad-carry.service)"
    if [ "$pid" = 0 ]; then
      echo "rad-carry.service is not running. Start radicle-node.service, which starts it, or read journalctl -u rad-carry." >&2
      exit 1
    fi
    exec ${lib.getExe' pkgs.util-linux "nsenter"} -a \
      -t "$pid" \
      -S "$(${systemctl} show -P UID rad-carry.service)" \
      -G "$(${systemctl} show -P GID rad-carry.service)" \
      ${lib.getExe cfg.package} "$@"
  '';
in
{
  options.services.radicle.carry = {
    enable = lib.mkOption {
      type = lib.types.bool;
      default = false;
      example = true;
      description = ''
        Run rad carry beside the node `services.radicle` runs. It starts and stops with
        `radicle-node.service` and signs with the node's own key.

        The carrier list is not set here. List each carrier once, with the `rad-carry-system`
        command this option installs, which runs `rad-carry` as the `radicle` user with
        `RAD_HOME=${radHome}`, inside the running service's namespaces:

        ```
        sudo rad-carry-system add <NID> --name <name>
        ```

        Run it while `rad-carry.service` is running. The list lives in `${radHome}/carry`, and
        `rad-carry-system list` and `rad-carry-system forget <NID>` read and change it.

        The node's key must not be protected by a passphrase. This module does not pass the
        passphrase `services.radicle` hands the node on to the service yet.
      '';
    };

    package = lib.mkOption {
      type = lib.types.package;
      default = self.packages.${pkgs.stdenv.hostPlatform.system}.rad-carry;
      defaultText = lib.literalMD "rad-carry from this flake";
      description = "The rad-carry package.";
    };
  };

  config = lib.mkIf cfg.enable {
    assertions = [
      {
        assertion = config.services.radicle.enable;
        message = "services.radicle.carry lands merges through the node services.radicle runs, so it needs services.radicle.enable.";
      }
    ];

    environment.systemPackages = [ rad-carry-system ];

    systemd.services.rad-carry = {
      description = "Land the changes signed on your carrier nodes";
      documentation = [ "man:rad-carry(1)" ];
      # The same tie `rad carry service install` makes for a user unit: it starts and stops with
      # the node, since it writes nothing while the node is stopped
      after = [ "radicle-node.service" ];
      partOf = [ "radicle-node.service" ];
      wantedBy = [ "radicle-node.service" ];
      # `git` for the push, and `git-remote-rad` from the node's own package, because the
      # remote helper has to be the release the node runs
      path = [
        pkgs.gitMinimal
        config.services.radicle.package
      ];
      environment = {
        RAD_HOME = radHome;
        # git fails if it cannot stat $HOME/.gitconfig
        HOME = radHome;
        # Makes every hint rad-carry prints name the NixOS commands, and `service install` refuse
        RAD_CARRY_SYSTEM_UNIT = "1";
      };
      serviceConfig = {
        ExecStart = utils.escapeSystemdExecArgs [
          (lib.getExe cfg.package)
          "run"
        ];
        User = config.users.users.radicle.name;
        Group = config.users.groups.radicle.name;
        Restart = "on-failure";
        RestartSec = "30";
        # The node gets its private key as a credential and never finds it in its home, so the
        # run takes the same credential and mounts it where rad-carry reads the key. Only that
        # one, not the key's passphrase the node also imports.
        ImportCredential = lib.filter isKeyCredential (node.ImportCredential or [ ]);
        LoadCredential = lib.filter isKeyCredential (node.LoadCredential or [ ]);
        # A tmpfs under keys/, so the mount point for the key is made there and not as an empty
        # file in the node's home, where `rad` would take it for a broken key
        TemporaryFileSystem = [ "${radHome}/keys" ];
        # `services.radicle` mounts config.json and the public key into the node's own
        # namespace only, so without the same mounts there is no profile to load
        BindReadOnlyPaths = (node.BindReadOnlyPaths or [ ]) ++ [
          "/run/credentials/rad-carry.service/${keyCredential}:${radHome}/keys/radicle"
        ];
        NoNewPrivileges = true;
        PrivateTmp = true;
        ProtectSystem = "strict";
        ProtectHome = true;
        # Storage and the signed refs are written by the push, and `carry/` holds its own state
        ReadWritePaths = [ radHome ];
      };
    };
  };
}

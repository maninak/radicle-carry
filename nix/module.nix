# `rad-carry run` as a service beside the node that nixpkgs' `services.radicle` runs, as
# `services.radicle.carry` beside its `ci`, `httpd` and `node`.
self:
{
  config,
  lib,
  options,
  pkgs,
  utils,
  ...
}:
let
  cfg = config.services.radicle.carry;
  node = config.systemd.services.radicle-node.serviceConfig;
  radHome = "/var/lib/radicle";
  # The names `services.radicle` gives the private key's and its passphrase's credentials
  keyCredential = "dev.radicle.node.secret";
  passphraseCredential = "dev.radicle.node.passphrase";
  # Whether an ImportCredential or LoadCredential entry (`name` or `name:source`) yields `credential`
  yields =
    credential: entry:
    entry == credential
    || lib.hasPrefix "${credential}:" entry
    || lib.hasSuffix ":${credential}" entry;
  isKeyCredential = yields keyCredential;
  isPassphraseCredential = yields passphraseCredential;
  # Hands the passphrase credential on as `RAD_PASSPHRASE`, which is where the radicle crate
  # reads it, then becomes `rad-carry run`. `read -d ""` keeps the bytes as they are, as the node
  # does when it reads the same file. With no credential the key is taken as unencrypted.
  start = pkgs.writeShellScript "rad-carry-start" ''
    pass="''${CREDENTIALS_DIRECTORY:-/nonexistent}/${passphraseCredential}"
    if [ -f "$pass" ]; then
      IFS= read -r -d "" RAD_PASSPHRASE < "$pass" || true
      # An empty one is no passphrase, as the radicle crate takes it
      if [ -n "$RAD_PASSPHRASE" ]; then export RAD_PASSPHRASE; else unset RAD_PASSPHRASE; fi
    fi
    exec ${lib.getExe cfg.package} run
  '';
  systemctl = lib.getExe' config.systemd.package "systemctl";
  # `git` for the push, and `git-remote-rad` and `radicle-node` from the node's own package, because
  # both have to be the release the node runs
  runtimePath = [
    pkgs.gitMinimal
    config.services.radicle.package
  ];
  # Runs `rad-carry` in the namespaces of `rad-carry.service`, which holds the profile's files
  # (`services.radicle` mounts config.json and the public key into its own units only, so the
  # host's `/var/lib/radicle` has neither). The same idea as nixpkgs' `rad-system`, which enters
  # the node's namespaces, but the node's are a chroot without rad-carry in it.
  rad-carry-system = pkgs.writeShellScriptBin "rad-carry-system" ''
    [ "$(id -u)" = 0 ] || { echo "Run it with sudo: sudo rad-carry-system ..." >&2; exit 1; }
    set -o allexport
    ${lib.toShellVars {
      RAD_HOME = radHome;
      HOME = radHome;
      RAD_CARRY_SYSTEM_UNIT = "1";
      PATH = lib.makeBinPath runtimePath;
    }}
    pid="$(${systemctl} show -P MainPID rad-carry.service)"
    if [ "$pid" = 0 ]; then
      case "''${1:-}" in
        rm | report | list | status)
          # These need no node, no key and no profile, so they run directly against the host's
          # carry directory, which is the service's own (its one writable path), as the
          # service's user. What needs the node is queued, and will run when the node starts,
          # before rad-carry pushes anything.
          echo "rad-carry.service is not running, so this ran directly." >&2
          exec ${lib.getExe' pkgs.util-linux "runuser"} -u ${config.users.users.radicle.name} -- \
            ${lib.getExe' pkgs.coreutils "env"} RAD_HOME="$RAD_HOME" HOME="$HOME" PATH="$PATH" \
            RAD_CARRY_SYSTEM_UNIT=1 ${lib.getExe cfg.package} "$@"
          ;;
      esac
      if ${systemctl} is-active --quiet radicle-node.service; then
        echo "rad-carry.service is not running. Run: sudo systemctl restart rad-carry. To see why it stopped: journalctl -u rad-carry" >&2
      else
        echo "rad-carry.service is not running, because radicle-node.service is not. Run: sudo systemctl start radicle-node. To see why it stopped: journalctl -u radicle-node" >&2
      fi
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
        `radicle-node.service` and signs with the private key `services.radicle` gives the node,
        which must be your Radicle CLI's private key, the one your carriers sign Merges with.
        Only one running node may have that key as its own, because two would each sign their own
        history of your refs, and seeds would then refuse one of them. If the Radicle CLI's node
        already runs on another computer, run rad carry there and do not copy its key here.

        Your carriers are not set here. Add each carrier once, with the `rad-carry-system`
        command this option installs, which runs `rad-carry` as the `radicle` user with
        `RAD_HOME=${radHome}`, inside the running service's namespaces:

        ```
        sudo rad-carry-system add <NID> --name <name>
        ```

        Run it while `rad-carry.service` is running. Your carriers live in `${radHome}/carry`, and
        `rad-carry-system list`, `status`, `rm <NID>` and `report <NID>` read and change them,
        directly when the service is not running.

        The key's passphrase, if it has one, is the credential `services.radicle` gives the node
        (`dev.radicle.node.passphrase`, or the name `privateKeyPassphrase` sets). The service gets the same
        credential and passes it to `rad-carry` as `RAD_PASSPHRASE`. With no such credential the key
        is taken as unencrypted.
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
        # nixpkgs 25.11 and older have `privateKeyFile` and no credential names, which this
        # module's mounts and passphrase hand-over depend on
        assertion = options.services.radicle ? privateKey;
        message = "services.radicle.carry needs nixpkgs 26.05 or later, whose services.radicle has privateKey and loads the key and its passphrase as credentials (dev.radicle.node.secret and dev.radicle.node.passphrase). Older releases have privateKeyFile instead.";
      }
      {
        assertion = config.services.radicle.enable;
        message = "services.radicle.carry pushes merges and copies issue and patch changes through the node services.radicle runs, so it needs services.radicle.enable.";
      }
    ];

    environment.systemPackages = [
      cfg.package
      rad-carry-system
    ];

    systemd.services.rad-carry = {
      description = "Push the changes signed on your carrier nodes";
      documentation = [ "man:rad-carry(1)" ];
      # The same tie `rad carry service install` makes for a user unit: it starts and stops with
      # the node, since it writes nothing while the node is stopped
      after = [ "radicle-node.service" ];
      partOf = [ "radicle-node.service" ];
      wantedBy = [ "radicle-node.service" ];
      path = runtimePath;
      environment = {
        RAD_HOME = radHome;
        # git fails if it cannot stat $HOME/.gitconfig
        HOME = radHome;
        # Makes every hint rad-carry prints name the NixOS commands, and `service install` refuse
        RAD_CARRY_SYSTEM_UNIT = "1";
      };
      serviceConfig = {
        ExecStart = utils.escapeSystemdExecArgs [ start ];
        User = config.users.users.radicle.name;
        Group = config.users.groups.radicle.name;
        # The journal names the process, which is now the start script's store path
        SyslogIdentifier = "rad-carry";
        Restart = "on-failure";
        RestartSec = "30";
        # The node gets its private key as a credential and never finds it in its home, so the
        # run takes the same credential and mounts it where rad-carry reads the key. Only that
        # one and the passphrase credential, which `start` hands on, and no other the node imports.
        ImportCredential = lib.filter (e: isKeyCredential e || isPassphraseCredential e) (
          node.ImportCredential or [ ]
        );
        LoadCredential = lib.filter (e: isKeyCredential e || isPassphraseCredential e) (
          node.LoadCredential or [ ]
        );
        # A tmpfs under keys/, so the mount point for the key is made there and not as an empty
        # file in the node's home, where `rad` would take it for a broken key
        TemporaryFileSystem = [ "${radHome}/keys" ];
        # `services.radicle` mounts config.json and the public key into the node's own
        # namespace only, so without the same mounts there is no profile to load
        # The key's leading `-` lets the service start without the credential and print
        # rad-carry's own hint for the missing key, instead of systemd failing the mount
        BindReadOnlyPaths =
          lib.filter (
            e: lib.hasSuffix ":${radHome}/config.json" e || lib.hasSuffix ":${radHome}/keys/radicle.pub" e
          ) (node.BindReadOnlyPaths or [ ])
          ++ [
            "-/run/credentials/rad-carry.service/${keyCredential}:${radHome}/keys/radicle"
          ];
        NoNewPrivileges = true;
        PrivateTmp = true;
        ProtectSystem = "strict";
        ProtectHome = true;
        # It holds your Radicle CLI's private key, so it gets no more of the system than a push needs. No
        # MemoryDenyWriteExecute, because the VM test drives no push, so nothing shows that
        # `git` and `git-remote-rad` still run under it
        CapabilityBoundingSet = "";
        PrivateDevices = true;
        ProtectKernelTunables = true;
        ProtectKernelModules = true;
        ProtectKernelLogs = true;
        ProtectControlGroups = true;
        ProtectClock = true;
        # The node's control socket, and the seeds `git push rad` and a fetch reach
        RestrictAddressFamilies = [
          "AF_UNIX"
          "AF_INET"
          "AF_INET6"
        ];
        RestrictNamespaces = true;
        LockPersonality = true;
        SystemCallFilter = [ "@system-service" ];
        UMask = "0077";
        # Storage and the signed refs are written by the push, and `carry/` holds its own state
        ReadWritePaths = [ radHome ];
      };
    };
  };
}

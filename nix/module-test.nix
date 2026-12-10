# Boots a node run by nixpkgs' `services.radicle` with `services.radicle.carry`, and checks the
# service is tied to the node, starts and stops with it, and loads the node's profile with the
# key the node holds only as a systemd credential, with the key plain and with a passphrase.
# Landing a merge under the module is not covered here yet.
{ pkgs, module }:
let
  # A throwaway identity for this test alone, made at build time
  keys = pkgs.runCommand "radicle-test-keys" { nativeBuildInputs = [ pkgs.openssh ]; } ''
    mkdir $out
    ssh-keygen -q -t ed25519 -N "" -C "" -f $out/radicle
    cut -d ' ' -f 1,2 $out/radicle.pub > $out/radicle.pub.bare
    # The same kind of identity, with its key encrypted
    ssh-keygen -q -t ed25519 -N "${passphrase}" -C "" -f $out/radicle-locked
    cut -d ' ' -f 1,2 $out/radicle-locked.pub > $out/radicle-locked.pub.bare
  '';
  passphrase = "correct horse battery";
  base =
    { ... }:
    {
      imports = [ module ];
      services.radicle.enable = true;
      services.radicle.carry.enable = true;
    };
in
pkgs.testers.runNixOSTest {
  name = "rad-carry-module";

  nodes.machine =
    { ... }:
    {
      imports = [ base ];
      services.radicle = {
        privateKey = "${keys}/radicle";
        publicKey = "${keys}/radicle.pub.bare";
        settings.node.alias = "carry-test";
      };
    };

  # A node whose key has a passphrase, given as the credential `services.radicle` imports by
  # default (`dev.radicle.node.passphrase`) from the host's credstore
  nodes.locked =
    { ... }:
    {
      imports = [ base ];
      services.radicle = {
        privateKey = "${keys}/radicle-locked";
        publicKey = "${keys}/radicle-locked.pub.bare";
        settings.node.alias = "carry-locked";
      };
      environment.etc."credstore/dev.radicle.node.passphrase" = {
        text = passphrase;
        mode = "0400";
      };
    };

  testScript = ''
    # The same ready state with the key encrypted: the service got the passphrase credential and
    # handed it on, or `run` would have found no key and never written its status file
    start_all()
    locked.wait_for_unit("radicle-node.service")
    locked.wait_for_unit("rad-carry.service")
    locked.wait_for_file("/var/lib/radicle/carry/status.json")
    locked.succeed("systemctl is-active --quiet rad-carry.service")
    assert locked.succeed("systemctl show -P NRestarts rad-carry.service").strip() == "0"
    # `run` starts on any non-empty passphrase, so also check the exact bytes reached it
    locked.succeed("tr '\\0' '\\n' < /proc/$(systemctl show -P MainPID rad-carry.service)/environ | grep -qxF 'RAD_PASSPHRASE=${passphrase}'")

    # The tie, as the generated unit states it. Both read straight from systemd, which parsed
    # the unit file the module wrote.
    after = machine.succeed("systemctl show -P After rad-carry.service").split()
    assert "radicle-node.service" in after, after

    # Nothing here starts rad-carry, so the node's start must have
    machine.wait_for_unit("radicle-node.service")
    machine.wait_for_unit("rad-carry.service")
    # `run` writes its status file only after it found a key to sign with in this unit and made
    # its first pass, so a unit that is merely up, or died after loading the profile, fails here
    machine.wait_for_file("/var/lib/radicle/carry/status.json")
    machine.succeed("systemctl is-active --quiet rad-carry.service")
    assert machine.succeed("systemctl show -P NRestarts rad-carry.service").strip() == "0"
    first = machine.succeed("systemctl show -P MainPID rad-carry.service").strip()

    # The key was mounted for the service alone, not left in the node's home as an empty file
    machine.fail("test -e /var/lib/radicle/keys/radicle")

    # The profile loads where the service runs, which takes config.json, the public key and
    # the carrier list's directory
    machine.succeed("rad-carry-system list")

    # A restart of the node restarts the service (PartOf), as a new process
    machine.succeed("systemctl restart radicle-node.service")
    machine.wait_for_unit("rad-carry.service")
    second = machine.succeed("systemctl show -P MainPID rad-carry.service").strip()
    assert first != second, f"rad-carry kept pid {first} through a node restart"

    # And a stop of the node stops it, since it writes nothing while the node is stopped
    machine.succeed("systemctl stop radicle-node.service")
    machine.fail("systemctl is-active --quiet rad-carry.service")

    # Started alone, it runs and leaves the node down, since nothing in it starts the node, and
    # the carrier list still answers there
    machine.succeed("systemctl start rad-carry.service")
    machine.fail("systemctl is-active --quiet radicle-node.service")
    machine.succeed("rad-carry-system list")
    machine.succeed("systemctl is-active --quiet rad-carry.service")
  '';
}

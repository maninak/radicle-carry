# Boots a node run by nixpkgs' `services.radicle` with `services.radicle.carry`, and checks the
# service is tied to the node, starts and stops with it, and loads the node's profile with the
# key the node holds only as a systemd credential.
{ pkgs, module }:
let
  # A throwaway identity for this test alone, made at build time
  keys = pkgs.runCommand "radicle-test-keys" { nativeBuildInputs = [ pkgs.openssh ]; } ''
    mkdir $out
    ssh-keygen -q -t ed25519 -N "" -C "" -f $out/radicle
    cut -d ' ' -f 1,2 $out/radicle.pub > $out/radicle.pub.bare
  '';
in
pkgs.testers.runNixOSTest {
  name = "rad-carry-module";

  nodes.machine =
    { ... }:
    {
      imports = [ module ];

      services.radicle = {
        enable = true;
        privateKey = "${keys}/radicle";
        publicKey = "${keys}/radicle.pub.bare";
        settings.node.alias = "carry-test";
      };

      services.radicle.carry.enable = true;
    };

  testScript = ''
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
  '';
}

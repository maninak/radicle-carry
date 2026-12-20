# Boots a node run by nixpkgs' `services.radicle` with `services.radicle.carry`, and checks the
# service is tied to the node, starts and stops with it, and loads the node's profile with the
# key the node holds only as a systemd credential, with the key plain and with a passphrase.
# With the node down, `rm` and `report` run directly, and the queued block runs once the node
# starts. The VM's identity is a delegate of no repository, so no report is published and no
# merge waits here: that the report is published before any push is shown by
# tests/two_nodes.sh. Pushing a merge under the module is not covered here yet.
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
  # A lost node's Node ID, which only has to parse
  lostNid = "z6MkiTBz1ymuepAQ4HEHYSF1H8quG5GLVVQR3djdX3mDooWp";
  lostTail = "X3mDooWp";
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
    # the carriers' directory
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
    # your carriers still answer there
    machine.succeed("systemctl start rad-carry.service")
    machine.fail("systemctl is-active --quiet radicle-node.service")
    machine.succeed("rad-carry-system list")
    machine.succeed("systemctl is-active --quiet rad-carry.service")

    # With the node and the service down, a lost node is removed and reported directly, with
    # no node, no key and no profile on the host, and what needs the node is queued
    import json
    machine.succeed("systemctl start radicle-node.service")
    machine.wait_for_unit("rad-carry.service")
    # The unit is active before the node binds its control socket, and `add` needs the node
    machine.wait_for_file("/var/lib/radicle/node/control.sock")
    machine.succeed("rad-carry-system add ${lostNid} --name lost")
    machine.succeed("systemctl stop radicle-node.service")
    machine.fail("systemctl is-active --quiet rad-carry.service")
    out = machine.succeed("rad-carry-system rm ${lostNid} 2>&1")
    assert "so this ran directly" in out, out
    machine.fail("rad-carry-system report ${lostNid} < /dev/null")
    # Removed, so it is named by its Node ID's tail
    out = machine.succeed("rad-carry-system report ${lostNid} --confirm 'node ${lostTail}' 2>&1")
    assert "Queued to run when the Radicle CLI's node starts" in out, out
    config = json.loads(machine.succeed("cat /var/lib/radicle/carry/config.json"))
    assert [r["nid"] for r in config["reported"]] == ["${lostNid}"], config
    assert sorted(p["act"] for p in config["pending"]) == ["block", "publish"], config
    machine.succeed("stat -c %U /var/lib/radicle/carry/config.json | grep -qx radicle")

    # Starting the node starts the service, whose first pass runs what was queued. The publish
    # finds no repository to publish in and is dropped, which is logged
    machine.succeed("systemctl start radicle-node.service")
    machine.wait_for_unit("rad-carry.service")
    machine.wait_until_succeeds("grep -qF 'Blocked node ${lostNid}' /var/lib/radicle/carry/log", timeout=120)
    retry(lambda _: json.loads(machine.succeed("cat /var/lib/radicle/carry/config.json"))["pending"] == [], timeout_seconds=60)
    machine.succeed("grep -qF 'The report of node ${lostNid} reached no other node' /var/lib/radicle/carry/log")
  '';
}

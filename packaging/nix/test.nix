# NixOS VM test for the tisvlay module.
#
# Exercises the module end-to-end: imports it, enables the service,
# and verifies the system daemon reaches `active (running)`, exposes
# its zenoh socket with the group-gated permissions, and answers the
# CLI's liveliness/vendor probes, on the package it's given; and that
# the package puts the window's files where a desktop looks for them.
#
# User services (`tisvlay-session`, `tisvlay-tray`) are not auto-started
# because their `wantedBy = graphical-session.target` requires a real
# display manager. This test verifies that the units are at least
# loaded correctly; exercising them end-to-end needs a graphical VM
# which is out of scope here.
#
# Invoke: `nix build .#checks.x86_64-linux.vm`
#         or `nix flake check`

{
  lib,
  pkgs,
  package,
}:

let
  # Whether the module's own assertion refuses a firewall setup. Checked
  # as the test is evaluated, since a refused configuration can't be a
  # node.
  refusesFirewall =
    settings:
    lib.any (a: !a.assertion && lib.hasInfix "services.tisvlay.openFirewall" a.message)
      (pkgs.nixos {
        imports = [ ./module.nix ];
        system.stateVersion = lib.trivial.release;
        services.tisvlay = {
          enable = true;
          inherit package;
          openFirewall = true;
        }
        // settings;
      }).config.assertions;
in
# A firewall rule needs a port the module can name: the default one is,
# the daemon's own (null) and an OS-chosen one (0) aren't.
assert !refusesFirewall { };
assert refusesFirewall { bindPort = null; };
assert refusesFirewall { bindPort = 0; };

pkgs.testers.runNixOSTest {
  name = "tisvlay";

  nodes.machine =
    { config, pkgs, ... }:
    {
      imports = [ ../../packaging/nix/module.nix ];

      services.tisvlay.enable = true;
      services.tisvlay.package = package;
      # Socket-permission access model under test: alice is granted,
      # bob is not.
      services.tisvlay.users = [ "alice" ];

      users.users.alice = {
        isNormalUser = true;
      };
      users.users.bob = {
        isNormalUser = true;
      };

      # Desktops run polkit, so the module's sleep rule takes effect there;
      # a headless VM has to ask for it.
      security.polkit.enable = true;

      # Keep the VM small — tisvlay is the only service under test.
      virtualisation.memorySize = 1024;

      # The tray's graphical-session wantedBy means it never auto-starts
      # in a headless VM; no display manager needed for what we verify.
    };

  testScript = ''
    machine.wait_for_unit("multi-user.target")
    machine.wait_for_unit("tisvlay-daemon.service")

    # Daemon is active
    machine.succeed("systemctl is-active tisvlay-daemon.service")

    # The zenoh socket exists, group-gated: 0660 tisvlay:tisvlay in a
    # 0750 runtime dir.
    machine.wait_until_succeeds("test -S /run/tisvlay/zenoh.sock", timeout=30)
    perms = machine.succeed("stat -c '%a %U:%G' /run/tisvlay/zenoh.sock").strip()
    assert perms == "660 tisvlay:tisvlay", f"unexpected socket perms {perms!r}"
    dirperms = machine.succeed("stat -c '%a %U:%G' /run/tisvlay").strip()
    assert dirperms == "750 tisvlay:tisvlay", f"unexpected dir perms {dirperms!r}"

    # The daemon's liveliness token answers the CLI probe (root
    # bypasses the socket gate).
    machine.wait_until_succeeds(
        "tisvlay --socket /run/tisvlay/zenoh.sock status",
        timeout=30,
    )

    # The vendor catalog includes the LG backend.
    vendors = machine.succeed(
        "tisvlay --socket /run/tisvlay/zenoh.sock vendor"
    )
    assert "lg" in vendors, f"expected lg vendor in {vendors!r}"

    # Fresh install has zero TVs.
    listing = machine.succeed(
        "tisvlay --socket /run/tisvlay/zenoh.sock list"
    )
    assert "No TVs configured" in listing, f"expected an empty TV list, got {listing!r}"

    # Access model: alice (in the tisvlay group via services.tisvlay.users)
    # can reach the daemon; bob can't even traverse the runtime dir.
    machine.succeed(
        "sudo -u alice tisvlay --socket /run/tisvlay/zenoh.sock status"
    )
    machine.fail("sudo -u bob stat /run/tisvlay/zenoh.sock")

    # User units are loaded (even though not started in headless VM)
    machine.succeed(
        "systemctl --global list-unit-files tisvlay-session.service "
        "| grep -q tisvlay-session"
    )
    machine.succeed(
        "systemctl --global list-unit-files tisvlay-tray.service "
        "| grep -q tisvlay-tray"
    )

    # The window's desktop entry, the bus's service file for it and its
    # metainfo are in the system profile under the app ID, where a
    # launcher, the session bus and a software center look.
    share = "/run/current-system/sw/share"
    app_id = "io.github.tisvlay.TisVlay"
    entry = machine.succeed(f"cat {share}/applications/{app_id}.desktop")
    assert "DBusActivatable=true" in entry, entry
    assert f"StartupWMClass={app_id}" in entry, entry
    service = machine.succeed(f"cat {share}/dbus-1/services/{app_id}.service")
    assert f"Name={app_id}" in service, service
    assert "/bin/tisvlay-gui" in service and "/usr/bin" not in service, service
    metainfo = machine.succeed(f"cat {share}/metainfo/{app_id}.metainfo.xml")
    assert f'<launchable type="desktop-id">{app_id}.desktop</launchable>' in metainfo, metainfo

    # The polkit rule letting the daemon's user put the machine to sleep
    # (a system profile's on_tv_power_off) is installed, for that user.
    machine.succeed(
        "grep -q 'org.freedesktop.login1.suspend' /etc/polkit-1/rules.d/10-nixos.rules"
    )
    machine.succeed("grep -q 'subject.user == \"tisvlay\"' /etc/polkit-1/rules.d/10-nixos.rules")

    # The keymap dropping the TV remote's power keys is in the compiled
    # hwdb, for a CEC remote-control input (bus 0x1e).
    keys = machine.succeed(
        "systemd-hwdb query 'evdev:input:b001Ev0000p0000e0001-e0,1,4,14'"
    )
    for scancode in ["40", "6b", "6c", "6d"]:
        assert f"KEYBOARD_KEY_{scancode}=reserved" in keys, f"no {scancode} in {keys!r}"

    # The wakeup unit is wanted by every sleep, and runs both ways: the
    # daemon wrote its empty wake list beside the socket, so it changes
    # nothing. Started by hand, it's unneeded at once, so systemd stops it
    # again, which runs the resume half.
    machine.succeed("systemctl list-dependencies --plain sleep.target | grep -q tisvlay-wakeup")
    machine.wait_until_succeeds("test -f /run/tisvlay/wakeup", timeout=30)
    machine.succeed("systemctl start tisvlay-wakeup.service")
    machine.succeed("test -f /run/tisvlay-wakeup/applied")
    machine.wait_until_succeeds(
        "journalctl -u tisvlay-wakeup.service | grep -q 'enabled after the resume'", timeout=30
    )

    # StateDirectory exists with correct ownership.
    machine.succeed("test -d /var/lib/tisvlay")
    owner = machine.succeed("stat -c '%U:%G' /var/lib/tisvlay").strip()
    assert owner == "tisvlay:tisvlay", f"unexpected owner {owner!r}"

    # The tisvlay user exists and has a system-range UID (< 1000).
    # The specific number is NixOS-allocated unless services.tisvlay.uid
    # is set explicitly — which the default module config does not.
    uid = int(machine.succeed("id -u tisvlay").strip())
    assert 0 < uid < 1000, f"expected system UID (<1000) for tisvlay, got {uid}"

    # systemd-analyze security: exposure level must be `OK` or better.
    # A fully-hardened long-running daemon should land at exposure ≤ 2.0
    # ("OK" band). This guards against accidental regressions in
    # module.nix hardening directives.
    sec = machine.succeed("systemd-analyze security tisvlay-daemon.service")

    # Dump the full analyzer output to the test log — future runs
    # (and anyone reading the build log) can see which settings the
    # daemon earns vs. loses on without re-running the VM.
    machine.log("systemd-analyze security tisvlay-daemon.service:\n" + sec)

    # Parse the overall exposure line. Format (systemd 257+):
    #   → Overall exposure level for tisvlay-daemon.service: 1.3 OK 🙂
    import re
    match = re.search(
        r"Overall exposure level for [^:]+:\s+([\d.]+)",
        sec,
    )
    assert match, f"no exposure score in output:\n{sec}"
    score = float(match.group(1))
    machine.log(f"tisvlay-daemon systemd-analyze score: {score}")
    assert score <= 2.0, f"tisvlay-daemon exposure {score} exceeds 2.0 budget"
  '';
}

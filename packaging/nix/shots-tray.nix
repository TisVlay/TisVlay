# The tray's pictures for the user guide, made in a virtual machine: a
# Plasma session for one user, TisVlay as its NixOS module installs it,
# and TVs on the mock backend. What the desktop draws of the tray is
# captured from the machine's screen, so the pictures are a real panel's
# and nobody's own.
#
# The result holds the pictures; `just docs-tray-shots` copies the guide's
# two into docs/screenshots. It wants KVM.
{
  pkgs,
  package,
  module,
}:
let
  width = 2560;
  height = 1600;
  key = "#000000";
  # The pictures' size, measured from the screen's bottom right corner.
  crop = "1440x1016";

  scene = pkgs.testers.runNixOSTest {
    name = "tisvlay-tray-shots";

    nodes.machine = {
      imports = [ module ];
      services.tisvlay = {
        enable = true;
        inherit package;
        users = [ "alice" ];
      };

      users.users.alice = {
        isNormalUser = true;
        uid = 1000;
        password = "alice";
      };

      # A Plasma session for alice, logged in as the machine starts.
      services.desktopManager.plasma6.enable = true;
      services.displayManager = {
        sddm.enable = true;
        sddm.wayland.enable = true;
        defaultSession = "plasma";
        autoLogin = {
          enable = true;
          user = "alice";
        };
      };

      virtualisation = {
        memorySize = 4096;
        cores = 4;
        qemu.options = [
          # A screen of twice the pictures' size, which the session draws
          # at a scale of two.
          "-vga none -device virtio-gpu-pci,xres=${toString width},yres=${toString height}"
          # A pointer that is put at a place on the screen, not moved by
          # an amount.
          "-device virtio-tablet-pci"
        ];
      };

      # Nothing on the desktop is seen through: what is behind a tip or a
      # menu in the pictures is the wallpaper.
      environment.etc."xdg/kwinrc".text = ''
        [Plugins]
        blurEnabled=false
        contrastEnabled=false
      '';
    };

    # The script reads the screen to find the tray's icon on it.
    extraPythonPackages = p: [ p.pillow ];
    skipTypeCheck = true;

    testScript = ''
      import json
      import shlex
      from PIL import Image

      ENV = "XDG_RUNTIME_DIR=/run/user/1000"
      WIDTH, HEIGHT = ${toString width}, ${toString height}
      # The wallpaper is one flat color, which the pictures are cut out
      # of afterwards.
      KEY = "${key}"
      # The green of the mark an automated TV puts on the tray's icon.
      AUTOMATED = (0x2E, 0xB8, 0x5C)

      def as_alice(command):
          return "su -l alice -c " + shlex.quote(ENV + " " + command)

      def cli(*arguments):
          return machine.succeed(as_alice("tisvlay " + shlex.join(arguments)))

      def in_session(*arguments):
          # Run by the session's own service manager, so with the session's
          # display and bus.
          return machine.succeed(
              as_alice("systemd-run --user --wait --collect --quiet -- " + shlex.join(arguments))
          )

      def plasma(script):
          machine.succeed(as_alice(
              "busctl --user call org.kde.plasmashell /PlasmaShell org.kde.PlasmaShell"
              " evaluateScript s " + shlex.quote(script)
          ))

      def send(*events):
          machine.qmp_client.send("input-send-event", {"events": list(events)})

      def point(x, y):
          send(
              {"type": "abs", "data": {"axis": "x", "value": x * 32767 // (WIDTH - 1)}},
              {"type": "abs", "data": {"axis": "y", "value": y * 32767 // (HEIGHT - 1)}},
          )

      def click(button):
          for down in (True, False):
              send({"type": "btn", "data": {"down": down, "button": button}})

      def mark(picture):
          # Where the automated mark is on the screen: the middle of the
          # pixels of its color in the panel.
          image = Image.open(machine.out_dir / (picture + ".png")).convert("RGB")
          found = [
              (x, y)
              for y in range(HEIGHT - 120, HEIGHT)
              for x in range(WIDTH)
              if all(abs(a - b) < 24 for a, b in zip(image.getpixel((x, y)), AUTOMATED))
          ]
          assert len(found) > 20, f"no automated mark in the panel of {picture}"
          return (
              sum(x for x, _ in found) // len(found),
              sum(y for _, y in found) // len(found),
          )

      def edge(picture, x, y):
          # The highest row above (x, y) that isn't the wallpaper.
          image = Image.open(machine.out_dir / (picture + ".png")).convert("RGB")
          wallpaper = tuple(bytes.fromhex(KEY[1:]))
          while y > 0 and image.getpixel((x, y - 1)) != wallpaper:
              y -= 1
          return y

      def pair(name, address, *more):
          # A TV on the mock backend, which accepts at once; `pair` ends
          # with its id.
          params = json.dumps({"address": address, "pairing": "accept"})
          return cli("pair", name, "--vendor", "mock", "--params", params, *more).split()[-1]

      def automation(tv, state):
          machine.wait_until_succeeds(
              as_alice("tisvlay automation " + tv) + " | grep -qx " + state
          )

      machine.wait_for_unit("multi-user.target")
      machine.wait_for_unit("tisvlay-daemon.service")
      # The session, its panel, and the tray in it.
      machine.wait_until_succeeds("pgrep -u alice plasmashell")
      machine.wait_until_succeeds(as_alice("systemctl --user is-active tisvlay-tray"))
      machine.sleep(20)

      # The desktop the pictures are of: Breeze Dark at a scale of two, a
      # panel that is opaque and against the screen's edge, and the key
      # color for a wallpaper.
      in_session("kscreen-doctor", "output.1.scale.2")
      in_session("plasma-apply-lookandfeel", "-a", "org.kde.breezedark.desktop")
      plasma(
          "for (const desktop of desktops()) {"
          ' desktop.wallpaperPlugin = "org.kde.color";'
          ' desktop.currentConfigGroup = ["Wallpaper", "org.kde.color", "General"];'
          f' desktop.writeConfig("Color", "{KEY}");'
          " }"
          ' for (const panel of panels()) { panel.floating = false; panel.opacity = "opaque"; }'
      )

      # The tray says nothing in notifications, which would be in the
      # pictures of its menu. It is started again to read the file, and
      # with it makes its icons from the theme just applied.
      machine.succeed(as_alice(
          "mkdir -p ~/.config/tisvlay && printf '%s\\n'"
          " 'tv_connection = false' 'tv_pairing = false'"
          " 'tv_wake = false' 'daemon_offline = false' 'tv_automation = false'"
          " > ~/.config/tisvlay/tray.toml"
      ))
      machine.succeed(as_alice("systemctl --user restart tisvlay-tray"))

      # Three TVs: two the automation is at work on, and one unmanaged.
      office = pair("Office", "mock://office")
      den = pair("Den", "mock://den")
      pair("Garage", "mock://garage", "--unmanaged")
      automation(office, "automated")
      automation(den, "automated")
      machine.sleep(5)
      machine.screenshot("tray_automated")
      x, y = mark("tray_automated")

      # The pointer rests on the icon, and the desktop shows the tip.
      point(x - 2, y - 2)
      point(x, y)
      machine.sleep(3)
      machine.screenshot("tray_hover")

      # The menu, and the first TV's own rows beside it: the pointer
      # clicks the menu's first row, which is found above the icon where
      # the wallpaper ends.
      click("right")
      machine.sleep(2)
      machine.screenshot("scene_menu")
      top = edge("scene_menu", x, y)
      point(x, top + 58)
      point(x, top + 60)
      click("left")
      machine.sleep(3)
      machine.screenshot("tray_menu")
      # A click on the empty desktop closes it.
      point(WIDTH // 2, HEIGHT // 2)
      click("left")
      machine.sleep(2)

      # A stream starts, and arms the TVs: the automation is paused.
      cli("stream", "start")
      automation(office, "paused")
      machine.sleep(3)
      machine.screenshot("tray_paused")
      cli("stream", "stop")
      automation(office, "automated")

      # A TV's adapter goes missing: it can't be reached.
      cli(
          "config", den,
          json.dumps({"local_device": "/dev/tisvlay-absent", "device_unavailable": True}),
      )
      automation(den, "unreachable")
      machine.sleep(3)
      machine.screenshot("tray_unreachable")

      # The daemon stops.
      machine.succeed("systemctl stop tisvlay-daemon.service")
      machine.sleep(5)
      machine.screenshot("tray_no_daemon")
    '';
  };
in
# Each picture is cut to the corner the tray is in, and the wallpaper is
# taken out of it: the black that reaches the picture's top left corner,
# and the near black of a shadow or a corner's soft edge against it, and
# no other, so what is black within the panel's icons stays. What the
# desktop draws see-through, the tip, is as it looks over a black desktop.
pkgs.runCommand "tisvlay-tray-shots"
  {
    nativeBuildInputs = [ pkgs.imagemagick ];
    passthru = { inherit scene; };
  }
  ''
    mkdir -p $out
    for picture in ${scene}/tray_*.png; do
      magick "$picture" -gravity SouthEast -crop ${crop}+0+0 +repage \
        -alpha set -fuzz 6% -fill none -draw "alpha 0,0 floodfill" \
        "$out/system_$(basename "$picture")"
    done
  ''

# A GNOME desktop in a QEMU VM with guictl on it, for testing guictl on
# GNOME without installing GNOME:
#
#   nix build .#checks.x86_64-linux.gnome -L        # run it; screenshots land in ./result
#   nix run .#checks.x86_64-linux.gnome.driverInteractive   # poke at it by hand
#
# It needs KVM. It does what a person would: logs in, runs `guictl setup`,
# accepts GNOME's remote-control dialog, logs in again so GNOME Shell loads
# the extension, then drives a real app with guictl.
{ self }:
{ pkgs, lib, ... }:
let
  user = "alice";
  uid = 1000;
in
{
  name = "guictl-gnome";

  nodes.machine =
    { pkgs, ... }:
    {
      imports = [ self.nixosModules.default ];

      users.users.${user} = {
        isNormalUser = true;
        inherit uid;
        password = "guictl";
      };

      services.displayManager.gdm.enable = true;
      services.desktopManager.gnome.enable = true;
      services.displayManager.autoLogin = {
        enable = true;
        inherit user;
      };
      # Nothing should greet a first login: the test is the only "person".
      services.gnome.gnome-initial-setup.enable = false;
      environment.gnome.excludePackages = [ pkgs.gnome-tour ];

      virtualisation = {
        memorySize = 4096;
        cores = 4;
        resolution = {
          x = 1280;
          y = 800;
        };
      };
    };

  testScript = ''
    import json
    import shlex

    session_env = " ".join([
        "XDG_RUNTIME_DIR=/run/user/${toString uid}",
        "DBUS_SESSION_BUS_ADDRESS=unix:path=/run/user/${toString uid}/bus",
        "WAYLAND_DISPLAY=wayland-0",
        "XDG_SESSION_TYPE=wayland",
        "XDG_CURRENT_DESKTOP=GNOME",
    ])

    def as_user(command):
        return "su - ${user} -c " + shlex.quote(session_env + " " + command)

    def guictl(args):
        """Runs guictl in the user's session and returns its JSON output."""
        out = machine.succeed(as_user("guictl " + args))
        print(f"guictl {args} -> {out.strip()}")
        return json.loads(out)

    def wait_for_session():
        machine.wait_for_unit("display-manager.service")
        machine.wait_for_file("/run/user/${toString uid}/wayland-0")
        machine.wait_until_succeeds(as_user(
            "gdbus call --session -d org.freedesktop.DBus -o /org/freedesktop/DBus"
            " -m org.freedesktop.DBus.NameHasOwner org.gnome.Shell | grep -q true"
        ))
        # GNOME Shell starts in the Activities overview.
        machine.sleep(10)
        machine.send_key("esc")
        machine.sleep(2)

    start_all()

    with subtest("log in to GNOME"):
        wait_for_session()
        machine.screenshot("01-logged-in")

    with subtest("guictl setup asks for remote control"):
        # setup waits until GNOME's "Remote Desktop" dialog is answered.
        machine.succeed(as_user("guictl setup > /tmp/setup.json 2>&1 &"))
        machine.sleep(5)
        machine.screenshot("02-consent-dialog")
        # Share stays greyed out until "Allow Remote Interaction" is on.
        # Tab reaches the switch first, then Cancel, then Share.
        for key in ["tab", "spc", "tab", "tab", "ret"]:
            machine.send_key(key)
            machine.sleep(1)
        machine.wait_until_succeeds("test -s /tmp/setup.json", timeout=30)
        setup = json.loads(machine.succeed("cat /tmp/setup.json"))
        print(setup)
        assert setup["ok"] and setup["input"] == "authorized", setup
        machine.succeed("test -s /home/${user}/.local/state/guictl/remote-desktop-token")

    with subtest("log in again so GNOME Shell loads the extension"):
        machine.shutdown()
        machine.start()
        wait_for_session()
        machine.wait_until_succeeds(as_user("guictl window list"), timeout=60)

    with subtest("monitors and workspaces"):
        monitors = guictl("monitor list")
        print(monitors)
        guictl("workspace list")
        guictl("capabilities")

    with subtest("launch an app and type into it"):
        launched = guictl("launch gnome-text-editor --wait-window --timeout 30000")
        window = launched["window"]["id"]
        guictl(f"window focus --window {window}")
        machine.sleep(2)
        guictl("keyboard type 'hello from guictl'")
        machine.sleep(2)
        machine.screenshot("03-typed")

    with subtest("screenshot and OCR"):
        guictl("screenshot --output /tmp/desktop.png")
        machine.copy_from_machine("/tmp/desktop.png")
        found = guictl("ocr 'hello from guictl'")
        assert found["text"] == "hello from guictl", found

    with subtest("accessibility tree"):
        elements = guictl(f"element list --window {window}")
        if isinstance(elements, dict):
            elements = elements.get("elements", [])
        assert len(elements) > 0, elements

    with subtest("clipboard"):
        guictl("clipboard set 'clipboard from guictl'")
        assert guictl("clipboard get")["text"] == "clipboard from guictl"

    with subtest("windows"):
        guictl(f"window move --window {window} 100 100")
        guictl(f"window resize --window {window} 800 500")
        moved = guictl("window active")
        assert (moved["x"], moved["y"], moved["w"], moved["h"]) == (100, 100, 800, 500), moved
        machine.screenshot("04-moved")

    with subtest("workspace ids survive GNOME removing one"):
        # GNOME adds an empty workspace at the end once the last one has a
        # window, and removes an empty one once nobody is on it, which moves
        # the ones after it up.
        before = guictl("workspace list")
        first, last = before[0], before[-1]
        assert first["id"] != "1", before
        guictl(f"window send --window {window} --workspace {last['id']}")
        guictl(f"workspace switch {last['id']}")

        def first_gone(_last_try):
            return first["id"] not in [w["id"] for w in guictl("workspace list")]

        retry(first_gone, timeout_seconds=15)
        after = guictl("workspace list")
        moved = next(w for w in after if w["id"] == last["id"])
        assert moved["index"] == last["index"] - 1 and moved["current"], after
        # A position still works in place of an id.
        guictl(f"workspace switch {moved['index']}")

    with subtest("a frozen window shows as not responding"):
        # Mutter pings a window when it focuses it, and marks it once no
        # answer comes within a few seconds.
        pid = guictl("window list --app gnome-text-editor")[0]["pid"]
        machine.succeed(f"kill -STOP {pid}")
        guictl(f"window focus --window {window}")

        def flagged(want):
            def check(_last_try):
                listed = [w for w in guictl("window list") if w["id"] == window]
                return listed and listed[0].get("not_responding", False) == want
            return check

        retry(flagged(True), timeout_seconds=30)
        machine.screenshot("05-not-responding")
        machine.succeed(f"kill -CONT {pid}")
        guictl(f"window focus --window {window}")
        retry(flagged(False), timeout_seconds=30)

    with subtest("a dialog inside the window"):
        # libadwaita draws "Save Changes?" inside the window rather than as
        # a window of its own, so close finds no new window.
        closed = guictl(f"window close --window {window}")
        assert not closed["closed"], closed
        machine.screenshot("06-save-changes")
        discard = guictl(f"wait element --window {window} --name Discard --role button")
        guictl(f"element click --id {discard['id']}")
        guictl(f"wait window --window {window} --gone")
  '';
}

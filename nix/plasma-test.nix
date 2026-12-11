# A KDE Plasma desktop in a QEMU VM with guictl on it, for testing guictl on
# Plasma without touching your own session:
#
#   nix build .#checks.x86_64-linux.plasma -L       # run it; screenshots land in ./result
#   nix run .#checks.x86_64-linux.plasma.driverInteractive   # poke at it by hand
#
# It needs KVM. It does what a person would: logs in, runs `guictl setup`,
# accepts Plasma's remote-control dialog, then drives a real app with guictl.
{ self }:
{ pkgs, lib, ... }:
let
  user = "alice";
  uid = 1000;
in
{
  name = "guictl-plasma";

  nodes.machine =
    { pkgs, ... }:
    {
      imports = [ self.nixosModules.default ];

      users.users.${user} = {
        isNormalUser = true;
        inherit uid;
        password = "guictl";
      };

      services.displayManager.plasma-login-manager.enable = true;
      services.desktopManager.plasma6.enable = true;
      services.displayManager.autoLogin = {
        enable = true;
        inherit user;
      };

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

    # Filled in from plasmashell's own environment once the session is up:
    # KWin picks the Wayland socket's name itself.
    session_env = ""

    def as_user(command):
        return "su - ${user} -c " + shlex.quote(session_env + " " + command)

    def guictl(args):
        """Runs guictl in the user's session and returns its JSON output."""
        out = machine.succeed(as_user("guictl " + args))
        print(f"guictl {args} -> {out.strip()}")
        return json.loads(out)

    start_all()

    with subtest("log in to Plasma"):
        machine.wait_for_unit("display-manager.service")
        machine.wait_until_succeeds("pgrep -u ${user} -f bin/plasmashell")
        environ = machine.succeed(
            "tr '\\0' '\\n' < /proc/$(pgrep -u ${user} -f bin/plasmashell | head -1)/environ"
        )
        keep = ["XDG_RUNTIME_DIR", "DBUS_SESSION_BUS_ADDRESS", "WAYLAND_DISPLAY",
                "XDG_SESSION_TYPE", "XDG_CURRENT_DESKTOP"]
        session_env = " ".join(
            shlex.quote(line) for line in environ.splitlines()
            if line.split("=", 1)[0] in keep
        )
        print(f"session environment: {session_env}")
        assert "WAYLAND_DISPLAY=" in session_env, environ
        # Needs only KWin, no permission.
        machine.wait_until_succeeds(as_user("guictl window list"), timeout=120)
        machine.sleep(10)
        machine.screenshot("01-logged-in")

    with subtest("guictl setup asks for remote control"):
        # setup waits until Plasma's "Remote Control Requested" dialog is
        # answered. Allow is its default button, and "without asking next
        # time" starts out ticked.
        machine.succeed(as_user("guictl setup > /tmp/setup.json 2>&1 &"))
        machine.sleep(5)
        machine.screenshot("02-consent-dialog")
        machine.send_key("ret")
        machine.wait_until_succeeds("test -s /tmp/setup.json", timeout=30)
        setup = json.loads(machine.succeed("cat /tmp/setup.json"))
        print(setup)
        assert setup["ok"] and setup["input"] == "authorized", setup

    with subtest("monitors and workspaces"):
        guictl("monitor list")
        guictl("workspace list")
        guictl("capabilities")

    with subtest("launch an app and type into it"):
        # With no file KWrite shows a Welcome page with nowhere to type.
        launched = guictl("launch kwrite --wait-window --timeout 30000 -- /home/${user}/notes.txt")
        window = launched["window"]["id"]
        guictl(f"window focus --window {window}")
        machine.sleep(2)
        guictl("keyboard type 'hello from guictl'")
        # Leaves the text cursor on the next line: since Tesseract 5.5.4, OCR
        # reads it as a "|" at the end of the text.
        guictl("keyboard key enter")
        machine.sleep(2)
        machine.screenshot("03-typed")

    with subtest("screenshot and OCR"):
        guictl("screenshot --output /tmp/desktop.png")
        machine.copy_from_machine("/tmp/desktop.png")
        found = guictl("ocr 'hello from guictl'")
        assert found["text"] == "hello from guictl", found

    with subtest("idle time"):
        # The first command of the session started the tracker, and the
        # typing above was input after that.
        status = guictl("system status")
        assert status["idle_ms"] > 0, status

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

    with subtest("a dialog of its own"):
        # KWrite asks about the unsaved text in a separate window.
        closed = guictl(f"window close --window {window}")
        assert not closed["closed"] and len(closed["new_windows"]) == 1, closed
        dialog = closed["new_windows"][0]
        assert dialog["owner"] == window, dialog
        machine.screenshot("05-save-changes")
        # Qt calls a button a "push button"; GTK, just "button".
        discard = guictl(f"wait element --window {dialog['id']} --name Discard --role 'push button'")
        guictl(f"element click --id {discard['id']}")
        guictl(f"wait window --window {window} --gone")
  '';
}

# An XFCE desktop on X11 in a QEMU VM with guictl on it, for testing
# guictl's X11 backend:
#
#   nix build .#checks.x86_64-linux.xfce -L        # run it; screenshots land in ./result
#   nix run .#checks.x86_64-linux.xfce.driverInteractive   # poke at it by hand
#
# It needs KVM. It logs in, then drives a real app with guictl. X11 asks
# for no permissions, so unlike Plasma and GNOME there is no dialog to
# accept.
{ self }:
{ pkgs, lib, ... }:
let
  user = "alice";
  uid = 1000;
in
{
  name = "guictl-xfce";

  nodes.machine =
    { pkgs, ... }:
    {
      imports = [ self.nixosModules.default ];

      users.users.${user} = {
        isNormalUser = true;
        inherit uid;
        password = "guictl";
      };

      services.xserver.enable = true;
      services.xserver.displayManager.lightdm.enable = true;
      services.xserver.desktopManager.xfce.enable = true;
      services.displayManager.autoLogin = {
        enable = true;
        inherit user;
      };
      environment.systemPackages = [ pkgs.mousepad ];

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

    # Filled in from the session's own environment once it is up.
    session_env = ""

    def as_user(command):
        return "su - ${user} -c " + shlex.quote(session_env + " " + command)

    def guictl(args):
        """Runs guictl in the user's session and returns its JSON output."""
        out = machine.succeed(as_user("guictl " + args))
        print(f"guictl {args} -> {out.strip()}")
        return json.loads(out)

    def guictl_fails(args):
        out = machine.fail(as_user("guictl " + args))
        print(f"guictl {args} -> (failed) {out.strip()}")
        return json.loads(out) if out.strip() else None

    start_all()

    with subtest("log in to XFCE"):
        machine.wait_for_x()
        # Not -x: NixOS runs them as .xfwm4-wrapped and the like.
        machine.wait_until_succeeds("pgrep -u ${user} xfwm4", timeout=120)
        machine.wait_until_succeeds("pgrep -u ${user} xfce4-panel", timeout=120)
        environ = machine.succeed(
            "tr '\\0' '\\n' < /proc/$(pgrep -u ${user} xfce4-panel | head -1)/environ"
        )
        keep = ["XDG_RUNTIME_DIR", "DBUS_SESSION_BUS_ADDRESS", "DISPLAY", "XAUTHORITY",
                "XDG_SESSION_TYPE", "XDG_CURRENT_DESKTOP"]
        session_env = " ".join(
            shlex.quote(line) for line in environ.splitlines()
            if line.split("=", 1)[0] in keep
        )
        print(f"session environment: {session_env}")
        assert "XDG_SESSION_TYPE=x11" in session_env, environ
        machine.wait_until_succeeds(as_user("guictl window list"), timeout=60)
        machine.sleep(5)
        machine.screenshot("01-logged-in")

    with subtest("setup has nothing to do"):
        assert guictl("setup")["ok"]
        caps = guictl("capabilities")
        assert "brightness" in caps["unavailable"], caps
        assert "window" in caps["implemented"], caps
        guide = machine.succeed(as_user("guictl guide"))
        assert "X11" in guide, guide

    with subtest("monitors"):
        monitors = guictl("monitor list")
        assert len(monitors) >= 1, monitors
        primary = next((m for m in monitors if m["attached"]), monitors[0])
        assert (primary["width"], primary["height"]) == (1280, 800), monitors

    with subtest("workspaces"):
        before = guictl("workspace list")
        assert sum(w["current"] for w in before) == 1, before
        made = guictl("workspace create --name extra")
        assert made["index"] == len(before) + 1 and made["name"] == "extra", made
        guictl(f"workspace switch {made['id']}")
        assert next(w for w in guictl("workspace list") if w["current"])["id"] == made["id"]
        guictl("workspace switch 1")
        if len(before) > 1:
            guictl_fails("workspace remove 1")
        guictl(f"workspace remove {made['id']}")
        assert len(guictl("workspace list")) == len(before)

    with subtest("launch an app and type into it"):
        launched = guictl("launch mousepad --wait-window --timeout 30000 -- /home/${user}/notes.txt")
        window = launched["window"]["id"]
        assert window.startswith("0x"), launched
        guictl(f"window focus --window {window}")
        machine.sleep(2)
        assert guictl("window active")["id"] == window
        guictl("keyboard type 'hello from guictl'")
        guictl("keyboard key enter")
        # Not on a US keyboard: typed through a spare key lent to each.
        guictl("keyboard type 'Ünï ș €'")
        machine.sleep(2)
        machine.screenshot("02-typed")

    with subtest("hotkeys and the clipboard"):
        guictl("keyboard hotkey ctrl+a")
        guictl("keyboard hotkey ctrl+c")
        machine.sleep(1)
        copied = guictl("clipboard get")["text"]
        assert copied == "hello from guictl\nÜnï ș €", repr(copied)
        guictl("clipboard set 'clipboard from guictl'")
        assert guictl("clipboard get")["text"] == "clipboard from guictl"
        guictl("screenshot --region 0,0,64,48 --output /tmp/small.png")
        machine.succeed("chmod a+r /tmp/small.png")
        guictl("clipboard set --image /tmp/small.png")
        guictl("clipboard get --image --output /tmp/pasted.png")
        machine.succeed("test -s /tmp/pasted.png")
        # Back to the text alone, for the OCR below.
        guictl("keyboard key end")
        guictl("keyboard key backspace --repeat 8")

    with subtest("screenshot and OCR"):
        shot = guictl("screenshot --output /tmp/desktop.png")
        machine.copy_from_machine("/tmp/desktop.png")
        found = guictl("ocr 'hello from guictl'")
        assert found["text"] == "hello from guictl", found

    with subtest("mouse"):
        guictl("mouse move 300 200")
        pos = guictl("mouse position")
        assert (pos["x"], pos["y"]) == (300, 200), pos
        guictl("mouse scroll --amount 2 --direction down")

    with subtest("idle time"):
        machine.sleep(2)
        status = guictl("system status")
        assert status["idle_ms"] >= 1000, status

    with subtest("accessibility tree"):
        elements = guictl(f"element list --window {window}")
        if isinstance(elements, dict):
            elements = elements.get("elements", [])
        assert len(elements) > 0, elements

    with subtest("windows"):
        listed = guictl("window list --app mousepad")
        assert [w["id"] for w in listed] == [window], listed
        guictl(f"window move --window {window} 100 100")
        guictl(f"window resize --window {window} 800 500")
        moved = guictl("window active")
        assert (moved["x"], moved["y"], moved["w"], moved["h"]) == (100, 100, 800, 500), moved
        shot = guictl(f"screenshot --window {window} --output /tmp/window.png")
        machine.copy_from_machine("/tmp/window.png")
        assert (shot["width"], shot["height"]) == (800, 500), shot
        machine.screenshot("03-moved")
        guictl(f"window state --window {window} maximize")
        assert guictl("window active")["state"] == "maximized"
        guictl(f"window state --window {window} restore")
        assert guictl("window active")["state"] == "normal"
        guictl(f"window pin --window {window} on")
        guictl(f"window pin --window {window} off")
        # A menu is a window of its own, which the capture takes in.
        file_menu = guictl(f"element find --window {window} --name File --role menu")
        guictl(f"element click --id {file_menu['id']}")
        machine.sleep(1)
        with_menu = guictl(f"screenshot --window {window} --output /tmp/menu.png")
        machine.copy_from_machine("/tmp/menu.png")
        machine.screenshot("04-menu")
        guictl("keyboard key escape")
        # The menu's border sits a pixel left of the window, so the image
        # grows only if the menu went into it.
        assert (with_menu["x"], with_menu["width"]) == (99, 801), with_menu
        guictl(f"window send --window {window} --workspace 2")
        # XFCE hides the windows of other workspaces.
        guictl_fails(f"screenshot --window {window} --output /tmp/hidden.png")
        guictl(f"window send --window {window} --workspace 1")
        guictl(f"window focus --window {window}")
        guictl(f"window state --window {window} minimize")
        assert next(w for w in guictl("window list") if w["id"] == window)["state"] == "minimized"
        guictl(f"window focus --window {window}")
        assert guictl("window active")["id"] == window

    with subtest("a dialog of its own"):
        # Mousepad asks about the unsaved text in a separate window.
        closed = guictl(f"window close --window {window}")
        assert not closed["closed"] and len(closed["new_windows"]) == 1, closed
        dialog = closed["new_windows"][0]
        assert dialog["owner"] == window, dialog
        main = next(w for w in guictl("window list") if w["id"] == window)
        assert main.get("blocked"), main
        machine.screenshot("05-save-changes")
        discard = guictl(f"wait element --window {dialog['id']} --name \"Don't Save\"")
        guictl(f"element click --id {discard['id']}")
        guictl(f"wait window --window {window} --gone")

    with subtest("monitor mode"):
        guictl("monitor set --primary --resolution 1024x768")
        resized = guictl("monitor list")
        assert any((m["width"], m["height"]) == (1024, 768) for m in resized), resized
        guictl("monitor set --primary --resolution 1280x800")
  '';
}

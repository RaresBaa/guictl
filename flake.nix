{
  description = "Control a desktop GUI from the command line, for AI agents";

  inputs.nixpkgs.url = "github:NixOS/nixpkgs/nixos-unstable";

  outputs =
    { self, nixpkgs }:
    let
      systems = [
        "x86_64-linux"
        "aarch64-linux"
      ];
      forAllSystems = nixpkgs.lib.genAttrs systems;
    in
    {
      # NixOS leaves AT-SPI off under Plasma and sets NO_AT_BRIDGE and
      # GTK_A11Y=none while it is. Without the module, guictl starts the bus
      # itself when `element` or `launch` needs it, but only apps it launches
      # lose those two variables; the module turns accessibility on for all.
      nixosModules.default =
        {
          config,
          lib,
          pkgs,
          ...
        }:
        {
          options.programs.guictl.inputUsers = lib.mkOption {
            type = lib.types.listOf lib.types.str;
            default = [ ];
            example = [ "alice" ];
            description = ''
              Users to add to the `input` group, which
              `guictl batch --stop-on-user-input` needs. Every program these
              users run can then read what they type, so nobody is added
              unless listed here.
            '';
          };

          # `guictl setup` turns this popup off in the user's own config, but
          # on NixOS nothing else needs `setup` (the package ships its own
          # .desktop file), so it is done here, system-wide, instead. A
          # setting the user makes in System Settings still wins over it.
          options.programs.guictl.silenceRemoteControlPopup = lib.mkOption {
            type = lib.types.bool;
            default = true;
            description = ''
              Switch off Plasma's "Remote Control Started" popup, which the
              KDE portal shows for every guictl `mouse` or `keyboard`
              command. This applies to every program that uses the portal,
              not just guictl. It writes
              /etc/xdg/xdg-desktop-portal-kde.notifyrc; a choice made in
              System Settings > Notifications overrides it.
            '';
          };

          config = {
            environment.systemPackages = [ self.packages.${pkgs.stdenv.hostPlatform.system}.default ];
            services.gnome.at-spi2-core.enable = true;
            users.groups.input.members = config.programs.guictl.inputUsers;
            environment.etc."xdg/xdg-desktop-portal-kde.notifyrc" =
              lib.mkIf config.programs.guictl.silenceRemoteControlPopup
                {
                  text = ''
                    [Event/remotedesktopstarted]
                    Action=
                  '';
                };
          };
        };

      packages = forAllSystems (
        system:
        let
          pkgs = nixpkgs.legacyPackages.${system};
          manifest = (pkgs.lib.importTOML ./guictl/Cargo.toml).package;
        in
        rec {
          guictl = pkgs.rustPlatform.buildRustPackage {
            pname = manifest.name;
            version = manifest.version;

            src = ./.;
            cargoLock.lockFile = ./Cargo.lock;

            nativeBuildInputs = [ pkgs.makeWrapper ];

            # The tools guictl runs that the desktop doesn't already provide
            # (xclip and xrandr for X11). They go after the user's PATH, so a
            # system copy wins.
            # kscreen-doctor and kbuildsycoca6 are left to the session, to
            # match the Plasma version that is actually running. Tesseract
            # comes with English only: every language together is about 1 GB.
            #
            # Not plain `wrapProgram`: it hides the real binary behind
            # `.guictl-wrapped`, and NixOS's KWin carries a patch that
            # recognises exactly that `.<name>-wrapped` convention and maps
            # it back to `<name>` when deciding whether a caller may use
            # org.kde.KWin.ScreenShot2 - so `guictl setup`'s self-written
            # `.desktop` file, which points at its own resolved
            # `/proc/<pid>/exe` (the real `.guictl-wrapped` binary), never
            # matches on NixOS. Naming the real binary something that isn't
            # `.*-wrapped` sidesteps that special case entirely.
            postInstall = ''
              mv $out/bin/guictl $out/bin/guictl-unwrapped

              # `guictl setup` grants the ScreenShot2 permission by writing
              # a .desktop file to ~/.local/share/applications - but KWin
              # only trusts a .desktop entry that lives in a root-owned
              # XDG_DATA_DIRS directory, so that self-written one is never
              # authorized: KWin just returns NoAuthorized, with no consent
              # dialog and nothing in the journal, which looks exactly like
              # guictl itself is broken. Shipping an equivalent entry as
              # this package's own build output lands it in the Nix
              # profile's share/applications - root-owned, read-only - so
              # KWin authorizes it without `guictl setup` ever running.
              mkdir -p $out/share/applications
              cat > $out/share/applications/guictl.desktop <<DESKTOP
              [Desktop Entry]
              Type=Application
              Name=guictl
              Exec=$out/bin/guictl-unwrapped
              NoDisplay=true
              X-KDE-DBUS-Restricted-Interfaces=org.kde.KWin.ScreenShot2
              DESKTOP

              # guictl starts the accessibility bus itself where the session
              # can't (NixOS without services.gnome.at-spi2-core).
              makeWrapper $out/bin/guictl-unwrapped $out/bin/guictl \
                --set-default GUICTL_AT_SPI_BUS_LAUNCHER ${pkgs.at-spi2-core}/libexec/at-spi-bus-launcher \
                --suffix PATH : ${
                pkgs.lib.makeBinPath [
                  (pkgs.tesseract.override { enableLanguages = [ "eng" ]; })
                  pkgs.wl-clipboard
                  pkgs.xclip
                  pkgs.xrandr
                  pkgs.pulseaudio
                  pkgs.xdg-utils
                ]
              }
            '';

            meta = {
              description = manifest.description;
              homepage = "https://github.com/RaresBaa/guictl";
              license = pkgs.lib.licenses.gpl3Plus;
              mainProgram = "guictl";
              platforms = systems;
            };
          };
          default = guictl;
        }
      );

      # GNOME, Plasma and XFCE in a VM: see nix/gnome-test.nix,
      # nix/plasma-test.nix and nix/xfce-test.nix.
      checks = forAllSystems (system: {
        gnome = nixpkgs.legacyPackages.${system}.testers.runNixOSTest (import ./nix/gnome-test.nix { inherit self; });
        plasma = nixpkgs.legacyPackages.${system}.testers.runNixOSTest (import ./nix/plasma-test.nix { inherit self; });
        xfce = nixpkgs.legacyPackages.${system}.testers.runNixOSTest (import ./nix/xfce-test.nix { inherit self; });
      });
    };
}

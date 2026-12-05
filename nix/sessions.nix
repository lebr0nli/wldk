# Example desktops for `wldk -- COMMAND`. They are not part of wldk: each is a
# script that sets up what its desktop expects from a system (on NixOS the
# system profile does this) and starts it. Any other command works as well.
{ lib
, buildEnv
, writeText
, writeTextDir
, writeShellScriptBin
, glibcLocales
, fontconfig
, dejavu_fonts
, noto-fonts
, noto-fonts-cjk-sans
, noto-fonts-color-emoji
, hack-font
, dbus
, sway-unwrapped
, swaybg
, foot
, hyprland
, mesa
, gnugrep
, wmenu
, kdePackages
, hicolor-icon-theme
, xdg-user-dirs
, glib
, gtk3
, gnome-themes-extra
, adwaita-icon-theme
, tango-icon-theme
, xfce4-icon-theme
, desktop-file-utils
, shared-mime-info
, xfce4-exo
, garcon
, libxfce4ui
, xfce4-appfinder
, xfce4-session
, xfce4-settings
, xfce4-terminal
, xfconf
, xfwm4
, xfce4-panel
, xfdesktop
, thunar
, mousepad
}:

let
  fonts = writeText "wldk-session-fonts.conf" ''
    <?xml version="1.0"?>
    <!DOCTYPE fontconfig SYSTEM "urn:fontconfig:fonts.dtd">
    <fontconfig>
      ${lib.concatMapStrings (f: "<dir>${f}/share/fonts</dir>\n  ")
        [ dejavu_fonts noto-fonts noto-fonts-cjk-sans noto-fonts-color-emoji hack-font ]}
      <dir prefix="xdg">fonts</dir>
      <cachedir prefix="xdg">fontconfig</cachedir>
      <include ignore_missing="yes">${fontconfig.out}/etc/fonts/conf.d</include>
      <include ignore_missing="yes" prefix="xdg">fontconfig/conf.d</include>
      <include ignore_missing="yes" prefix="xdg">fontconfig/fonts.conf</include>
    </fontconfig>
  '';
  # hyprland-session's default, unless you have ~/.config/hypr/hyprland.lua
  # (other than the one Hyprland writes when it finds none).
  # No animations, blur or shadows: each costs CPU on a software renderer,
  # and every changed pixel travels to your terminal.
  hyprlandConfig = writeText "hyprland.lua" ''
    local terminal = "foot"
    hl.config({
        decoration = {
            shadow = { enabled = false },
            blur = { enabled = false },
        },
        animations = { enabled = false },
        misc = { disable_hyprland_logo = true },
    })
    hl.bind("SUPER + Return", hl.dsp.exec_cmd(terminal))
    hl.bind("CTRL + ALT + T", hl.dsp.exec_cmd(terminal))
    hl.bind("SUPER + C", hl.dsp.window.close())
    hl.bind("SUPER + M", hl.dsp.exec_cmd("hyprctl dispatch 'hl.dsp.exit()'"))
  '';
  # ssh from a Mac sends LANG=en_US.UTF-8; C.UTF-8 is built into glibc.
  locales = glibcLocales.override { allLocales = false; locales = [ "en_US.UTF-8/UTF-8" ]; };
  # Without --config-file it reads /etc/dbus-1/session.conf, which only
  # NixOS has. This one finds services through XDG_DATA_DIRS.
  dbusRun = "dbus-run-session --config-file=${dbus.out}/share/dbus-1/session.conf";
  # Without NixOS's /run/opengl-driver, Nix's mesa for a desktop that draws
  # with EGL (on a server with no GPU, the llvmpipe software renderer).
  # This reaches the desktop only: wldk's monitor finds a real GPU's driver
  # in /run/opengl-driver or not at all.
  mesaEnv = ''
    if [ ! -e /run/opengl-driver ]; then
      export __EGL_VENDOR_LIBRARY_FILENAMES="''${__EGL_VENDOR_LIBRARY_FILENAMES:-${mesa}/share/glvnd/egl_vendor.d/50_mesa.json}"
      export GBM_BACKENDS_PATH="''${GBM_BACKENDS_PATH:-${mesa}/lib/gbm}"
      export LIBGL_DRIVERS_PATH="''${LIBGL_DRIVERS_PATH:-${mesa}/lib/dri}"
    fi
  '';

  mkSession = { name, paths, pathsToLink ? [ ], run }:
    let
      env = buildEnv {
        name = "${name}-env";
        paths = paths ++ [ dbus hicolor-icon-theme xdg-user-dirs ];
        pathsToLink = [ "/bin" "/share" "/etc/xdg" ] ++ pathsToLink;
      };
    in
    writeShellScriptBin name ''
      export FONTCONFIG_FILE="''${FONTCONFIG_FILE:-${fonts}}"
      export LOCALE_ARCHIVE="''${LOCALE_ARCHIVE:-${locales}/lib/locale/locale-archive}"
      export PATH="${env}/bin:$PATH"
      export XDG_DATA_DIRS="${env}/share:''${XDG_DATA_DIRS:-/usr/local/share:/usr/share}"
      export XDG_CONFIG_DIRS="${env}/etc/xdg:''${XDG_CONFIG_DIRS:-/etc/xdg}"
      export XCURSOR_PATH="${env}/share/icons''${XCURSOR_PATH:+:$XCURSOR_PATH}"
      ${run env}
    '';
in
{
  sway-session = mkSession {
    name = "sway-session";
    paths = [ sway-unwrapped swaybg foot wmenu ];
    # sway's own default config unless you have one.
    run = env: ''
      config=""
      for c in "''${XDG_CONFIG_HOME:-$HOME/.config}/sway/config" "$HOME/.sway/config"; do
        [ -f "$c" ] && config=$c && break
      done
      exec sway -c "''${config:-${sway-unwrapped}/etc/sway/config}" "$@"
    '';
  };

  plasma-session = mkSession {
    name = "plasma-session";
    # The package list of NixOS's plasma6 module, minus hardware and PAM bits.
    paths = with kdePackages; [
      qtwayland qtsvg qtimageformats
      frameworkintegration kauth kcoreaddons kded kfilemetadata kguiaddons
      kiconthemes kimageformats kio kio-extras kpackage kservice kwallet
      plasma-activities solid
      kwin kscreen libkscreen kscreenlocker kactivitymanagerd kde-cli-tools
      kglobalacceld plasma-desktop plasma-workspace
      libplasma plasma-integration
      breeze breeze-icons ocean-sound-theme qqc2-breeze-style qqc2-desktop-style
      kdeplasma-addons kmenuedit systemsettings kcmutils
      konsole dolphin
      # No screen locking, by default: the way in is ssh, and Nix's PAM
      # cannot check a password outside NixOS (it wants NixOS's setuid
      # unix_chkpwd), so a locked screen could never be unlocked. (Logind
      # can still lock it, and unlock it: loginctl unlock-session.)
      (writeTextDir "etc/xdg/kscreenlockerrc" ''
        [Daemon]
        Autolock=false
        LockOnResume=false
      '')
      (writeTextDir "etc/xdg/kdeglobals" ''
        [KDE Action Restrictions]
        action/lock_screen=false
      '')
    ];
    pathsToLink = [ "/lib/qt-6" "/libexec" ];
    run = env: ''
      export QT_PLUGIN_PATH="${env}/lib/qt-6/plugins"
      export QML_IMPORT_PATH="${env}/lib/qt-6/qml"
      export QML2_IMPORT_PATH="${env}/lib/qt-6/qml"
      export NIXPKGS_QT6_QML_IMPORT_PATH="${env}/lib/qt-6/qml"
      export KPACKAGE_DEP_RESOLVERS_PATH="${kdePackages.frameworkintegration.out}/libexec/kf6/kpackagehandlers"
      # KWin 6.8 and later draw with EGL only: on a GPU, or in software into
      # /dev/udmabuf (often root:kvm 0660). Without either, wldk names a
      # device that only displays, if there is one, and KWin draws on that
      # only when told to.
      ${mesaEnv}
      if [ -z "''${KWIN_RENDER_NODES+x}" ] && ! compgen -G "/dev/dri/renderD*" >/dev/null; then
        for card in /dev/dri/card*; do
          if [ -r "$card" ] && [ -w "$card" ]; then
            export KWIN_RENDER_NODES=$card
            break
          fi
        done
      fi
      # A Plasma that ended locked leaves its logind session's LockedHint
      # set, and the next one started in that session locks at once.
      dbus-send --system --print-reply --dest=org.freedesktop.login1 \
        /org/freedesktop/login1/session/auto \
        org.freedesktop.login1.Session.SetLockedHint boolean:false \
        >/dev/null 2>&1 || true
      exec ${dbusRun} startplasma-wayland "$@"
    '';
  };

  # Hyprland, which draws into GPU buffers only: it needs a machine with a
  # DRM device.
  hyprland-session = mkSession {
    name = "hyprland-session";
    paths = [ hyprland foot ];
    run = env: ''
      ${mesaEnv}
      # Yours, unless it is the one Hyprland wrote itself on a first run.
      config="''${XDG_CONFIG_HOME:-$HOME/.config}/hypr/hyprland.lua"
      if [ ! -f "$config" ] || ${gnugrep}/bin/grep -q "AUTOGENERATED HYPRLAND CONFIG" "$config"; then
        config=${hyprlandConfig}
      fi
      exec ${dbusRun} start-hyprland --no-nixgl -- --config "$config" "$@"
    '';
  };

  # An X11 desktop: run it as `wldk --x11 -- xfce-session`.
  xfce-session = mkSession {
    name = "xfce-session";
    # The package list of NixOS's xfce module.
    paths = [
      glib gtk3.out gnome-themes-extra adwaita-icon-theme tango-icon-theme xfce4-icon-theme
      desktop-file-utils shared-mime-info
      xfce4-exo garcon libxfce4ui xfce4-appfinder xfce4-session xfce4-settings
      xfce4-terminal xfconf xfwm4 xfce4-panel xfdesktop thunar mousepad
    ];
    pathsToLink = [ "/lib/gio" "/lib/gtk-3.0" ];
    run = env: ''
      export GIO_EXTRA_MODULES="${env}/lib/gio/modules"
      exec ${dbusRun} xfce4-session "$@"
    '';
  };
}

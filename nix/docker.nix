# An ssh-able box with wldk: `ssh -t -p 2222 dev@host wldk -- COMMAND`.
{ lib
, dockerTools
, buildEnv
, writeText
, writeShellScript
, wldk
, sessions
, sway-unwrapped
, bashInteractive
, coreutils
, findutils
, gnugrep
, gnused
, procps
, less
, ncurses
, kitty
, ghostty
, openssh
, tini
, tzdata
, python3
, grim
, wlr-randr
, hyprland
, xrandr
, iproute2
}:

let
  user = "dev";
  uid = "1000";
  zoneinfo = "${tzdata}/share/zoneinfo";

  sshdConfig = writeText "sshd_config" ''
    Port 22
    HostKey /etc/ssh/ssh_host_ed25519_key
    PubkeyAuthentication yes
    PasswordAuthentication no
    KbdInteractiveAuthentication no
    PermitRootLogin no
    UsePAM no
    AuthorizedKeysFile .ssh/authorized_keys
    PidFile /run/sshd.pid
    PrintMotd no
    # sshd's built-in PATH points at FHS directories this image does not have.
    SetEnv PATH=/bin XDG_RUNTIME_DIR=/run/user/${uid} TERMINFO_DIRS=/share/terminfo TZDIR=${zoneinfo}
    AcceptEnv LANG LC_*
    Subsystem sftp internal-sftp
  '';

  entrypoint = writeShellScript "wldk-entrypoint" ''
    set -eu
    mkdir -p /run/user/${uid} /etc/ssh
    chown ${uid}:${uid} /run/user/${uid}
    chmod 700 /run/user/${uid}
    chmod 1777 /tmp
    # sshd sessions do not inherit the container's environment, so a TZ
    # given to `docker run -e TZ=...` becomes /etc/localtime for everyone.
    if [ -n "''${TZ:-}" ] && [ -f "${zoneinfo}/$TZ" ]; then
      ln -sf "${zoneinfo}/$TZ" /etc/localtime
    fi
    if [ ! -f /etc/ssh/ssh_host_ed25519_key ]; then
      ssh-keygen -q -t ed25519 -N "" -f /etc/ssh/ssh_host_ed25519_key
    fi
    keys=/home/${user}/.ssh/authorized_keys
    install -d -m 700 -o ${uid} -g ${uid} /home/${user}/.ssh
    : > "$keys"
    if [ -n "''${SSH_AUTHORIZED_KEYS:-}" ]; then
      printf '%s\n' "$SSH_AUTHORIZED_KEYS" >> "$keys"
    fi
    if [ -f /authorized_keys ]; then
      cat /authorized_keys >> "$keys"
    fi
    chown ${uid}:${uid} "$keys"
    chmod 600 "$keys"
    if [ ! -s "$keys" ]; then
      echo "wldk-entrypoint: no keys: set SSH_AUTHORIZED_KEYS or mount /authorized_keys" >&2
    fi
    exec /bin/sshd -D -e -f ${sshdConfig}
  '';

  mkImage = { name, extra ? [ ], build ? dockerTools.buildLayeredImage }:
    build {
      inherit name;
      tag = "latest";
      contents = [
        (buildEnv {
          name = "${name}-root";
          paths = [
            wldk
            bashInteractive
            coreutils
            findutils
            gnugrep
            gnused
            procps
            less
            ncurses
            # TERM over ssh is xterm-kitty / xterm-ghostty; ncurses has
            # neither name, and ghostty's own entry wins over ncurses' copy.
            kitty.terminfo
            (lib.hiPrio ghostty.terminfo)
            openssh
          ] ++ extra;
          pathsToLink = [ "/bin" "/share/terminfo" ];
        })
      ];
      fakeRootCommands = ''
        mkdir -p etc/ssh root tmp run var/empty home/${user}
        chmod 1777 tmp
        chmod 755 var/empty
        chown ${uid}:${uid} home/${user}
        chmod 755 home/${user}
        cp ${openssh}/etc/ssh/moduli etc/ssh/moduli
        cat > etc/passwd <<PASSWD
        root:x:0:0:root:/root:/bin/bash
        sshd:x:74:74:sshd privsep:/var/empty:/bin/false
        ${user}:x:${uid}:${uid}:${user}:/home/${user}:/bin/bash
        nobody:x:65534:65534:nobody:/var/empty:/bin/false
        PASSWD
        cat > etc/group <<GROUP
        root:x:0:
        sshd:x:74:
        ${user}:x:${uid}:
        nobody:x:65534:
        GROUP
        cat > etc/shadow <<SHADOW
        root:*:1::::::
        sshd:*:1::::::
        ${user}:*:1::::::
        nobody:*:1::::::
        SHADOW
        chmod 600 etc/shadow
        sed -i 's/^ *//' etc/passwd etc/group etc/shadow
      '';
      enableFakechroot = false;
      config = {
        Entrypoint = [ "${tini}/bin/tini" "--" "${entrypoint}" ];
        Env = [ "PATH=/bin" "TERMINFO_DIRS=/share/terminfo" "TZDIR=${zoneinfo}" ];
        ExposedPorts."22/tcp" = { };
      };
    };
  desktops = lib.filter lib.isDerivation (builtins.attrValues sessions);
in
{
  # No desktop: bring your own command.
  image = mkImage { name = "wldk"; };
  # With the example sessions (sessions.nix).
  desktopsImage = mkImage { name = "wldk-desktops"; extra = desktops; };
  # The desktops plus what the end-to-end test needs (swaymsg drives the
  # nested sway, hyprctl reads Hyprland, wlr-randr the virtual monitor), and
  # tc to make a slow link for the benchmark. Streamed (`./result | podman
  # load`): it is loaded once per build, so compressing it only costs time.
  testImage = mkImage {
    name = "wldk-test";
    build = dockerTools.streamLayeredImage;
    extra = desktops ++ [ python3 grim wlr-randr sway-unwrapped xrandr hyprland iproute2 ];
  };
}

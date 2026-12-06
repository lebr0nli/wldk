{ lib
, rustPlatform
, makeWrapper
, libxkbcommon
, xkeyboard_config
, xwayland
, pixman
, libglvnd
}:

let
  root = ./..;
in
rustPlatform.buildRustPackage {
  pname = "wldk";
  version = (lib.importTOML (root + "/Cargo.toml")).package.version;

  src = lib.fileset.toSource {
    inherit root;
    fileset = lib.fileset.unions [
      (root + "/Cargo.toml")
      (root + "/Cargo.lock")
      (root + "/src")
      (root + "/monitor")
    ];
  };
  cargoLock = {
    lockFile = root + "/Cargo.lock";
    # Smithay, at a commit (monitor/Cargo.toml).
    outputHashes."smithay-0.7.0" = "sha256-EA4LDa8szF5lyq0/qH85KHK5f/sfWIze9TH3zVdEYgo=";
  };

  nativeBuildInputs = [ makeWrapper ];
  buildInputs = [ libxkbcommon pixman ];
  # The keymap tests compile a US layout.
  preCheck = ''
    export XKB_CONFIG_ROOT=${xkeyboard_config}/share/X11/xkb
  '';

  # On PATH wldk needs only Xwayland, for --x11: the virtual monitor is
  # linked in, and the desktop is the user's command.
  postInstall = ''
    wrapProgram $out/bin/wldk --prefix PATH : ${lib.makeBinPath [ xwayland ]}
  '';
  # For a GPU (monitor/src/gpu.rs): libEGL, loaded at run time. Its
  # driver is the system's, in /run/opengl-driver, as for any Nix program.
  # After fixup, which drops what is not linked.
  postFixup = ''
    patchelf --add-rpath ${lib.makeLibraryPath [ libglvnd ]} $out/bin/.wldk-wrapped
  '';

  meta = {
    description = "Wayland display over the kitty graphics protocol, in your terminal";
    license = lib.licenses.mit;
    platforms = lib.platforms.linux;
    mainProgram = "wldk";
  };
}

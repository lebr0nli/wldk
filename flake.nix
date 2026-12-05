{
  description = "wldk: Wayland display over the kitty graphics protocol";

  inputs.nixpkgs.url = "github:NixOS/nixpkgs/nixos-unstable";

  outputs = { self, nixpkgs }:
    let
      lib = nixpkgs.lib;
      systems = [ "x86_64-linux" "aarch64-linux" ];
      forAll = f: lib.genAttrs systems (system: f nixpkgs.legacyPackages.${system});
    in
    {
      packages = forAll (pkgs:
        let
          wldk = pkgs.callPackage ./nix/wldk.nix { };
          sessions = lib.filterAttrs (_: lib.isDerivation) (pkgs.callPackage ./nix/sessions.nix { });
          images = pkgs.callPackage ./nix/docker.nix { inherit wldk sessions; };
        in
        sessions // {
          inherit wldk;
          default = wldk;
          docker = images.image;
          docker-desktops = images.desktopsImage;
          docker-test = images.testImage;
        });

      checks = forAll (pkgs: {
        wldk = self.packages.${pkgs.system}.wldk;
      });

      devShells = forAll (pkgs: {
        default = pkgs.mkShell {
          packages = with pkgs; [ cargo rustc clippy rustfmt libxkbcommon pixman ];
        };
      });
    };
}

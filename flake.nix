{
  description = "Vena: a headless, end-to-end encrypted Matrix client for agents";

  inputs.nixpkgs.url = "github:NixOS/nixpkgs/nixos-unstable";

  outputs =
    { self, nixpkgs }:
    let
      inherit (nixpkgs) lib;
      forAllSystems =
        f:
        lib.genAttrs [ "x86_64-linux" "aarch64-linux" ] (system: f nixpkgs.legacyPackages.${system});
    in
    {
      packages = forAllSystems (pkgs: rec {
        blood = pkgs.callPackage ./nix/blood.nix { };
        vena = pkgs.callPackage ./nix/vena.nix { inherit blood; };
        default = vena;
      });
    };
}

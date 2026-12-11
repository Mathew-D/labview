{
  description = "LabView — lab machine screen monitor";

  inputs = {
    nixpkgs.url = "github:NixOS/nixpkgs/nixos-unstable";
    crane.url = "github:ipetkov/crane";
  };

  outputs =
    { self, nixpkgs, crane }:
    let
      systems = [ "x86_64-linux" "aarch64-linux" ];
      forAll = nixpkgs.lib.genAttrs systems;
    in
    {
      packages = forAll (system:
        let
          pkgs = nixpkgs.legacyPackages.${system};
          craneLib = crane.mkLib pkgs;

          # winit dlopens the wayland/xkb libs at runtime; the *-sys crates
          # link some of these at build time. LD_LIBRARY_PATH covers the rest.
          rtLibs = with pkgs; [
            wayland
            libxkbcommon
            fontconfig
            freetype
            libGL
            libx11
            libxcb
            libXcursor
            libXi
            libXrandr
            libXrender
            libXtst
            libxshmfence
            expat
            zlib
          ];

          # crane builds each crate as its own derivation, so deps are
          # cached in /nix/store and only labview itself rebuilds on changes
          app = craneLib.buildPackage {
            src = craneLib.cleanCargoSource ./.;
            strictDeps = true;
            nativeBuildInputs = [ pkgs.pkg-config ];
            buildInputs = rtLibs;
          };
        in
        {
          # raw cargo-built package — used by `nix bundle` for the
          # self-contained binary distribution
          app = app;
          default = pkgs.symlinkJoin {
            name = "labview";
            paths = [ app ];
            nativeBuildInputs = [ pkgs.makeWrapper ];
            postBuild = ''
              wrapProgram $out/bin/labview \
                --prefix LD_LIBRARY_PATH : ${pkgs.lib.makeLibraryPath rtLibs}

              # desktop entry + icon so `nix profile install` shows up
              # in the applications menu with the right Exec path
              mkdir -p $out/share/applications $out/share/pixmaps
              cp ${./icon.png} $out/share/pixmaps/labview.png
              printf '%s\n' \
                '[Desktop Entry]' \
                'Type=Application' \
                'Name=LabView' \
                'Comment=Lab machine screen monitor' \
                "Exec=$out/bin/labview" \
                "Icon=$out/share/pixmaps/labview.png" \
                'Terminal=false' \
                'Categories=Utility;' \
                'StartupWMClass=labview' \
                > $out/share/applications/labview.desktop
            '';
          };
        });

      apps = forAll (system: {
        default = {
          type = "app";
          program = "${self.packages.${system}.default}/bin/labview";
        };
      });
    };
}

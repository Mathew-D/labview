{
  description = "LabView — lab machine screen monitor";

  inputs.nixpkgs.url = "github:NixOS/nixpkgs/nixos-unstable";

  outputs =
    { self, nixpkgs }:
    let
      systems = [ "x86_64-linux" "aarch64-linux" ];
      forAll = nixpkgs.lib.genAttrs systems;
    in
    {
      packages = forAll (system:
        let
          pkgs = nixpkgs.legacyPackages.${system};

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

          app = pkgs.rustPlatform.buildRustPackage {
            pname = "labview";
            version = "0.1.0";
            src = ./.;
            cargoLock.lockFile = ./Cargo.lock;
            cargoHash = "sha256-AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA=";
            nativeBuildInputs = [ pkgs.pkg-config ];
            buildInputs = rtLibs;
            meta.mainProgram = "labview";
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

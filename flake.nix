{
  description = "WayKey - Wayland-first keyboard remapper, hotstring expander, and macro daemon";

  inputs = {
    nixpkgs.url = "github:NixOS/nixpkgs/nixos-unstable";
  };

  outputs =
    { self, nixpkgs }:
    let
      supportedSystems = [
        "x86_64-linux"
        "aarch64-linux"
      ];
      forAllSystems = nixpkgs.lib.genAttrs supportedSystems;
    in
    {
      packages = forAllSystems (
        system:
        let
          pkgs = nixpkgs.legacyPackages.${system};
          inherit (pkgs) lib;

          runtimeLibs = with pkgs; [
            wayland
            libxkbcommon
            libGL
            fontconfig
            freetype
          ];

          waykey = pkgs.rustPlatform.buildRustPackage {
            pname = "waykey";
            version = "0.1.0";

            src = lib.cleanSource ./.;

            cargoLock = {
              lockFile = ./Cargo.lock;
            };

            nativeBuildInputs = with pkgs; [
              pkg-config
              makeWrapper
            ];

            buildInputs = runtimeLibs ++ [
              pkgs.expat
            ];

            postInstall = ''
              install -Dm644 packaging/99-waykey.rules $out/lib/udev/rules.d/99-waykey.rules

              install -Dm644 packaging/waykeyd.service $out/lib/systemd/user/waykeyd.service
              substituteInPlace $out/lib/systemd/user/waykeyd.service \
                --replace-fail "%h/.local/bin/waykeyd" "$out/bin/waykeyd"

              install -Dm644 packaging/waykey.desktop $out/share/applications/waykey.desktop
              substituteInPlace $out/share/applications/waykey.desktop \
                --replace-fail "Exec=waykey-gui" "Exec=$out/bin/waykey-gui"

              install -Dm644 packaging/waykey.svg $out/share/icons/hicolor/scalable/apps/waykey.svg
            '';

            postFixup = ''
              wrapProgram $out/bin/waykey-gui \
                --prefix LD_LIBRARY_PATH : "${lib.makeLibraryPath runtimeLibs}"

              wrapProgram $out/bin/waykeyd \
                --prefix PATH : "${lib.makeBinPath [ pkgs.wl-clipboard ]}"
            '';

            meta = with lib; {
              description = "Wayland-native keyboard remapper, hotstring expander, and macro daemon";
              homepage = "https://github.com/x7ssss/waykey";
              license = licenses.gpl3Only;
              platforms = platforms.linux;
              mainProgram = "waykeyd";
            };
          };
        in
        {
          inherit waykey;
          default = waykey;
        }
      );

      devShells = forAllSystems (
        system:
        let
          pkgs = nixpkgs.legacyPackages.${system};
          inherit (pkgs) lib;

          runtimeLibs = with pkgs; [
            wayland
            libxkbcommon
            libGL
            fontconfig
            freetype
          ];
        in
        {
          default = pkgs.mkShell {
            inputsFrom = [ self.packages.${system}.waykey ];

            packages = with pkgs; [
              cargo
              rustc
              rustfmt
              clippy
              rust-analyzer
              wl-clipboard
            ];

            LD_LIBRARY_PATH = lib.makeLibraryPath runtimeLibs;
          };
        }
      );
    };
}

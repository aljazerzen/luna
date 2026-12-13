{
  description = "luna — stream a Plasma/Wayland desktop to Moonlight";

  inputs = {
    nixpkgs.url = "github:NixOS/nixpkgs/nixos-unstable";
    flake-utils.url = "github:numtide/flake-utils";
  };

  outputs = { self, nixpkgs, flake-utils }:
    flake-utils.lib.eachSystem [ "x86_64-linux" "aarch64-linux" ] (system:
      let
        pkgs = import nixpkgs { inherit system; };
        lib = pkgs.lib;

        nativeBuildInputs = with pkgs; [
          pkg-config
          rustPlatform.bindgenHook # libclang for pipewire-sys bindgen
          cmake # aws-lc-sys
          perl
          go
        ];

        buildInputs = with pkgs; [
          pipewire
          libopus
          vulkan-loader
          vulkan-headers
          dbus
          aws-lc # aws-lc-sys links the system library in nixpkgs
        ];

        # Loaded at runtime (Vulkan through the loader, not linked).
        runtimeLibs = with pkgs; [ vulkan-loader pipewire dbus ];

        luna = pkgs.rustPlatform.buildRustPackage {
          pname = "luna";
          version = (lib.importTOML ./Cargo.toml).package.version;
          src = lib.cleanSourceWith {
            src = ./.;
            filter = path: type:
              let base = baseNameOf path; in
              !(base == "target" || base == "result" || lib.hasSuffix ".md" base && base != "README.md");
          };
          cargoLock.lockFile = ./Cargo.lock;

          nativeBuildInputs = nativeBuildInputs ++ [ pkgs.makeWrapper ];
          inherit buildInputs;

          # The tests bind sockets on loopback, which the sandbox allows.
          doCheck = true;
          cargoTestFlags = [ "--lib" ];

          postInstall = ''
            wrapProgram $out/bin/luna \
              --prefix LD_LIBRARY_PATH : ${lib.makeLibraryPath runtimeLibs}
            install -Dm644 contrib/luna.service $out/lib/systemd/user/luna.service
            substituteInPlace $out/lib/systemd/user/luna.service \
              --replace-fail @bindir@ $out/bin
          '';

          meta = {
            description = "Stream a screen or window of a Wayland desktop to Moonlight";
            license = lib.licenses.bsd2;
            mainProgram = "luna";
            platforms = lib.platforms.linux;
          };
        };
      in
      {
        packages.default = luna;
        packages.luna = luna;

        apps.default = flake-utils.lib.mkApp { drv = luna; };

        devShells.default = pkgs.mkShell {
          inherit buildInputs;
          nativeBuildInputs = nativeBuildInputs ++ (with pkgs; [
            cargo
            rustc
            rustfmt
            clippy
            rust-analyzer

            # Testing / debugging
            moonlight-qt
            ffmpeg
            vulkan-tools
            pipewire # pw-dump, pw-top
            shaderc # glslc, for shaders/scale.comp
          ]);

          LD_LIBRARY_PATH = lib.makeLibraryPath runtimeLibs;
          RUST_LOG = "luna=debug,info";
        };
      });
}

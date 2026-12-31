{
  description = "A post-modern text editor.";

  inputs = {
    nixpkgs.url = "github:nixos/nixpkgs/nixos-unstable";
    rust-overlay = {
      url = "github:oxalica/rust-overlay";
      inputs.nixpkgs.follows = "nixpkgs";
    };
  };

  outputs =
    {
      self,
      nixpkgs,
      rust-overlay,
      ...
    }:
    let
      inherit (nixpkgs) lib;
      eachSystem = lib.genAttrs lib.systems.flakeExposed;
      pkgsFor = eachSystem (
        system:
        import nixpkgs {
          localSystem.system = system;
          overlays = [
            (import rust-overlay)
            self.overlays.helix
          ];
        }
      );
      msrvFor = lib.mapAttrs (
        _: pkgs: pkgs.pkgsBuildHost.rust-bin.fromRustupToolchainFile ./rust-toolchain.toml
      ) pkgsFor;
      gitRev = self.rev or self.dirtyRev or null;
    in
    {
      packages = eachSystem (system: {
        inherit (pkgsFor.${system}) helix;
        /*
          The default Helix build. Uses the latest stable Rust toolchain, and unstable
          nixpkgs.

          The build inputs can be overridden with the following:

          packages.${system}.default.override { rustToolchain = toolchain; };
        */
        default = self.packages.${system}.helix;
      });
      checks = lib.mapAttrs (system: rustToolchain: {
        helix = self.packages.${system}.helix.override { inherit rustToolchain; };
      }) msrvFor;

      devShells = lib.mapAttrs (system: pkgs: {
        default =
          let
            toolchain = msrvFor.${system};
            terminaSrc = import ./termina.nix { inherit pkgs; };
            cargoConfig = pkgs.writeText "helix-cargo-paths.toml" ''
              paths = ["${terminaSrc}"]
            '';
            cargoWrapper = pkgs.writeShellScriptBin "cargo" ''
              exec ${toolchain}/bin/cargo --config ${cargoConfig} "$@"
            '';
            # Generate the registry-based graph without embedding a Nix store path.
            crate2nixWrapper = pkgs.writeShellScriptBin "crate2nix" ''
              export PATH="${toolchain}/bin:$PATH"
              exec ${lib.getExe pkgs.crate2nix} "$@"
            '';
            commonRustFlagsEnv = "-C link-arg=-fuse-ld=lld -C target-cpu=native --cfg tokio_unstable";
            platformRustFlagsEnv = lib.optionalString pkgs.stdenv.hostPlatform.isLinux "-Clink-arg=-Wl,--no-rosegment";
          in
          pkgs.mkShell {
            nativeBuildInputs =
              with pkgs;
              [
                toolchain
                crate2nixWrapper
                git
                lld
                cargo-flamegraph
                rust-bin.nightly.latest.rust-analyzer
                mdbook
              ]
              ++ (lib.optional (stdenv.hostPlatform.isx86_64 && stdenv.hostPlatform.isLinux) cargo-tarpaulin)
              ++ (lib.optional stdenv.hostPlatform.isLinux lldb);
            shellHook = ''
              export PATH="${cargoWrapper}/bin:$PATH"
              export RUST_BACKTRACE="1"
              export RUSTFLAGS="''${RUSTFLAGS:-""} ${commonRustFlagsEnv} ${platformRustFlagsEnv}"
            '';
          };
      }) pkgsFor;

      overlays = {
        helix = final: prev: {
          helix = final.callPackage ./default.nix {
            inherit gitRev;
            rustPlatform = null;
          };
        };

        default = self.overlays.helix;
      };
    };
}

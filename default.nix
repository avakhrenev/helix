# Helix flake package
#
# `grammarOverlays` can be used to override the normal helix `languages.toml`
# grammars with those from nixpkgs if that behavior is desired using the
# following snippet as an argument to the `.override` of this package. There is
# one extra setting, and that is the `passthru.SHARED_LIB` for the tree-sitter
# grammar. If the tree-sitter parser is built and is not in the file `parser`,
# then this can be set to the required path in the root of the package. Being
# that it is a `passthru` variable, it will not require a rebuild of the
# overridden package should that path change.
#
# Note: This may cause incompatibility overriding all of the grammars like this.
#       Be sure that the nixpkgs grammar works with the version of helix being
#       built here!
#
# ```nix
# grammarOverlays = [
#   (final: prev:
#   builtins.mapAttrs (k: v:
#       pkgs.tree-sitter-grammars."tree-sitter-${k}" or v
#   ) prev)
# ];
# ```
{
  lib,
  pkgs,
  rustToolchain ? null,
  rustPlatform ? null,
  callPackage,
  runCommand,
  installShellFiles,
  formats,
  gitRev ? null,
  grammarOverlays ? [ ],
  includeGrammarIf ? _: true,
}:
let
  cargoTOML = lib.importTOML ./helix-term/Cargo.toml;
  wsTOML = lib.importTOML ./Cargo.toml;
  version = wsTOML.workspace.package.version;

  # Remove the grammars built in `grammars.nix` from the languages.toml during
  # the build. Anything else is kept in for the user to build with `hx -g`
  languages_all = lib.importTOML ./languages.toml;
  languages_min = (formats.toml { }).generate "helix-languages.toml" (
    (builtins.removeAttrs languages_all [ "grammar" ])
    // {
      grammar = builtins.filter (g: !builtins.elem g.name grammars.names) languages_all.grammar;
    }
  );

  # Next we actually need to build the grammars and the runtime directory
  # that they reside in. It is built by calling the derivation in the
  # grammars.nix file, then taking the runtime directory in the git repo
  # and hooking symlinks up to it.
  grammars = callPackage ./grammars.nix {
    languagesConfig = languages_all;
    lockedGrammars = lib.importJSON ./grammars.json;
    inherit grammarOverlays includeGrammarIf;
  };
  runtimeDir = runCommand "helix-runtime" { } ''
    mkdir -vp $out
    ln -vs -t $out ${./runtime}/*
    rm -vf $out/grammars
    ln -vs ${grammars} $out/grammars
  '';

  crateOverrides = {
    termina = _: { src = import ./termina.nix { inherit pkgs; }; };
    helix-loader = _: {
      HELIX_NIX_BUILD = "1";
      postPatch = ''
        cp ${languages_min} ../languages.toml
      '';
    };
    helix-view = _: {
      postPatch = ''
        cp ${./theme.toml} ../theme.toml
        cp ${./base16_theme.toml} ../base16_theme.toml
      '';
    };
    helix-term = _: {
      inherit (cargoTOML.package) description;
      HELIX_DISABLE_AUTO_GRAMMAR_BUILD = "1";
      # Match Cargo's release codegen parallelism for the executable crate.
      codegenUnits = 16;
      extraRustcOpts = [ "-C lto=thin" ];
      postPatch = lib.optionalString pkgs.stdenv.hostPlatform.isWindows ''
        mkdir -p ../contrib
        cp ${./contrib/helix-256p.ico} ../contrib/helix-256p.ico
      '';
    };
    tokio = _: {
      extraRustcOpts = [
        "--cfg"
        "tokio_unstable"
      ];
    };
  };

  workspaceCrateRoots = lib.listToAttrs (
    map (
      member:
      let
        root = ./. + "/${member}";
        manifest = lib.importTOML (root + "/Cargo.toml");
      in
      lib.nameValuePair manifest.package.name root
    ) wsTOML.workspace.members
  );

  # Regenerate Cargo.nix with crate2nix generate after changing the Cargo graph.
  cargoGraph = import ./Cargo.nix {
    inherit pkgs;
    # Keep crate overrides explicit (tokio_unstable is set in crateOverrides, and
    # `.cargo/config.toml`'s `-crt-static` should not override Nix cross/musl targets).
    crate2nixConfig = {
      dotCargoConfig = false;
    };
    buildRustCrateForPkgs =
      cratePkgs:
      if rustToolchain != null then
        cratePkgs.buildRustCrate.override {
          rustc = rustToolchain;
          cargo = rustToolchain;
        }
      else if rustPlatform != null then
        cratePkgs.buildRustCrate.override {
          inherit (rustPlatform.rust) rustc cargo;
        }
      else
        cratePkgs.buildRustCrate;
    defaultCrateOverrides =
      pkgs.defaultCrateOverrides
      // crateOverrides
      // lib.mapAttrs (
        name: root: crate:
        let
          fs = lib.fileset;
        in
        (crateOverrides.${name} or (_: { })) crate
        // {
          # The package build compiles libraries and binaries. Build inputs
          # outside a crate's src directory can be added in its override.
          src = fs.toSource {
            inherit root;
            fileset = fs.unions [
              (root + "/Cargo.toml")
              (root + "/src")
              (fs.maybeMissing (root + "/build.rs"))
            ];
          };
        }
      ) workspaceCrateRoots;
  };
  helix-bin = cargoGraph.workspaceMembers.helix-term.build;
  executable = "${cargoTOML.package.default-run}${pkgs.stdenv.hostPlatform.extensions.executable}";
  revision = if gitRev == null then "" else lib.substring 0 8 gitRev;
  helix-unwrapped =
    runCommand "helix-unwrapped-${version}"
      {
        inherit version;
        nativeBuildInputs = [ installShellFiles ];
        passthru.binary = helix-bin;

        meta = {
          inherit (wsTOML.workspace.package) homepage;
          inherit (cargoTOML.package) description;
          mainProgram = cargoTOML.package.default-run;
          license = lib.licenses.mpl20;
        };
      }
      ''
        mkdir -p $out/bin $out/lib
        cp ${helix-bin}/bin/${executable} $out/bin/
        printf '%s\n' ${lib.escapeShellArg revision} > $out/bin/.helix-revision
        installShellCompletion ${./contrib/completion}/hx.{bash,fish,zsh}
        mkdir -p $out/share/{applications,icons/hicolor/{256x256,scalable}/apps}
        cp ${./contrib/Helix.desktop} $out/share/applications/Helix.desktop
        cp ${./logo.svg} $out/share/icons/hicolor/scalable/apps/helix.svg
        cp ${./contrib/helix.png} $out/share/icons/hicolor/256x256/apps/helix.png
      '';
in
# Helix falls back to the `runtime` directory next to its executable, so put the
# runtime there instead of setting `HELIX_RUNTIME`, which would override the
# user's own and leak into child processes.
runCommand "helix-${helix-unwrapped.version}"
  {
    inherit (helix-unwrapped) version meta;

    passthru = {
      unwrapped = helix-unwrapped;
      inherit runtimeDir grammars;
    };
  }
  ''
    cp -r ${helix-unwrapped} $out
    chmod -R u+w $out
    mkdir -p $out/libexec/helix
    ln -s ${runtimeDir} $out/libexec/helix/runtime
    mv "$out/bin/.helix-revision" "$out/libexec/helix/"
    for f in $out/bin/*; do
      mv "$f" $out/libexec/helix/
      ln -s "../libexec/helix/$(basename "$f")" "$f"
    done
  ''

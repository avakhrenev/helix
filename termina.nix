{ pkgs }:

pkgs.applyPatches {
  name = "termina-patched";
  src = pkgs.fetchFromGitHub {
    owner = "helix-editor";
    repo = "termina";
    # Keep this revision aligned with the termina version in Cargo.toml.
    rev = "6f7871364af18f2a36a2be28cfc658fea130992c";
    hash = "sha256-o0kEqbOZ0PdB7fDtuBgEsXWzooCqeuSQFJxvJw01i1s=";
  };
  patches = [ ./patches/termina-base-layout-key.patch ];
}

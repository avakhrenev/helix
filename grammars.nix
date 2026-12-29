{
  stdenv,
  lib,
  pkgs,
  runCommand,
  tree-sitter,
  languagesConfig ? lib.importTOML ./languages.toml,
  lockedGrammars ? lib.importJSON ./grammars.json,
  includeGrammarIf ? _: true,
  grammarOverlays ? [ ],
  ...
}:
let
  isGitGrammar =
    grammar:
    builtins.hasAttr "source" grammar
    && builtins.hasAttr "git" grammar.source
    && builtins.hasAttr "rev" grammar.source;
  # If `use-grammars.only` is set, use only those grammars.
  # If `use-grammars.except` is set, use all other grammars.
  # Otherwise use all grammars.
  useGrammar =
    grammar:
    if languagesConfig ? use-grammars.only then
      builtins.elem grammar.name languagesConfig.use-grammars.only
    else if languagesConfig ? use-grammars.except then
      !(builtins.elem grammar.name languagesConfig.use-grammars.except)
    else
      true;
  grammarsToUse = builtins.filter useGrammar languagesConfig.grammar;
  gitGrammars = builtins.filter isGitGrammar grammarsToUse;
  buildGrammar =
    grammar:
    let
      locked = lockedGrammars.${grammar.name};
    in
    assert locked.source == grammar.source;
    tree-sitter.passthru.buildGrammar {
      language = grammar.name;
      version = lib.sources.shortRev grammar.source.rev;
      src = pkgs.${locked.nurl.fetcher} locked.nurl.args;
      location = grammar.source.subpath or null;

      # glibc 2.44 exposes a function-like bsearch macro in C23 mode.
      postPatch =
        lib.optionalString
          (
            stdenv.hostPlatform.libc == "glibc"
            && grammar.source.rev == "72a08a496a23212f23802490ef6f4700d68cfd0e"
          )
          ''
            substituteInPlace src/bsearch.c \
              --replace-fail 'void *bsearch(' 'void *(bsearch)('
          '';

      # Use the commit as the package version and read parser metadata at build time.
      configurePhase = ''
        runHook preConfigure
        if [[ -f tree-sitter.json ]]; then
          grammarPath=$(jq -r '
            .grammars
            | (map(select(.name == env.language))[0] // .[0])
            | .path // "."
          ' tree-sitter.json)
          cd -- "$grammarPath"
        fi
        runHook postConfigure
      '';
    };
  grammarsToBuild = builtins.filter includeGrammarIf gitGrammars;
  builtGrammars = builtins.map (grammar: {
    inherit (grammar) name;
    value = buildGrammar grammar;
  }) grammarsToBuild;
  extensibleGrammars = lib.makeExtensible (self: builtins.listToAttrs builtGrammars);
  overlaidGrammars = lib.pipe extensibleGrammars (
    builtins.map (overlay: grammar: grammar.extend overlay) grammarOverlays
  );
  linkedGrammars = lib.filterAttrs (n: v: lib.isDerivation v) overlaidGrammars;
  sharedLibExtension = stdenv.hostPlatform.extensions.sharedLibrary;
  grammarLinks = lib.mapAttrsToList (
    name: artifact:
    "ln -s ${artifact}/${artifact.passthru.SHARED_LIB or "parser"} $out/${name}${sharedLibExtension}"
  ) linkedGrammars;
in
runCommand "consolidated-helix-grammars"
  {
    passthru.names = builtins.attrNames linkedGrammars;
  }
  ''
    mkdir -p $out
    ${builtins.concatStringsSep "\n" grammarLinks}
  ''

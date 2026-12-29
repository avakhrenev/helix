#!/usr/bin/env python3
"""Refresh the Nix grammar lockfile with Python 3.11+ and nixpkgs' nurl.

Adapted from the nixpkgs Helix grammar generator by the Nixpkgs contributors.
https://github.com/NixOS/nixpkgs/blob/6201e203d09599479a3b3450ed24fa81537ebc4e/pkgs/by-name/he/helix/generate_grammars.py

Run with nix shell nixpkgs#nurl nixpkgs#python3 -c python3 contrib/update-grammars.py
"""

import argparse
from concurrent.futures import ThreadPoolExecutor
import json
from pathlib import Path
import subprocess
import tempfile
import tomllib


ROOT = Path(__file__).resolve().parents[1]


def fetch_grammar(source):
    command = ["nurl", "--json"]
    if "ref" in source:
        command += ["--fetcher", "fetchgit", "--arg-str", "branchName", source["ref"]]
    return json.loads(subprocess.check_output([*command, source["git"], source["rev"]]))


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("languages", type=Path, nargs="?", default=ROOT / "languages.toml")
    parser.add_argument("-o", "--output", type=Path, default=ROOT / "grammars.json")
    parser.add_argument("-j", "--jobs", type=int, default=8)
    args = parser.parse_args()

    with args.languages.open("rb") as file:
        config = tomllib.load(file)
    old_lock = json.loads(args.output.read_text()) if args.output.exists() else {}
    sources = {}
    for grammar in config.get("grammar", []):
        source = grammar.get("source", {})
        if "git" in source and "rev" in source:
            sources[grammar["name"]] = source

    # A subpath change only affects where the parser is built within the source.
    def source_key(source):
        return source["git"], source["rev"], source.get("ref")

    fetches = {
        source_key(entry["source"]): entry["nurl"]
        for entry in old_lock.values()
    }
    missing = {
        source_key(source): source
        for source in sources.values()
        if source_key(source) not in fetches
    }
    print(f"Prefetching {len(missing)} grammar sources", flush=True)
    with ThreadPoolExecutor(max_workers=args.jobs) as executor:
        for key, result in zip(missing, executor.map(fetch_grammar, missing.values())):
            fetches[key] = result

    new_lock = {
        name: {"source": source, "nurl": fetches[source_key(source)]}
        for name, source in sources.items()
    }
    if new_lock != old_lock or not args.output.exists():
        with tempfile.NamedTemporaryFile(mode="w", dir=args.output.parent, delete=False) as file:
            file.write(json.dumps(new_lock, indent=2, sort_keys=True) + "\n")
        temporary = Path(file.name)
        temporary.chmod(0o644)
        temporary.replace(args.output)


if __name__ == "__main__":
    main()

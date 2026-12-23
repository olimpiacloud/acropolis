#!/usr/bin/env bash
# Prepares one of the compatibility suites at the revisions pinned in tests/suites/upstream.json and prints its directory.
#   scripts/suite.sh railpack|nixpacks|smoke|techempower|own
set -euo pipefail
cd "$(dirname "$0")/.."
repo=$PWD
export LAYERPACK_EXT="${LAYERPACK_EXT:-$repo/../layerpack-ext}"
mkdir -p "$LAYERPACK_EXT"
LAYERPACK_EXT=$(cd "$LAYERPACK_EXT" && pwd)

fetch() {
  local dir="$LAYERPACK_EXT/$1" name ref
  name=$(jq -re --arg k "$1" '.[$k].repo' tests/suites/upstream.json)
  ref=$(jq -re --arg k "$1" '.[$k].ref' tests/suites/upstream.json)
  [ "$(git -C "$dir" rev-parse HEAD 2>/dev/null || true)" = "$ref" ] && return
  rm -rf "$dir"
  git init -q "$dir"
  git -C "$dir" fetch -q --depth 1 "https://github.com/$name" "$ref"
  git -C "$dir" -c advice.detachedHead=false checkout -q FETCH_HEAD
}

case "${1:?usage: suite.sh <suite>}" in
  railpack)
    fetch railpack
    echo "$LAYERPACK_EXT/railpack/examples" ;;
  nixpacks)
    fetch nixpacks
    python3 scripts/nixpacks-suite.py >&2
    echo "$LAYERPACK_EXT/nixpacks-suite" ;;
  smoke)
    for name in $(jq -r 'keys[] | select(startswith("heroku/") or . == "paketo-samples")' tests/suites/upstream.json); do fetch "$name"; done
    LAYERPACK_BIN= python3 scripts/smoke-suite.py >&2
    echo "$LAYERPACK_EXT/smoke-suite" ;;
  techempower)
    fetch FrameworkBenchmarks
    LAYERPACK=/nonexistent python3 scripts/techempower-suite.py >&2
    echo "$LAYERPACK_EXT/techempower-suite" ;;
  own)
    dir="$LAYERPACK_EXT/own-suite"
    rm -rf "$dir"
    mkdir -p "$dir"
    cp -r tests/suites/next/. tests/suites/workspaces/. tests/suites/layers/. tests/suites/node/. "$dir/"
    echo "$dir" ;;
  *)
    echo "unknown suite: $1" >&2
    exit 2 ;;
esac

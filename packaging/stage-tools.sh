#!/usr/bin/env bash
# Build newt's carried tools at the revision gila pins, and stage them in
# <release directory>/tools beside gila. Runs on Linux, macOS and Windows (Git
# Bash). newt's own installer does most of the work and verifies what it
# downloads.
#
#   packaging/stage-tools.sh <release directory> <Rust target>
set -euo pipefail

stage=$(cd "$1" && pwd)
target=$2
gila=$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)
newt=${NEWT_SOURCE:-$stage/../newt-source}

if [ ! -d "$newt" ]; then
  rev=$(sed -n 's/^newt-core = .*rev = "\([0-9a-f]*\)".*/\1/p' "${GILA_MANIFEST:-$gila/Cargo.toml}")
  [ -n "$rev" ] || { echo "no newt-core revision in Cargo.toml" >&2; exit 1; }
  git init --quiet "$newt"
  git -C "$newt" fetch --quiet --depth 1 https://github.com/Gilamonster-Foundation/newt-agent "$rev"
  git -C "$newt" checkout --quiet FETCH_HEAD
fi
cargo build --release --locked --target "$target" --manifest-path "$newt/Cargo.toml" \
  -p newt-agent -p newt-carried-tools --bin newt-ambient-brush --bin newt-carried-tools
built=${CARGO_TARGET_DIR:-$newt/target}/$target/release

# tools/shell holds bash and nothing else, because gila puts it first on PATH.
case $(uname -s) in
  MINGW* | MSYS*)
    pwsh -NoProfile -File "$(cygpath -w "$newt/scripts/windows/Install-CarriedTools.ps1")" \
      -BinaryPath "$(cygpath -w "$built/newt-carried-tools.exe")" \
      -BrushPath "$(cygpath -w "$built/newt-ambient-brush.exe")" \
      -NewtDirectory "$(cygpath -w "$stage")"
    mkdir "$stage/tools/shell"
    cp "$stage/tools/brush.exe" "$stage/tools/shell/bash.exe"
    ;;
  *)
    "$newt/scripts/unix/install-carried-tools.sh" --binary "$built/newt-carried-tools" \
      --brush "$built/newt-ambient-brush" --newt-directory "$stage"
    mkdir "$stage/tools/shell"
    ln -s ../brush "$stage/tools/shell/bash"
    ;;
esac

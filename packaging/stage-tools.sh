#!/usr/bin/env bash
# Build newt's carried tools at the revision gila pins, and stage them with Monty
# in <release directory>/tools beside gila. Runs on Linux, macOS and Windows (Git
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
  # Cargo.lock has the full revision. Git can't fetch the short one in Cargo.toml.
  rev=$(sed -n 's/^source = .*newt-agent?rev=[0-9a-f]*#\([0-9a-f]\{40\}\)"$/\1/p' \
    "${GILA_LOCK:-$gila/Cargo.lock}" | sort -u)
  [ "${#rev}" = 40 ] || { echo "Cargo.lock must name one newt-agent revision" >&2; exit 1; }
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

# pip checks the wheel against the hashes in monty.txt. Monty asks for a newer
# Python than some build machines have, but its program doesn't use Python.
python=$(command -v python3 || command -v python)
wheel=$(mktemp -d)
trap 'rm -rf "$wheel"' EXIT
"$python" -m pip download --quiet --disable-pip-version-check --no-deps --require-hashes \
  --only-binary=:all: --python-version 3.12 --dest "$wheel" -r "$gila/packaging/monty.txt"
"$python" -m zipfile -e "$wheel"/*.whl "$wheel/monty"
install -m 755 "$wheel"/monty/*.data/scripts/monty* "$stage/tools/"
install -m 644 "$wheel"/monty/*.dist-info/licenses/LICENSE "$stage/tools/LICENSE-monty"

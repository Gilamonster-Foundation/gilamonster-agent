#!/usr/bin/env bash
# Test a built release package by unpacking it and running its carried tools.
#
#   packaging/test-package.sh <package> [<release .zip>]
#
# .tar.gz / .zip / .deb / .rpm: unpack into a temporary directory, find the one
# directory that holds tools/ (staged by build-binaries; /usr/lib/
# gilamonster-agent for .deb/.rpm per packaging/nfpm.yaml) and run
# packaging/test-tools.sh on it, which exercises the carried bash and Monty.
# A package with no tools/ fails: the workflow only calls this for sources
# whose checkout has src/carried.rs (a tag from before it is packaged without
# tools on purpose and skips the check).
#
# .nupkg (needs its release .zip): a .nupkg holds only
# tools/chocolateyinstall.ps1, which downloads the release zip at install
# time. Unpack it and check that the script carries the .zip's sha256 and file
# name, and that no @VERSION@ / @SHA256_WINDOWS_X64@ placeholder survived
# substitution outside comments.
#
# The Homebrew formula is not checked: it installs from the macOS archive,
# whose contents are verified here.
set -euo pipefail
here=$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)

pkg=${1:?usage: test-package.sh <package> [<release .zip>]}
zip=${2:-}
[ -f "$pkg" ] || { echo "::error::package file '$pkg' not found" >&2; exit 1; }
# Callers may pass paths relative to the workspace; the rpm/cpio path unpacks
# relative to a temporary cwd, so resolve to absolute first.
pkg=$(cd "$(dirname "$pkg")" && printf '%s/%s\n' "$(pwd)" "$(basename "$pkg")")
if [ -n "$zip" ]; then
  [ -f "$zip" ] || { echo "::error::release zip '$zip' not found" >&2; exit 1; }
  zip=$(cd "$(dirname "$zip")" && printf '%s/%s\n' "$(pwd)" "$(basename "$zip")")
fi
work=$(mktemp -d)
trap 'rm -rf "$work"' EXIT

# unpack_zip <file> <directory>
# Windows has no unzip; fall back to the tar that ships with it (bsdtar reads zip).
unpack_zip() {
  if command -v unzip &>/dev/null; then
    unzip -q "$1" -d "$2"
  else
    # Use the full path to Windows tar.exe because Git's tar cannot read zips.
    "$(cygpath -u "$SYSTEMROOT")/System32/tar.exe" -xf "$(cygpath -w "$1")" -C "$(cygpath -w "$2")"
  fi
}

case "$pkg" in
  *.tar.gz)
    tar -xzf "$pkg" -C "$work"
    ;;
  *.zip)
    unpack_zip "$pkg" "$work"
    ;;
  *.deb)
    dpkg-deb -x "$pkg" "$work"
    ;;
  *.rpm)
    # rpm2cpio writes the payload; cpio unpacks it relative to the cwd.
    (cd "$work" && rpm2cpio "$pkg" | cpio -idm --quiet)
    ;;
  *.nupkg)
    [ -n "$zip" ] || { echo "::error::a .nupkg needs its release .zip: test-package.sh <package> <zip>" >&2; exit 1; }
    unpack_zip "$pkg" "$work"
    ps1=$(find "$work" -type f -ipath '*tools/chocolateyinstall.ps1' | head -1)
    [ -n "$ps1" ] || { echo "::error::$pkg: no tools/chocolateyinstall.ps1 inside" >&2; exit 1; }
    # The install script must pin the exact release zip we checked.
    want_sha=$(sha256sum "$zip" | awk '{print $1}')
    want_name=$(basename "$zip")
    if ! grep -qF "$want_name" "$ps1"; then
      echo "::error::$ps1: does not reference the release file '$want_name'" >&2; exit 1
    fi
    echo "ok: install script references $want_name"
    if ! grep -qF "$want_sha" "$ps1"; then
      echo "::error::$ps1: sha256 of '$zip' ($want_sha) is not in the install script" >&2; exit 1
    fi
    echo "ok: install script pins sha256 $want_sha"
    # No placeholder may survive outside comments. Strip <# #> blocks and
    # #-to-end-of-line comments, then look for the leftovers.
    stripped=$(perl -0777 -pe 's{<#.*?#>}{ }gs; s{#[^\n]*}{ }g' "$ps1")
    if printf '%s' "$stripped" | grep -qE '@VERSION@|@SHA256_WINDOWS_X64@'; then
      echo "::error::$ps1: an unsubstituted placeholder survives outside comments" >&2; exit 1
    fi
    echo "ok: no placeholder outside comments"
    echo "$pkg: install script matches $(basename "$zip")"
    exit 0
    ;;
  *)
    echo "::error::unknown package type: $pkg" >&2; exit 1
    ;;
esac

# Unpacked tree: the one directory that holds tools/.
dirs=$(find "$work" -type d -name tools -mindepth 1 | while read -r d; do dirname "$d"; done)
count=$(printf '%s\n' "$dirs" | grep -c . || true)
if [ "$count" = 0 ]; then
  echo "::error::$pkg: no tools/ inside — the source has src/carried.rs, so the package must carry the tools" >&2
  exit 1
fi
if [ "$count" -gt 1 ]; then
  echo "::error::$pkg: $count directories hold tools/ ($(printf '%s; ' $dirs))" >&2; exit 1
fi
dir=$(printf '%s\n' "$dirs" | head -1)
"$here/test-tools.sh" "$dir"
echo "$pkg: carried tools tested"

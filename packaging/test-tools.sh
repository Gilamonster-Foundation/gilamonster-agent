#!/usr/bin/env bash
# Run the scripts models commonly write through the carried bash in
# <release directory>/tools, with no other bash or tools on PATH, and one through
# the carried Monty.
#
#   packaging/test-tools.sh <release directory>
set -euo pipefail

tools=$(cd "$1/tools" && pwd)
work=$(mktemp -d)
trap 'rm -rf "$work"' EXIT
mkdir "$work/two words"
cd "$work/two words"
printf 'b\na\nb\n' >letters.txt
printf 'echo "got $1"\nexit 4\n' >'my script.sh'

# gila puts tools/shell first. Brush adds the rest of the pack itself on Unix,
# and newt does on Windows.
path="$tools/shell"
case $(uname -s) in MINGW* | MSYS*) path="$path:$tools" ;; esac

failed=0
check() { # <exit code> <output> <bash arguments...>
  local code=$1 want=$2 got status=0
  shift 2
  got=$(PATH=$path "$tools/shell/bash" "$@" 2>&1) || status=$?
  got=${got//$'\r'/}
  if [ "$status" != "$code" ] || [ "$got" != "$want" ]; then
    printf 'FAIL bash %q\n  expected %s: %q\n  got      %s: %q\n' "$*" "$code" "$want" "$status" "$got"
    failed=1
  fi
}

check 0 hello -lc 'echo hello'
check 3 '' -c 'exit 3'
check 1 '' -ec 'false; echo on'
check 1 '' -euo pipefail -c 'false | true; echo on'
check 0 'a b' -c 'sort letters.txt | uniq | tr "\n" " " | (read -r x; echo $x)'
check 0 2 -c 'grep -c b letters.txt'
check 0 3 -c 'n=0; while read -r line; do n=$((n+1)); done <letters.txt; echo $n'
check 4 'got one two' 'my script.sh' 'one two'
check 0 'got x, then 4' -c 'echo "$(bash "my script.sh" x), then $(bash "my script.sh" y >/dev/null; echo $?)"'
check 0 'nested ok' -c 'bash -lc "echo nested ok"'
check 0 'one file' -c 'mkdir -p "a b/c" && echo one file >"a b/c/d e.txt" && cat "a b/c/d e.txt"'
check 0 'first' -c 'cat <<END | head -n 1
first
second
END'
version=$(PATH=$path "$tools/shell/bash" --version)
case $version in
  brush*"not GNU Bash"*) ;;
  *) echo "FAIL --version: $version"; failed=1 ;;
esac
[ "$(ls "$tools/shell" | wc -l | tr -d ' ')" = 1 ] || { echo "FAIL tools/shell must hold only bash"; failed=1; }

printf 'print(sum(range(5)))\n' >sum.py
case $("$tools/monty" sum.py 2>&1) in
  10*) ;;
  *) echo "FAIL monty: $("$tools/monty" sum.py 2>&1)"; failed=1 ;;
esac
[ -s "$tools/LICENSE-monty" ] || { echo "FAIL Monty's license is missing"; failed=1; }

[ $failed = 0 ] && echo "carried tools: every script passed"
exit $failed

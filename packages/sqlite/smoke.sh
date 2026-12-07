#!/usr/bin/env bash
# What the `bindings` job of CI runs for the sqlite package on each platform, and what anyone can
# run locally. Needs a built `colibri` (the path is the first argument), Rust, and COLIBRI_SOURCE
# naming a checkout of Colibri (the project runner is built against it).
#
#   bash packages/sqlite/smoke.sh target/release/colibri
#
# EXE is the suffix of executables on this system (`.exe` on Windows).
set -euo pipefail

COLIBRI=$(cd "$(dirname "$1")" && pwd)/$(basename "$1")
EXE=${EXE:-}
HERE=$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)
WORK=$(mktemp -d)
trap 'rm -rf "$WORK"' EXIT
# A project runner (no native tier) is held under 17,000,000 bytes; SQLite compiled in adds about a
# megabyte.
LIMIT=19000000
cd "$HERE"

step() { printf '\n== %s\n' "$*"; }

step "colibri bindings --check (builds the runner the first time)"
start=$(date +%s)
"$COLIBRI" bindings --check
echo "runner ready after $(( $(date +%s) - start )) s"

step "colibri fmt --check"
"$COLIBRI" fmt --check .

step "colibri test"
"$COLIBRI" test . | tee "$WORK/test.txt"
grep -q ' 0 failed' "$WORK/test.txt"

step "the example, which depends on the package with path = \"..\": built and run"
start=$(date +%s)
"$COLIBRI" build example -o "$WORK/pets$EXE"
echo "built after $(( $(date +%s) - start )) s"
# Elsewhere, with no cargo at all: the built program needs nothing, SQLite is inside it.
(cd "$WORK" && CARGO=colibri-no-such-cargo COLIBRI_HOME="$WORK/no-home" "./pets$EXE" > built.txt)
diff -u --strip-trailing-cr example/expected.txt "$WORK/built.txt"

step "size gate"
size=$(wc -c < "$WORK/pets$EXE" | tr -d ' ')
echo "the built example: $size bytes (limit $LIMIT)"
test "$size" -le "$LIMIT"

step "a fresh clone checks without cargo"
rm -rf "$WORK/clone" && mkdir -p "$WORK/clone"
(cd "$HERE/../.." && git archive HEAD packages/sqlite) | tar -x -C "$WORK/clone"
(cd "$WORK/clone/packages/sqlite" && CARGO=colibri-no-such-cargo COLIBRI_HOME="$WORK/clone-home" "$COLIBRI" check .)
(cd "$WORK/clone/packages/sqlite/example" && CARGO=colibri-no-such-cargo COLIBRI_HOME="$WORK/clone-home" "$COLIBRI" check .)
test ! -e "$WORK/clone-home/runners"

printf '\nall steps passed\n'

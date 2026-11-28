#!/usr/bin/env bash
# Smoke test of a built `colibri`, run by the release workflow on the runner that built it:
#
#   bash .github/scripts/release-smoke.sh path/to/colibri 0.1.0
#
# The version is printed, a program runs, and a program is built (`colibri build`) and the built
# executable runs. Nothing else is needed: no cargo, no checkout.
set -euo pipefail

COLIBRI=$(cd "$(dirname "$1")" && pwd)/$(basename "$1")
VERSION=$2
EXE=
case "$(uname -s)" in MINGW* | MSYS* | CYGWIN*) EXE=.exe ;; esac
WORK=$(mktemp -d)
trap 'rm -rf "$WORK"' EXIT

got=$("$COLIBRI" --version | tr -d '\r')
test "$got" = "colibri $VERSION" || { echo "--version printed '$got', wanted 'colibri $VERSION'" >&2; exit 1; }

cat > "$WORK/hello.colibri" <<'COLIBRI'
fn main() {
    let words = ["hello", "from", "colibri"]
    print(words.join(" "))
}
COLIBRI
want="hello from colibri"

# Run from another folder than the program's, so that nothing leans on the current one.
(cd "$WORK" && "$COLIBRI" run hello.colibri) | tr -d '\r' > "$WORK/run.txt"
test "$(cat "$WORK/run.txt")" = "$want" || { echo "run printed:" >&2; cat "$WORK/run.txt" >&2; exit 1; }

(cd "$WORK" && "$COLIBRI" build hello.colibri -o "hello$EXE")
(cd "$WORK" && "./hello$EXE") | tr -d '\r' > "$WORK/built.txt"
test "$(cat "$WORK/built.txt")" = "$want" || { echo "the built program printed:" >&2; cat "$WORK/built.txt" >&2; exit 1; }

echo "smoke test passed: $("$COLIBRI" --version | tr -d '\r')"

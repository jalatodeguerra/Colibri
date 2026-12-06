#!/usr/bin/env bash
# Tests install.sh against a release laid out in a local folder (COLIBRI_INSTALL_BASE=file://...).
#
#   bash .github/scripts/test-install.sh                  # with a stand-in colibri
#   bash .github/scripts/test-install.sh ARCHIVE_DIR VER  # with a real archive and its SHA256SUMS
#
# With ARCHIVE_DIR (the release workflow passes the archive it just built, and a SHA256SUMS that
# lists it) the installed colibri is the real one and must print `colibri VER`.
set -euo pipefail

HERE=$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)
INSTALL=$HERE/../../install.sh
WORK=$(mktemp -d)
trap 'rm -rf "$WORK"' EXIT
fail() { echo "FAIL: $*" >&2; exit 1; }

case "$(uname -s)-$(uname -m)" in
  Linux-x86_64) TARGET=x86_64-unknown-linux-gnu ;;
  Linux-aarch64 | Linux-arm64) TARGET=aarch64-unknown-linux-gnu ;;
  Darwin-arm64) TARGET=aarch64-apple-darwin ;;
  Darwin-x86_64) TARGET=x86_64-apple-darwin ;;
  *) echo "no installer test on this system"; exit 0 ;;
esac
sum() { if command -v sha256sum > /dev/null; then sha256sum "$1" | cut -d ' ' -f 1; else shasum -a 256 "$1" | cut -d ' ' -f 1; fi; }

# release_dir DIR VERSION: files of release VERSION in DIR (the archive of this target, a
# foreign archive, and SHA256SUMS naming both).
make_release() {
  local dir=$1 version=$2 name
  mkdir -p "$dir"
  if [ -n "${REAL:-}" ]; then
    local found
    for found in "$REAL"/colibri-*-"$TARGET".tar.gz; do name=$(basename "$found"); done
    cp "$REAL/$name" "$dir/$name"
  else
    name=colibri-$version-$TARGET.tar.gz
    local pack=$WORK/pack-$version
    mkdir -p "$pack/colibri-$version-$TARGET"
    printf '#!/bin/sh\necho "colibri %s"\n' "$version" > "$pack/colibri-$version-$TARGET/colibri"
    chmod 755 "$pack/colibri-$version-$TARGET/colibri"
    tar -czf "$dir/$name" -C "$pack" "colibri-$version-$TARGET"
  fi
  printf 'not an archive of this system\n' > "$dir/colibri-$version-x86_64-pc-windows-msvc.zip"
  {
    echo "$(sum "$dir/colibri-$version-x86_64-pc-windows-msvc.zip")  colibri-$version-x86_64-pc-windows-msvc.zip"
    echo "$(sum "$dir/$name")  $name"
  } > "$dir/SHA256SUMS"
}

REAL=${1:-}
VER=${2:-1.2.3}
REL=$WORK/releases
make_release "$REL/download/v$VER" "$VER"
make_release "$REL/latest/download" "$VER"
make_release "$REL/download/v0.0.9" "0.0.9"
export COLIBRI_INSTALL_BASE=file://$REL

run_install() { sh "$INSTALL" "$@" > "$WORK/out.txt" 2>&1; }

echo "== latest, into --dir"
run_install --dir "$WORK/d1" || { cat "$WORK/out.txt"; fail "latest did not install"; }
test "$("$WORK/d1/colibri" --version)" = "colibri $VER" || fail "installed colibri prints the wrong version"
grep -q "Checksum verified" "$WORK/out.txt" || fail "no checksum line"
grep -q 'not on your PATH' "$WORK/out.txt" || fail "no PATH advice"
grep -q "export PATH=\"$WORK/d1:" "$WORK/out.txt" || fail "PATH advice does not name the folder"

echo "== no PATH advice when the folder is on PATH"
PATH="$WORK/d1:$PATH" run_install --dir "$WORK/d1" || fail "reinstall failed"
! grep -q 'not on your PATH' "$WORK/out.txt" || fail "PATH advice although the folder is on PATH"

echo "== a version, with and without the v"
if [ -z "$REAL" ]; then
  run_install --version v0.0.9 --dir "$WORK/d2" || { cat "$WORK/out.txt"; fail "--version v0.0.9"; }
  test "$("$WORK/d2/colibri" --version)" = "colibri 0.0.9" || fail "v0.0.9 installed the wrong version"
  run_install --version=0.0.9 --dir="$WORK/d3" || fail "--version=0.0.9"
  test "$("$WORK/d3/colibri" --version)" = "colibri 0.0.9" || fail "0.0.9 installed the wrong version"
else
  run_install --version "v$VER" --dir "$WORK/d2" || { cat "$WORK/out.txt"; fail "--version v$VER"; }
  test "$("$WORK/d2/colibri" --version)" = "colibri $VER" || fail "version install: wrong version"
fi

echo "== default folder is ~/.colibri/bin"
HOME=$WORK/home run_install || fail "default folder"
test -x "$WORK/home/.colibri/bin/colibri" || fail "not in ~/.colibri/bin"

echo "== a bad checksum installs nothing"
bad=$WORK/releases-bad
cp -R "$REL" "$bad"
sed 's/^[0-9a-f]\{4\}/0000/' "$REL/latest/download/SHA256SUMS" > "$bad/latest/download/SHA256SUMS"
if COLIBRI_INSTALL_BASE=file://$bad run_install --dir "$WORK/d4"; then fail "installed despite a bad checksum"; fi
grep -q 'checksum mismatch' "$WORK/out.txt" || fail "no mismatch message"
test ! -e "$WORK/d4/colibri" || fail "a colibri was installed despite a bad checksum"

echo "== a release that is not there"
if run_install --version 7.7.7 --dir "$WORK/d5"; then fail "installed a release that does not exist"; fi
grep -q 'cannot fetch' "$WORK/out.txt" || fail "no fetch message"

echo "== a release without this target"
nt=$WORK/releases-nt
cp -R "$REL" "$nt"
grep -v "$TARGET" "$REL/latest/download/SHA256SUMS" > "$nt/latest/download/SHA256SUMS"
if COLIBRI_INSTALL_BASE=file://$nt run_install --dir "$WORK/d6"; then fail "installed with no archive for the target"; fi
grep -q "no archive for $TARGET" "$WORK/out.txt" || fail "no 'no archive' message"

echo "== a download that is not https is refused before any request"
if COLIBRI_INSTALL_BASE=http://localhost.invalid/releases run_install --dir "$WORK/d7"; then fail "downloaded over plain http"; fi
grep -q 'not an https' "$WORK/out.txt" || fail "no 'not https' message"
test ! -e "$WORK/d7/colibri" || fail "a colibri was installed from a plain http URL"

echo "== options"
if run_install --bogus; then fail "accepted an unknown option"; fi
run_install --help | true
sh "$INSTALL" --help | grep -q -- '--version' || fail "--help does not describe --version"

echo "install.sh: all tests passed"

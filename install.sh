#!/bin/sh
# Installs `colibri` from a GitHub release (Linux and macOS).
#
#   curl -fsSL https://raw.githubusercontent.com/jalatodeguerra/Colibri/main/install.sh | sh
#   sh install.sh --version 0.1.0 --dir "$HOME/bin"
#
# Options:
#   --version V   install release V (`0.1.0` or `v0.1.0`); the default is the latest release
#   --dir DIR     put `colibri` in DIR; the default is ~/.colibri/bin
#   --help        print this text
#
# COLIBRI_INSTALL_BASE overrides where releases are fetched from (it names a folder or URL laid
# out like https://github.com/jalatodeguerra/Colibri/releases); the tests of this script use it.
set -eu

BASE=${COLIBRI_INSTALL_BASE:-https://github.com/jalatodeguerra/Colibri/releases}
VERSION=
DIR=

say() { printf '%s\n' "$*"; }
die() { printf 'install.sh: %s\n' "$*" >&2; exit 1; }

usage() {
  cat << 'USAGE'
Installs colibri from a GitHub release (Linux and macOS).

  sh install.sh [--version V] [--dir DIR]

  --version V   install release V (0.1.0 or v0.1.0); the default is the latest release
  --dir DIR     put colibri in DIR; the default is ~/.colibri/bin
  --help        print this text
USAGE
}

while [ $# -gt 0 ]; do
  case $1 in
    --version) [ $# -ge 2 ] || die "--version needs a value"; VERSION=$2; shift 2 ;;
    --version=*) VERSION=${1#--version=}; shift ;;
    --dir) [ $# -ge 2 ] || die "--dir needs a value"; DIR=$2; shift 2 ;;
    --dir=*) DIR=${1#--dir=}; shift ;;
    -h | --help) usage; exit 0 ;;
    *) die "unknown option: $1 (try --help)" ;;
  esac
done

if [ -z "$DIR" ]; then
  [ -n "${HOME:-}" ] || die "HOME is not set; give --dir"
  DIR=$HOME/.colibri/bin
fi

# The release's target triple, from the system this runs on.
os=$(uname -s)
arch=$(uname -m)
case $os in
  Linux)
    if ldd --version 2>&1 | grep -qi musl; then
      die "prebuilt Linux binaries currently require glibc (musl libc detected); build from source with 'cargo install --path crates/colibri-cli'"
    fi
    os_part=unknown-linux-gnu ;;
  Darwin) os_part=apple-darwin ;;
  *) die "no release of colibri for $os (Windows: use install.ps1)" ;;
esac
case $arch in
  x86_64 | amd64) arch_part=x86_64 ;;
  aarch64 | arm64) arch_part=aarch64 ;;
  *) die "no release of colibri for the $arch processor" ;;
esac
TARGET=$arch_part-$os_part
case $TARGET in
  x86_64-unknown-linux-gnu | aarch64-unknown-linux-gnu | aarch64-apple-darwin | x86_64-apple-darwin) ;;
  *) die "no release of colibri for $TARGET" ;;
esac

if [ -n "$VERSION" ]; then
  VERSION=${VERSION#v}
  URL=$BASE/download/v$VERSION
else
  URL=$BASE/latest/download
fi

# One downloader: curl, else wget.
fetch() { # fetch URL FILE
  case $1 in
    file://*) cp "${1#file://}" "$2" ;;
    *)
      # wget's `--https-only` acts only on recursive downloads, so the scheme is checked here
      # for both tools (curl also refuses a redirect to another protocol).
      case $1 in
        https://*) ;;
        *) die "refusing to download $1: it is not an https:// URL" ;;
      esac
      if command -v curl > /dev/null 2>&1; then
        curl -fsSL --proto '=https' --tlsv1.2 --retry 3 -o "$2" "$1"
      elif command -v wget > /dev/null 2>&1; then
        wget -q --tries=3 -O "$2" "$1"
      else
        die "neither curl nor wget is installed"
      fi ;;
  esac
}

sha256_of() {
  if command -v sha256sum > /dev/null 2>&1; then
    sha256sum "$1" | cut -d ' ' -f 1
  elif command -v shasum > /dev/null 2>&1; then
    shasum -a 256 "$1" | cut -d ' ' -f 1
  else
    die "neither sha256sum nor shasum is installed, so the download cannot be verified"
  fi
}

TMP=$(mktemp -d)
STAGED=
cleanup() {
  rm -rf "$TMP"
  [ -z "$STAGED" ] || rm -f "$STAGED"
}
trap 'cleanup' EXIT
trap 'cleanup; trap - EXIT; exit 130' INT
trap 'cleanup; trap - EXIT; exit 143' TERM

say "Fetching the checksums of the release ($URL)"
fetch "$URL/SHA256SUMS" "$TMP/SHA256SUMS" || die "cannot fetch $URL/SHA256SUMS (is there such a release?)"

# The archive of this target: `colibri-<version>-<target>.tar.gz`. The checksum file names it, so
# the latest release needs no version number here.
line=$(grep -E "^[0-9a-fA-F]{64}[[:space:]]+\*?colibri-[^ /]*-${TARGET}\.tar\.gz\$" "$TMP/SHA256SUMS" | head -n 1 || true)
[ -n "$line" ] || die "this release has no archive for $TARGET"
want=$(printf '%s' "$line" | sed 's/[[:space:]].*//' | tr '[:upper:]' '[:lower:]')
name=$(printf '%s' "$line" | sed 's/^[^[:space:]]*[[:space:]][[:space:]]*\**//')

say "Downloading $name"
fetch "$URL/$name" "$TMP/$name" || die "cannot fetch $URL/$name"
got=$(sha256_of "$TMP/$name")
[ "$got" = "$want" ] || die "checksum mismatch for $name: wanted $want, got $got"
say "Checksum verified"

mkdir "$TMP/unpacked"
tar --no-same-owner -xzf "$TMP/$name" -C "$TMP/unpacked"
bin=$(find "$TMP/unpacked" -type f -name colibri | head -n 1)
[ -n "$bin" ] || die "the archive has no colibri in it"

mkdir -p "$DIR"
# Copy to a new name and rename, so that a running colibri is replaced, not overwritten.
STAGED=$(mktemp "$DIR/.colibri.new.XXXXXX")
if ! cp "$bin" "$STAGED" || ! chmod 755 "$STAGED" || ! mv -f "$STAGED" "$DIR/colibri"; then
  rm -f "$STAGED"
  STAGED=
  die "failed to install colibri to $DIR/colibri"
fi
STAGED=
say "Installed $("$DIR/colibri" --version) to $DIR/colibri"

case ":${PATH:-}:" in
  *":$DIR:"*) ;;
  *)
    say ""
    say "$DIR is not on your PATH. Add it with:"
    say "  export PATH=\"$DIR:\$PATH\""
    say "and put that line in your shell's startup file (~/.bashrc, ~/.zshrc) to keep it." ;;
esac

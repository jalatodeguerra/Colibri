#!/bin/sh
# Rebuilds fuzz/seeds/, the seed corpus the three targets start from (committed, about 1 MB).
#
# The seeds are the golden programs (every `*.colibri` under tests/golden), cut down per target to
# the files that add coverage (`cargo fuzz cmin`), and the union of the three results, so that the
# targets share one directory. The files are named by their SHA-1, as libFuzzer names its own.
# Run it when the goldens change a lot; it needs the nightly toolchain and builds the targets.
#
#   FUZZ_TOOLCHAIN=nightly-2026-11-02 fuzz/seed.sh
set -eu
cd "$(dirname "$0")/.."
toolchain="${FUZZ_TOOLCHAIN:-nightly-2026-11-02}"
work="$(mktemp -d)"
trap 'rm -rf "$work"' EXIT
export ASAN_OPTIONS=detect_leaks=0
for t in parse check run; do
  mkdir -p "$work/$t"
  find tests/golden -name '*.colibri' | sort | while read -r f; do
    cp "$f" "$work/$t/$(sha1sum "$f" | cut -d' ' -f1)"
  done
  (cd fuzz && cargo +"$toolchain" fuzz cmin "$t" "$work/$t" -- -detect_leaks=0 >/dev/null 2>&1)
  echo "$t: $(ls "$work/$t" | wc -l) files after cmin"
done
rm -rf fuzz/seeds
mkdir -p fuzz/seeds
for t in parse check run; do
  cp "$work/$t"/* fuzz/seeds/
done
echo "fuzz/seeds: $(ls fuzz/seeds | wc -l) files, $(cat fuzz/seeds/* | wc -c) bytes"

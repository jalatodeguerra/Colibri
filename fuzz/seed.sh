#!/bin/sh
# Rebuilds fuzz/seeds/, the seed corpus the `parse`, `check` and `run` targets start from (committed,
# about 1 MB), and fuzz/seeds-run_tasks/ (the goldens that start thread tasks, for `run_tasks`).
# fuzz/seeds-native_diff/ (for `native_diff`) is not made from goldens: see the head of
# crates/colibri-vm/tests/native_diff.rs (`COLIBRI_NATIVE_FUZZ_SEEDS`). The seeds of the format
# targets (`json_decode`, `toml_decode`, `httpd`, `cbi`, `ws_frames`) are the texts the tests use,
# collected by fuzz/seed_formats.py (needs python3) and cut down with `cmin` at the end of this file.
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
# `run_tasks` takes the goldens that call `task.run` as they are (`run` skips them, so a cmin
# against it would keep none): about 55 files, 70 KB.
rm -rf fuzz/seeds-run_tasks
mkdir -p fuzz/seeds-run_tasks
grep -rl 'task\.run' tests/golden | sort | while read -r f; do
  cp "$f" "fuzz/seeds-run_tasks/$(sha1sum "$f" | cut -d' ' -f1)"
done
echo "fuzz/seeds-run_tasks: $(ls fuzz/seeds-run_tasks | wc -l) files"
# The format targets: the texts of the tests (fuzz/seed_formats.py says which), cut down by cmin. The
# interface texts of the standard modules in seeds-cbi stay as they are (see the script).
python3 -I fuzz/seed_formats.py
for t in json_decode toml_decode httpd cbi ws_frames; do
  before="$(ls "fuzz/seeds-$t" | wc -l)"
  (cd fuzz && cargo +"$toolchain" fuzz cmin "$t" "seeds-$t" -- -detect_leaks=0 >/dev/null 2>&1)
  echo "fuzz/seeds-$t: $before -> $(ls "fuzz/seeds-$t" | wc -l) files after cmin"
done

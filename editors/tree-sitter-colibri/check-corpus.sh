#!/usr/bin/env bash
# Parses every Colibri source file in the repository with the tree-sitter grammar and reports
# the files that have ERROR or MISSING nodes.
#
# Files listed in corpus-invalid.txt (syntax-error fixtures) are skipped. Needs the
# `tree-sitter` CLI on PATH. Exit status: 0 if every file parses, 1 if some do not.
#
#   usage: check-corpus.sh [-v]     (-v also prints the first error of each file)
set -euo pipefail

here="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
root="$(cd "$here/../.." && pwd)"
verbose=0
[ "${1:-}" = "-v" ] && verbose=1

tmp="$(mktemp -d)"
trap 'rm -rf "$tmp"' EXIT

cd "$root"
# All sources, without build output and dependencies; the skip list is removed with a
# whole-line match, so one path never hides another.
find . \( -name target -o -name node_modules -o -name .git \) -prune -o -type f -name '*.colibri' -print \
  | sed 's|^\./||' | LC_ALL=C sort > "$tmp/all.txt"
grep -v '^#' "$here/corpus-invalid.txt" | grep -v '^$' | LC_ALL=C sort > "$tmp/skip.txt"
LC_ALL=C comm -23 "$tmp/all.txt" "$tmp/skip.txt" > "$tmp/files.txt"
for f in $(LC_ALL=C comm -13 "$tmp/all.txt" "$tmp/skip.txt"); do
  echo "warning: corpus-invalid.txt lists $f, which does not exist" >&2
done

total="$(wc -l < "$tmp/files.txt" | tr -d ' ')"
skipped="$(LC_ALL=C comm -12 "$tmp/all.txt" "$tmp/skip.txt" | wc -l | tr -d ' ')"

# `tree-sitter parse -s` prints one line per file that has an error (and the totals); the line
# ends with the first ERROR or MISSING node. -p builds the parser from src/ first.
set +e
tree-sitter parse -p "$here" --paths "$tmp/files.txt" -q -s > "$tmp/out.txt" 2> "$tmp/err.txt"
set -e

parsed="$(grep -hoE 'Total parses: [0-9]+' "$tmp/out.txt" "$tmp/err.txt" | grep -oE '[0-9]+' | head -1 || true)"
if [ "$parsed" != "$total" ]; then
  echo "error: tree-sitter parsed ${parsed:-no} files, expected $total" >&2
  cat "$tmp/err.txt" >&2
  exit 2
fi

grep -E 'Parse:.*\((ERROR|MISSING)' "$tmp/out.txt" "$tmp/err.txt" 2>/dev/null \
  | sed -E 's/^[^:]*:(.*)$/\1/' > "$tmp/bad.txt" || true
bad="$(wc -l < "$tmp/bad.txt" | tr -d ' ')"

if [ "$bad" -ne 0 ]; then
  echo "Files with ERROR or MISSING nodes:"
  while IFS= read -r line; do
    file="$(printf '%s' "$line" | awk -F'\t' '{print $1}' | sed -E 's/ +$//; s|^\./||')"
    if [ "$verbose" = 1 ]; then
      echo "  $file    $(printf '%s' "$line" | grep -oE '\((ERROR|MISSING)[^)]*\)' | head -1)"
    else
      echo "  $file"
    fi
  done < "$tmp/bad.txt"
fi
echo "colibri corpus: $((total - bad)) of $total files parse cleanly, $bad fail ($skipped syntax-error fixtures skipped)"
[ "$bad" -eq 0 ]

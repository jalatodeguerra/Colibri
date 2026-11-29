#!/usr/bin/env bash
# Checks the Colibri editor support: the tree-sitter grammar, its generated parser, the corpus,
# the queries and the Zed extension. Meant for CI and for running before a commit.
#
#   editors/zed/check.sh                 everything
#   editors/zed/check.sh --no-extension  without building the wasm extension (no Rust needed)
#
# Needs: the `tree-sitter` CLI (version below), `diff`, and for the extension a Rust toolchain
# with the wasm32-wasip2 target (`rustup target add wasm32-wasip2`).
set -euo pipefail

# The generated parser (src/parser.c) depends on the CLI version: regenerate with this one.
# Install it with `npm install -g tree-sitter-cli@0.27.2`.
TREE_SITTER_VERSION="0.27.2"
# The language ABI of the generated parser. Zed has supported 14 for a long time.
ABI=14

here="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
root="$(cd "$here/../.." && pwd)"
grammar="$root/editors/tree-sitter-colibri"
queries_zed="$here/languages/colibri"
sample="$root/tests/golden/interfaces/basic_impl.colibri"

build_extension=1
[ "${1:-}" = "--no-extension" ] && build_extension=0

tmp="$(mktemp -d)"
trap 'rm -rf "$tmp"' EXIT
step() { printf '\n==> %s\n' "$*"; }
fail() { echo "FAIL: $*" >&2; exit 1; }

command -v tree-sitter >/dev/null || fail "the tree-sitter CLI is not installed (npm install -g tree-sitter-cli@$TREE_SITTER_VERSION)"
version="$(tree-sitter --version | awk '{print $2}')"
[ "$version" = "$TREE_SITTER_VERSION" ] \
  || fail "tree-sitter $version found, $TREE_SITTER_VERSION needed (npm install -g tree-sitter-cli@$TREE_SITTER_VERSION)"

step "generated parser is up to date (tree-sitter generate --abi $ABI)"
mkdir "$tmp/grammar"
cp -R "$grammar/." "$tmp/grammar/"
rm -f "$tmp/grammar/src/parser.c" "$tmp/grammar/src/grammar.json" "$tmp/grammar/src/node-types.json"
rm -rf "$tmp/grammar/src/tree_sitter"
(cd "$tmp/grammar" && tree-sitter generate --abi "$ABI" >/dev/null)
if ! diff -r "$grammar/src" "$tmp/grammar/src" >"$tmp/diff.txt"; then
  head -20 "$tmp/diff.txt"
  fail "editors/tree-sitter-colibri/src differs from what grammar.js generates; run: cd editors/tree-sitter-colibri && tree-sitter generate --abi $ABI"
fi
echo "src/ matches grammar.js"

step "tree-sitter test (test/corpus)"
(cd "$grammar" && tree-sitter test)

step "every Colibri file in the repository parses (check-corpus.sh)"
"$grammar/check-corpus.sh"

step "queries compile against the grammar"
[ -f "$sample" ] || fail "sample file $sample is missing"
count=0
for q in "$grammar"/queries/*.scm "$queries_zed"/*.scm; do
  # tree-sitter query fails on an unknown node, field or predicate in the query.
  if ! (cd "$grammar" && tree-sitter query "$q" "$sample" >"$tmp/q.out" 2>"$tmp/q.err"); then
    cat "$tmp/q.err" >&2
    fail "query $q does not compile"
  fi
  count=$((count + 1))
done
echo "$count query files compile"
# The grammar's highlights are the extension's: one file, copied.
diff -u "$grammar/queries/highlights.scm" "$queries_zed/highlights.scm" \
  || fail "highlights.scm differs between tree-sitter-colibri/queries and zed/languages/colibri"
# Highlighting must find something in the sample.
captures="$(cd "$grammar" && tree-sitter query "$queries_zed/highlights.scm" "$sample" 2>/dev/null | grep -c 'capture:')"
[ "$captures" -gt 50 ] || fail "highlights.scm captured only $captures nodes in the sample"

step "extension.toml"
rev="$(sed -n 's/^rev = "\(.*\)"/\1/p' "$here/extension.toml")"
printf '%s' "$rev" | grep -Eq '^[0-9a-f]{40}$' || fail "extension.toml: rev is not a 40 character commit hash: '$rev'"
grep -q '^path = "editors/tree-sitter-colibri"' "$here/extension.toml" || fail "extension.toml: grammar path is wrong"
echo "grammar rev $rev"

if [ "$build_extension" = 1 ]; then
  step "extension builds for wasm32-wasip2 (fmt, clippy, build)"
  cd "$here"
  cargo fmt --check
  cargo clippy --target wasm32-wasip2 -- -D warnings
  cargo build --release --target wasm32-wasip2
fi

printf '\nall checks passed\n'

# Colibri for Zed

This extension adds Colibri to the [Zed](https://zed.dev) editor:

- syntax highlighting, bracket matching, indentation, the outline and text objects for
  `.colibri` files, from the tree-sitter grammar in [`../tree-sitter-colibri`](../tree-sitter-colibri);
- the Colibri language server (`colibri lsp`): diagnostics, completion, hover, go to definition,
  references, rename, document symbols and formatting.

## Requirements

The language server is part of the `colibri` command, which must be on your `PATH`. See
[guide/install.md](../../guide/install.md) to install it. Without it you still get highlighting,
and Zed reports that `colibri` was not found.

## Install as a dev extension

The extension is not in Zed's extension list yet. To use it from a clone of this repository:

1. Install Rust with [rustup](https://rustup.rs). Zed builds the extension itself.
2. In Zed, open the command palette and run `zed: install dev extension`.
3. Choose the `editors/zed` folder of this repository.

Zed compiles the grammar and the extension, and then `.colibri` files open with the
**Colibri** language.

### If the install fails with "resolving clang path"

Zed compiles the grammar with the [WASI SDK](https://github.com/WebAssembly/wasi-sdk), which it
downloads from GitHub on the first install of a dev extension that has a grammar. "resolving
clang path" means that download or its unpacking failed. `zed: open log` shows the reason (a
network error, a proxy, a missing `tar`, or a half-finished earlier download).

- Retry once the network is fine. If an earlier download stopped halfway, quit Zed and delete the
  `wasi-sdk` and `wasi-sdk-temp` folders in Zed's `extensions/build` folder
  (`~/Library/Application Support/Zed/extensions/build` on macOS,
  `~/.local/share/zed/extensions/build` on Linux, `%LOCALAPPDATA%\Zed\extensions\build` on
  Windows), then install again.
- Or download the WASI SDK yourself: take `wasi-sdk-34.0-<your platform>.tar.gz` from the
  [wasi-sdk 34 release](https://github.com/WebAssembly/wasi-sdk/releases/tag/wasi-sdk-34),
  unpack it, set `WASI_SDK_PATH` to the unpacked folder (the one that holds `bin/clang`) and start
  Zed from that environment (for example `WASI_SDK_PATH=~/wasi-sdk-34.0-arm64-macos zed`). Zed
  versions from late 2026 on use it instead of downloading; on older ones, update Zed first.

## Settings

Settings go in your Zed `settings.json` (`zed: open settings`), under `lsp.colibri`.

Interface files for the host's own functions (an embedding's `.cbi` files) are given to the
server as `interfaces`, relative paths taken from the project folder:

```json
{
  "lsp": {
    "colibri": {
      "initialization_options": {
        "interfaces": ["engine.cbi", "/abs/path/other.cbi"]
      }
    }
  }
}
```

To run a `colibri` that is not on your `PATH`, give its path (and, if you need them, other
arguments; the default is `["lsp"]`):

```json
{
  "lsp": {
    "colibri": {
      "binary": {
        "path": "/home/me/colibri/target/release/colibri",
        "arguments": ["lsp"]
      }
    }
  }
}
```

## Working on the extension

`editors/zed/check.sh` runs every check: it regenerates the parser and compares it with the
committed `src/`, runs the grammar tests, parses every `.colibri` file of the repository,
compiles the queries and builds the extension for `wasm32-wasip2`. It needs the `tree-sitter`
CLI (the version is named in the script) and `rustup target add wasm32-wasip2`;
`check.sh --no-extension` skips the Rust part.

After a change to `grammar.js`, regenerate the parser and commit it with the grammar, because Zed
compiles `src/parser.c` straight from the repository:

```sh
cd editors/tree-sitter-colibri
tree-sitter generate --abi 14
```

`languages/colibri/highlights.scm` is a copy of `editors/tree-sitter-colibri/queries/highlights.scm`;
`check.sh` fails if they differ. The `rev` in `extension.toml` is the commit of the repository
that holds the grammar: set it to the commit that contains your grammar changes.

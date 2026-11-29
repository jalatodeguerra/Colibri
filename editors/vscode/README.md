# Colibri for VS Code

Syntax highlighting for `.colibri` files, and a client for the Colibri language server
(`colibri lsp`): diagnostics as you type (the whole package is checked, with unsaved buffers),
format document, hover (types and signatures) and go to definition. It also contributes a debugger
(`colibri debug`): breakpoints, stepping, the call stack, variables and coroutines as threads.

## Install

The extension needs the `colibri` executable on your `PATH` (or set `colibri.server.path`); see
[guide/install.md](../../guide/install.md).

Each [release](https://github.com/jalatodeguerra/Colibri/releases) has the extension as
`colibri-vscode-VERSION.vsix`. Install it with

```sh
code --install-extension colibri-vscode-0.1.0.vsix
```

or in VS Code: Extensions view, the `...` menu, "Install from VSIX...". The .vsix of every CI run
on `main` is also kept as the `colibri-vscode` artifact of its workflow run.

To build the .vsix yourself (needs Node.js 18 or later):

```sh
cd editors/vscode
npm ci
npm run package    # writes colibri.vsix
code --install-extension colibri.vsix
```

To work on the extension, run `npm ci && npm run bundle` once and then
`code --extensionDevelopmentPath=editors/vscode` from the repo root; run `npm run bundle` again
after changing `extension.js`.

## Debugging

Press F5 in a `.colibri` file to debug it, or add a configuration to `.vscode/launch.json` (the
snippets "Colibri: Launch ..." write one):

```json
{
  "type": "colibri",
  "request": "launch",
  "name": "Colibri: launch the current file",
  "program": "${file}",
  "cwd": "${workspaceFolder}"
}
```

Attributes: `program` (a script or a package folder; required), `args`, `cwd`, `features`
(fixed by the first launch of a session), `stopOnEntry`, `noDebug` (what "Run Without
Debugging" sets) and `watch` (reload the program when its files change while its coroutines run;
breakpoints stay where they were set). See [guide/debugging.md](../../guide/debugging.md) for
what it can and cannot do.

## Tests

`node editors/vscode/check-package.mjs` checks the manifest. `node test/run.mjs` (after
`npm run package`; under `xvfb-run -a` on Linux) installs `colibri.vsix` into a fresh VS Code,
which it downloads, opens a file and checks the diagnostics and formatting that come from
`colibri lsp`. Name the `colibri` to use with `COLIBRI=path/to/colibri` if it is not on `PATH`. CI
runs both on Linux, macOS and Windows.

## Settings

- `colibri.server.path`: the executable (default `colibri`), for the language server and the
  debugger.
- `colibri.interfaces`: `.cbi` files of the host program, relative to the workspace folder, so
  host functions and types check. `.cbi` files at the top of a folder with a `colibri.toml`
  are picked up without listing them. Restart the server (reload the window) after changing.

## Other editors

A Zed extension is in [`editors/zed`](../zed/README.md). `colibri lsp` speaks plain LSP over
stdio; point any other client at it. Pass the interface files as
`initializationOptions`: `{"interfaces": ["engine.cbi"]}`.

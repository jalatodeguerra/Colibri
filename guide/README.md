# The Colibri guide

**Start here**

- [Installing Colibri](install.md): from a release or from source, and what needs Rust installed.
- [Tutorial](tutorial.md): learn the language by building a word counter, a tested package and an
  HTTP service.
- [Colibri for Python and Go programmers](from-python-and-go.md): the language side by side with the
  two it is closest to, and the habits to unlearn.

**The language**

- [Language tour](tour.md): one short section for each feature, for programmers who know other
  languages.
- [Built-in types and functions](builtins.md): `str`, `List`, `Map`, `Set`, numbers, `Result`, and
  the functions that need no `import`.
- [Coroutines and thread tasks](tasks.md): waiting and computing at the same time, channels,
  `Shared` and `Mutex`, and what a task copies.
- [Standard library reference](std/README.md): one generated page for each module.

**Building programs**

- [Packages and dependencies](packages.md): `colibri.toml`, modules and `pub`, path and git
  dependencies, `colibri.lock`, features and `@when`.
- [Testing](testing.md): `test` blocks, assertions, `colibri test` and what its output means.
- [The tools](tools.md): `fmt`, `check`, the editor, the REPL, hot reload, the leak detector, the
  profiler and `colibri build`.
- [Debugging](debugging.md): breakpoints, stepping, coroutines as threads and hot reload with
  `colibri debug`.

**Connecting to other code**

- [Embedding in Rust](embedding.md): loading scripts into a Rust program, calling them, giving them
  Rust functions and types, limiting what they may do, and running scripts you do not trust.
- [Rust bindings](rust-bindings.md): packages that call Rust crates, and the commands that build
  and run them.
- [Calling C libraries](ffi.md): `extern "C"` blocks, `@repr(C)` structs and `unsafe` pointers.

Colibri is early and pre-release. The pages describe what works today, and mark what is planned.
Every sample in the guide is checked by the project's tests, and the ones that show their output
are run; the Rust samples in the embedding page are compiled and run as documentation tests.

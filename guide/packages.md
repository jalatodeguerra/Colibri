# Packages and dependencies

A single file is enough for a script. A program of any size is a **package**: a folder with a
`colibri.toml`, whose files are modules that import each other, and which can depend on other
packages from a folder on disk or from a git repository. This page covers the manifest, the
folder layout, the way names are shared, dependencies, the lock file and features. The
[tutorial](tutorial.md#10-a-real-program-counting-words) builds a small package step by step, and
the [tour](tour.md#modules-and-packages) has the short version.

- [A new package](#a-new-package)
- [Modules and `import`](#modules-and-import)
- [What is shared: `pub`](#what-is-shared-pub)
- [Dependencies from a folder](#dependencies-from-a-folder)
- [Dependencies from git](#dependencies-from-git)
- [Features and `@when`](#features-and-when)
- [The rest of the manifest](#the-rest-of-the-manifest)

## A new package

`colibri new NAME` makes the folder `NAME` (it must not exist, or be empty) with a manifest, a
`main.colibri` that has a test in it, and a `.gitattributes` that keeps `*.colibri`, `*.cbi` and the
manifest and lock files with LF line ends in a Windows checkout (`core.autocrlf` would turn them
into CRLF, which a `.cbi` can do without but a diff cannot):

```console
$ colibri new hello
Created the package in `hello`.
Try:  cd hello && colibri run && colibri test
$ cd hello
$ ls -A
.gitattributes  colibri.toml  main.colibri
$ cat colibri.toml
[package]
name = "hello"
```

The folder is the package, and **`colibri.toml` is what makes it one**. `colibri run`, `check`,
`test`, `fmt` and `build` take a folder as well as a file, and with no argument they use the
current folder. The package starts at `fn main()` in `main.colibri`, or at the top-level
statements of that file when it has no `main`.

The `[package]` table has `name`, which is required, and the optional `ffi = true` (the package
may contain `extern` blocks), `allow-ffi` and `allow-rust` (the git dependencies that may do the
same; see below). There is no `version` key: a package is its source, and a dependency is pinned
by commit.

## Modules and `import`

One file is one module, and its name is its path from the package folder, with `.` for `/`. A
folder groups modules. In this package `main.colibri` imports the module in
`geometry/shapes.colibri`:

```toml,pkg=geo,file=colibri.toml
[package]
name = "geo"
```

```colibri,pkg=geo,file=geometry/shapes.colibri
pub struct Rect {
    pub w: float
    pub h: float
}

pub fn area(r: Rect) -> float => r.w * r.h

pub fn square(side: float) -> Rect => Rect { w: side, h: side }
```

```colibri,pkg=geo,file=main.colibri
import geometry.shapes
import geometry.shapes as g
import geometry.shapes.{Rect, area}

fn main() {
    print(shapes.area(shapes.square(2.0)))
    print(g.area(Rect { w: 2.0, h: 5.0 }))
    print(area(Rect { w: 1.0, h: 1.5 }))
}
```

```output
4.0
10.0
1.5
```

`import geometry.shapes` brings the module in under its last name, `shapes`. `as` gives it
another, and `.{A, b}` brings names in directly. An import belongs to the file that writes it:
another file of the package that wants `shapes` imports it too, and there is no re-export.

The standard library is imported by name (`import json`). If a module of your own has the same
name as a standard one, `import std.json` always means the standard library.

Files of one package may import each other in a cycle. Packages may not: a dependency cannot
depend, however indirectly, on the package that uses it.

## What is shared: `pub`

Names are shared by **package**, and a **folder is a package** as far as `pub` is concerned.
Files in one folder see each other's names whether or not they say `pub`. A name that a file in
another folder is to use, which includes the files of a subfolder that its parent uses, needs
`pub`. Fields are private to their package too, so a library offers a `pub fn` to build a struct
that has private fields.

In the sample above `geometry/shapes.colibri` is in a different folder from `main.colibri`, so
everything `main` uses is `pub`. The [tour](tour.md#visibility) has a sample that shows the
errors you get when something is not.

## Dependencies from a folder

A package lists the packages it uses in `[dependencies]`. The key is the name that `import`
uses, and `path` is a folder with a `colibri.toml` of its own, relative to the manifest. A
dependency's entry point is its **`lib.colibri`**: `import greet` reads `greet/lib.colibri`, and
`import greet.extra` reads another file of the dependency. Only what is `pub` there is visible.

The dependency here is a folder inside the package, to keep the sample in one place; it is usually
a sibling folder (`path = "../greet"`).

```toml,pkg=app,file=colibri.toml
[package]
name = "app"

[dependencies]
greet = { path = "libs/greet" }

[features]
default = ["shout"]
shout = []
```

```toml,pkg=app,file=libs/greet/colibri.toml
[package]
name = "greet"
```

```colibri,pkg=app,file=libs/greet/lib.colibri
pub fn hello(name: str) -> str => "Hello, {name}!"
```

```colibri,pkg=app,file=libs/greet/extra.colibri
pub fn bye(name: str) -> str => "Goodbye, {name}."
```

```colibri,pkg=app,file=main.colibri
import greet
import greet.extra

@when(shout)
fn decorate(s: str) -> str => s.to_upper()

@when(!shout)
fn decorate(s: str) -> str => s

fn main() {
    print(decorate(greet.hello("Ana")))
    print(extra.bye("Ana"))
}
```

```output
HELLO, ANA!
Goodbye, Ana.
```

(The `[features]` table is explained [below](#features-and-when).) A path dependency is read from
where it is, so edits to it show at once; nothing is copied or locked.

### A library package

A package that is only meant to be used by others needs no `main.colibri`: a folder with a
`colibri.toml` and a `lib.colibri` is a **library package**. `colibri check`, `colibri test`,
`colibri fmt` and the editor work on it as on any package, starting from `lib.colibri` and the
modules it imports; `colibri test` runs the tests of every file under the folder, also the ones
nothing imports. With `[rust-dependencies]`, `colibri bindings` and `colibri test` build the
bindings as they do for a program. There is nothing to start, so `colibri run` and
`colibri build` on a library say that it has no `main.colibri`. A package that has both files is
a program that other packages can import: the program starts at `main.colibri`, and
`import` from another package reads `lib.colibri`.

## Dependencies from git

A dependency can name a git repository and the commit that is wanted: a `tag`, a `branch`, a
`rev` (a hash, or the start of one), or none of them for the head of the default branch.

```toml
[dependencies]
greet = { git = "https://example.com/me/greet.git", tag = "v1.2.0" }
other = { git = "https://example.com/me/other.git", branch = "main" }
exact = { git = "https://example.com/me/exact.git", rev = "3b795608f3" }
```

A repository that holds several packages (a monorepo) is used with `dir`, the folder of the
package inside the repository. It is written relative to the root of the repository, with `/`,
and may not leave it (`..` and absolute paths are errors). Without `dir` the package is the
repository's root.

```toml
[dependencies]
sqlite = { git = "https://example.com/me/colibri-libs.git", tag = "v0.3.0", dir = "packages/sqlite" }
```

The commit is still the repository's, so two dependencies on one repository with different `dir`s
get the same commit when they ask for the same `tag`, `rev` or `branch`. The package in `dir` is
a package like any other: its own `path` dependencies may point at its siblings in the repository
(`path = "../shared"`), and so may the `path` of its `[rust-dependencies]`, as long as they stay
inside the repository.

The first `colibri run`, `check`, `test` or `build` fetches what is missing into a cache folder
(`git` must be installed) and writes the exact commits to **`colibri.lock`**:

```console
$ colibri run
  locking greet to 7c6d48d6eb (tag `v1.2.0`)
Hello, Ana!
$ cat colibri.lock
# colibri.lock: written by `colibri`; do not edit by hand.
# It pins every git dependency to the commit it was resolved to. `colibri update` moves it.

[git.greet]
url = "https://example.com/me/greet.git"
tag = "v1.2.0"
commit = "7c6d48d6eb215e5d29cf2cd62e8a7be4e13d558c"
```

(A dependency with a `dir` has a `dir = "..."` line there too: the lock is for that folder of the
repository.)

Commit `colibri.lock`. From then on every machine gets the commit in the lock, whatever a branch or
a tag now points to. A tag that was moved, or a branch that has new commits, changes nothing
until you ask:

```console
$ colibri update
  updating greet: 7c6d48d6eb -> 3b795608f3 (tag `v1.2.0`)
$ colibri update greet     # only this dependency, and the ones it depends on
```

- `--locked` fails if `colibri.lock` is missing or would change, instead of writing it. It is
  the flag for CI.
- `--offline` never uses the network: the dependencies must be in the cache already.
- `colibri update --path DIR` updates the package in another folder.

Without `dir` the package is the root folder of the repository. A package that lives in a folder
of a larger repository is named with `dir`, as above (or used with `path =` from a clone, a
submodule or a copy).

A git dependency is a package like any other, with its own `colibri.toml`, and its own
dependencies are fetched and locked with yours. Be careful with what you depend on: a Colibri
dependency is code that runs with your program's permissions. A git dependency that declares
`ffi = true` (it calls C libraries) or `[rust-dependencies]` (it builds Rust code) is refused
unless the root package names it in `allow-ffi` or `allow-rust`:

```toml
[package]
name = "app"
allow-ffi = ["sdl"]
```

There is no package registry, and none is planned for the first release: a dependency is a path
or a git URL.

## Features and `@when`

A feature is a name that the build turns on or off, and `@when(name)` keeps an item only where
the feature is on. Features are declared in `[features]`: each is a list of the features it
turns on too, and `default` is the list that is on unless the build says otherwise.

```toml
[features]
default = ["shout"]
shout = []
verbose = ["shout"]       # turning on `verbose` also turns on `shout`
```

The package above has two versions of `decorate`, and the `default` list picks the first. The
command line chooses the others:

```console
$ colibri run
HELLO, ANA!
Goodbye, Ana.
$ colibri run --no-default-features
Hello, Ana!
Goodbye, Ana.
$ colibri run --no-default-features --feature shout
HELLO, ANA!
Goodbye, Ana.
```

`--feature NAME` (any number of times), `--no-default-features` and `--release` work the same
for `run`, `check`, `test`, `build` and `repl`. A feature that the manifest does not declare is
an error, and so is a name in `@when` that nothing declares, so a typo cannot silently turn a
branch off. A script has no manifest, so `--feature` is the only way to turn one on there.

A condition can also test `os` (`"linux"`, `"macos"`, `"windows"`, and `"web"` in a web build),
`arch` (`"x86_64"`, `"aarch64"`, `"wasm32"`) and `debug` (true unless `--release`), with `!`, `&&`,
`||` and parentheses. A dependency's features are asked for in the dependent's manifest:

```toml
[dependencies]
audio = { path = "../audio", features = ["wav"], default-features = false }
```

`default-features = false` turns off the dependency's `default` list for your package, and
`features` turns on the ones you want.

## The rest of the manifest

- `[build] assets = ["data/", "img/*.png"]` lists files that `import assets` reads from the
  package folder under `run` and `test`, and from inside the executable after `colibri build`.
- `[build] runner = "runners/host.so"` names the file `colibri build` copies as the runner (an
  executable, or with `--lib` a shared library), a path inside the package folder written with
  `/` (no `..`, no link out of the folder). It is there for a package that ships a runner, or for a
  dependency that needs one (a plugin framework): `colibri build --lib` needs no `--runner` then.
  A program has one runner, chosen in this order: `--runner` on the command line, then the
  `[build] runner` of the package being built, then the `[build] runner` of a dependency. Two
  dependencies that name different files are an error that names both: say which in your own
  `[build]`, or pass `--runner`. The runner is checked as `--runner` is (same version, same
  platform and kind, same Rust bindings); without `--target` the platform is the one the build
  runs on.
- `[rust-dependencies]` lists Rust crates that the package calls; see
  [Rust bindings](rust-bindings.md). The optional [`sqlite`](../packages/sqlite) package is one
  that depends on a Rust crate.

A key that the manifest does not know is an error that lists the keys that are allowed, so a
misspelt table never turns into nothing. A manifest that holds a credential (a URL with a
password, say) is refused whole.

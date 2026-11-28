# Installing Colibri

Colibri is one program, `colibri`. It runs, checks, formats, tests and builds Colibri programs, and
needs nothing else to do so: no Rust, no runtime to install. There are two ways to get it. Take a
release, or build it from source.

## From a release

Each release on the
[releases page](https://github.com/jalatodeguerra/Colibri/releases) has an archive for each of
these systems:

| System | Archive |
|---|---|
| Linux, x86-64 | `colibri-VERSION-x86_64-unknown-linux-gnu.tar.gz` |
| Linux, arm64 | `colibri-VERSION-aarch64-unknown-linux-gnu.tar.gz` |
| macOS, Apple silicon | `colibri-VERSION-aarch64-apple-darwin.tar.gz` |
| macOS, Intel | `colibri-VERSION-x86_64-apple-darwin.tar.gz` |
| Windows, x86-64 | `colibri-VERSION-x86_64-pc-windows-msvc.zip` |

The Linux archives are built on Ubuntu 22.04 and need glibc 2.35 or newer (Ubuntu 22.04, Debian 12
or later). On an older system, build from source.

### The install script

On Linux and macOS:

```console
$ curl -fsSL https://raw.githubusercontent.com/jalatodeguerra/Colibri/main/install.sh | sh
```

The script picks the archive for your system, downloads it from the latest release, checks it
against the release's `SHA256SUMS`, and puts `colibri` in `~/.colibri/bin`. It stops, and installs
nothing, if the checksum does not match. It then tells you whether that folder is on your `PATH`
and, if not, the line to add to your shell's startup file:

```console
$ export PATH="$HOME/.colibri/bin:$PATH"
```

Options come after `sh -s --` when the script is piped, or after the script's name when it is
saved first:

```console
$ curl -fsSL https://raw.githubusercontent.com/jalatodeguerra/Colibri/main/install.sh | sh -s -- --version 0.1.0 --dir "$HOME/bin"
```

- `--version V` installs release `V` (`0.1.0` or `v0.1.0`) instead of the latest.
- `--dir DIR` installs into `DIR` instead of `~/.colibri/bin`.

On Windows, in PowerShell:

```console
> irm https://raw.githubusercontent.com/jalatodeguerra/Colibri/main/install.ps1 | iex
```

It does the same: it installs `colibri.exe` in `~\.colibri\bin` and adds that folder to your user
`PATH` (open a new terminal for it to show). To choose a version or a folder, save the script and
run `.\install.ps1 -Version 0.1.0 -Dir C:\tools\colibri`; `-NoPath` leaves your `PATH` alone.

### By hand

Download the archive for your system and `SHA256SUMS` from the release, check the archive, unpack
it, and put `colibri` (`colibri.exe` on Windows) in a folder on your `PATH`:

```console
$ sha256sum --check --ignore-missing SHA256SUMS
$ tar -xzf colibri-0.1.0-x86_64-unknown-linux-gnu.tar.gz
```

(On macOS, `shasum -a 256 --check --ignore-missing SHA256SUMS` does what the first command does.)

## From source

You need Rust (install it with [rustup](https://rustup.rs)) and git:

```console
$ git clone https://github.com/jalatodeguerra/Colibri
$ cd Colibri
$ cargo install --path crates/colibri-cli
```

This puts `colibri` in `~/.cargo/bin`. A plain build from source does not include the web runner that
`colibri build --web` writes; the releases do.

## Check it

```console
$ colibri --version
colibri 0.1.0
```

## Rust bindings need cargo

A program that uses only Colibri and its standard library needs nothing but `colibri`, and so does
a program built with `colibri build`: the built file runs on its own.

A package that [calls Rust crates](rust-bindings.md) is different. Its project runner is
`colibri` plus the package's binding crates, compiled by cargo the first time, so **Rust must be
installed on any machine that runs, tests or builds such a package** (`colibri check`, `fmt` and
the language server do not need it). The built executable of a package with bindings runs without
Rust.

The runner is compiled against Colibri's engine crates. A `colibri` from a release does not carry
them, so it fetches them from the Colibri repository, at the commit the release was built from,
the first time (this needs a network, and takes a few minutes). To use a checkout instead, set
`COLIBRI_SOURCE` to its folder; its version must be the same as `colibri --version`.

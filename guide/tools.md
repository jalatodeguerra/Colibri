# The tools

Everything is one program, `colibri`. This page goes through what it does besides running a
program: formatting, checking, the editor, the REPL, running with hot reload, finding leaks and slow
code, and building an executable. [Debugging](debugging.md), [testing](testing.md) and
[packages](packages.md) have pages of their own.

| Command | What it does |
|---------|--------------|
| `colibri run [file or folder]` | check, then run (`--watch`, `--leaks`, `--profile`, `--profile-rc`) |
| `colibri check [file or folder]` | type-check only |
| `colibri fmt [paths]` | format files in place (`--check` only reports) |
| `colibri test [file or folder]` | run the tests, see [testing](testing.md) (`--realtime` audits the calls into `@realtime` functions, see [real-time functions](testing.md#real-time-functions---realtime)) |
| `colibri repl` | an interactive session |
| `colibri lsp` | the language server, for editors |
| `colibri debug` | the debug adapter, see [debugging](debugging.md) |
| `colibri build [file or folder]` | one executable that holds the program (`--target`, `--lib`, `--web`) |
| `colibri build-rt [file or folder]` | compile the `@realtime` code to an object file and a pack, see [Building real-time code](#building-real-time-code-build-rt) |
| `colibri new NAME`, `colibri update` | start a package, move its git dependencies, see [packages](packages.md) |
| `colibri bindings` | build and describe the Rust crates of a package, see [Rust bindings](rust-bindings.md) |

`colibri --help` and `colibri COMMAND --help` list every option. A command that takes a "file or
folder" takes a script, or a package folder (the current folder when you say nothing). Arguments
after the file go to the program, where it reads them with `os.args()` or the `args` module; put
them after `--` if they could be taken for the tool's own flags. With no file, everything after
`--` goes to the program of the current folder: `colibri run -- build --src site` runs the package
here with the arguments `build --src site`.

- [Formatting: `fmt`](#formatting-fmt)
- [Checking: `check`](#checking-check)
- [In your editor: `lsp`](#in-your-editor-lsp)
- [The REPL](#the-repl)
- [Hot reload: `run --watch`](#hot-reload-run---watch)
- [Stopping a program: Ctrl-C and `SIGTERM`](#stopping-a-program-ctrl-c-and-sigterm)
- [The leak detector](#the-leak-detector)
- [The profiler](#the-profiler)
- [The native tier: `--native`](#the-native-tier---native)
- [Building: `build`](#building-build)
- [Building real-time code: `build-rt`](#building-real-time-code-build-rt)

## Formatting: `fmt`

There is one style and no options, so there is nothing to argue about and nothing to configure.
`colibri fmt` rewrites the files it is given (a file, or a folder, which it searches; the current
folder by default). `colibri fmt --check` changes nothing and exits with 1 listing the files that
would change, which is the form for CI. `colibri fmt -` reads standard input and writes the
formatted text to standard output, which is how editors call it.

```console
$ cat messy.colibri
fn   add(a:int,b:int)->int{return a+b}
$ colibri fmt messy.colibri
$ cat messy.colibri
fn add(a: int, b: int) -> int { return a + b }
$ colibri fmt --check .
$ echo $?
0
```

The formatter keeps your comments, breaks long lines the same way every time, and leaves a file
that does not parse as it was, and says why. The samples in this guide are all kept
formatted by a test.

## Checking: `check`

`colibri check` reads and type-checks a program, with every module and dependency, and runs
nothing. It is fast and has no effects, so run it as often as you like. It prints every error it
finds, with the place and often a hint, and exits with 1 if there was one. Warnings are printed
too and do not change the exit code, unless you ask for it with `--deny-warnings`. The ones you
will meet are an `unused mut` (a `let mut` or `mut` parameter that is never assigned), an unused
variable, code that can never run, a `Result` that was dropped, and a use of something marked
`@deprecated`.

Each warning has a name that it shows in a note (`unused_variable`, `unused_mut`, `unused_import`,
`unused_value`, `unused_result`, `unreachable_code`, `unreachable_arm`, `shadowed_binding`,
`deprecated`), and `@allow(name)` on a function, method, `impl`, type or `import` silences that
warning inside it (see [the tour](tour.md#conditional-code-and-deprecation)). `colibri check
--deny-warnings` prints the warnings as usual and then exits with 1 if any is left, which is what a
CI job wants; `colibri run` and `colibri test` take the same flag and stop with 1 before any code
of the program, or any test, has run. `colibri run --watch` refuses the flag, since it reloads
into a program that is already running.

```colibri
fn average(xs: List[int]) -> float? {
    if xs.is_empty() {
        return none
    }
    let mut total = 0
    for x in xs {
        total += x
    }
    return some(float(total) / float(xs.len()))
}

fn main() {
    print(average([1, 2, 3, 4]) or 0.0)
    print(average([]) or 0.0)
}
```

```output
2.5
0.0
```

`colibri run` and `colibri test` check first, so a program with an error never starts.
`colibri check --web` checks a program as `colibri build --web` does, against the smaller standard
library of a page. A host program's functions are described by an interface file, which
`colibri check --interface host.cbi` takes (see [embedding](embedding.md#interface-files)).

### The `@realtime` report

`colibri check --realtime-report` prints, after the diagnostics, what the check of
[`@realtime`](builtins.md#realtime-code-for-an-audio-thread) found in the program: for each
`@realtime` function or method its name and place (the line of its attribute), the forms of the
allow-list that it uses with the milestone of the compiler that lowers each (`since`), how often
and where it first uses each, the `@realtime` functions and interface methods it calls, the host
functions it calls, and every refusal with its kind, line, column and the hint that says what to
write instead. The report is plain text on standard output; the refusals are errors, as they are
without the flag, so the exit code is the one of `colibri check` (1 if there is a refusal, or any
other error). For a program with no `@realtime` function the report is one line that says so, and
a program with another error gets one line that says there is no report, since the pass runs on a
program that checks.

For this program (`filter.colibri`), whose `run` builds a list:

```colibri,error
class Filter {
    a: float = 0.5
    y: float = 0.0
}

impl Filter {
    @realtime
    fn tick(self, x: float) -> float {
        self.y += self.a * (x - self.y)
        return self.y
    }
}

@realtime
fn run(f: Filter, x: float) -> float {
    let xs = [x, x]
    return f.tick(xs[0])
}

fn main() {
    print(run(Filter {}, 1.0))
}
```

```output
a list literal is refused in the `@realtime` function `run`
```

the report is

```text
@realtime report: 2 functions, 1 refusal (forms admitted: milestone M1 and earlier)

Filter.tick  (filter.colibri:7)
  forms:
    scalars and control flow [since M1]: 8 uses (first at line 9)
    class fields [since M1]: 4 uses (first at line 9)
  calls: none
  host functions: none
  refusals: none

run  (filter.colibri:14)
  forms:
    scalars and control flow [since M1]: 6 uses (first at line 16)
    list element, len [since M1]: 1 use (first at line 17)
    locals of a reference type [since M1]: 1 use (first at line 16)
    calls of @realtime functions [since M1]: 1 use (first at line 17)
  calls: Filter.tick
  host functions: none
  refusals (1):
    line 16:14 [list_literal] a list literal is refused in the `@realtime` function `run`
      hint: build lists at `activate`; in the audio path read and write the elements of a list that already exists
```

The forms and their milestones are those of the allow-list in the builtins page; the refusal
kinds are names such as `list_literal`, `string_building`, `call_unmarked`, `call_host` and
`recursion`. `colibri check` has no JSON output, so there is none for the report.

## In your editor: `lsp`

`colibri lsp` is a language server that speaks the Language Server Protocol on standard input and
output. It checks the whole package as you type, including the buffers you have not saved, and
offers what the checker knows:

- diagnostics, as soon as you stop typing;
- hover with types and signatures, and completion;
- go to definition, find references and the outline of a file;
- rename, which is refused, with the reason, where the editor cannot be sure to change every use;
- formatting, the same as `colibri fmt`.

The VS Code extension in [`editors/vscode`](../editors/vscode/README.md) has syntax highlighting,
the language client, and a debugger. It needs `colibri` on your `PATH` (or the setting
`colibri.server.path`). Each release has it as `colibri-vscode-VERSION.vsix`, which installs with
`code --install-extension colibri-vscode-VERSION.vsix`; its README says how to build it yourself.
The Zed extension in [`editors/zed`](../editors/zed/README.md) has highlighting and the language
client. Any other editor with an LSP client can run `colibri lsp` as the server for `.colibri`
files. For a program that is embedded in a Rust
host, the extension's `colibri.interfaces` setting lists the host's `.cbi` files. A host that
wants completions, hover and diagnostics in its own editor widget, with no protocol, uses the
analysis as a library (`colibri_lsp::Analysis`; see
[Embedding](embedding.md#completions-and-diagnostics-in-your-own-editor)).

## The REPL

`colibri repl` is for trying things. Type a statement, an expression (its value and type are
printed) or a declaration, and everything stays defined for the next line:

```console
$ colibri repl
colibri> let x = 21
colibri> x * 2
= 42 : int
colibri> fn sq(n: int) -> int => n * n
colibri> sq(7)
= 49 : int
colibri> :type [1, 2].map(sq)
List[int]
```

A line that leaves a bracket or an expression open continues on the next line, and an empty line
submits it. `:help` lists the commands: `:type EXPR` shows the type without running the
expression, `:load FILE` loads the declarations of a file, `:run` runs the event loop until the
coroutines finish, `:reset` forgets everything and `:quit` (or Ctrl-D) leaves. Input piped to
standard input is read a line at a time with no prompt, so a REPL session can be scripted. The
REPL takes `--feature`, `--no-default-features` and `--release` as `run` does. `task.run` is
refused in the REPL (with a message that says so): a worker thread builds its own copy of a
program loaded from files, and a REPL session is not one. Coroutines (`go`, `wait`) work there.

## Hot reload: `run --watch`

`colibri run --watch` keeps the program running and applies your edits when you save. An edit that
only changes function bodies is patched into the running program, and it carries on where it
was. Any other edit (a new field in a struct, a changed signature) restarts it. A panic, or the
end of the program, waits for the next edit instead of exiting.

```colibri,no-run
fn message() -> str => "hello"

fn tick() {
    while true {
        print(message())
        wait(0.1)
    }
}

fn main() {
    go tick() // main returns; the event loop keeps the coroutine running
}
```

Run it with `colibri run --watch live.colibri`, change `"hello"` and save:

```console
$ colibri run --watch live.colibri
hello
hello
colibri: patched 1 function
bye
bye
```

A restart throws away the program's state. The two optional functions `save_state() -> str` and
`restore_state(s: str)` carry it across: before the restart the old program's `save_state` is
called, and the new program's `restore_state` is given the text it returned. Store whatever fits
in a string (numbers, or JSON for more):

```colibri,no-run
import str

let mut score = 0

fn save_state() -> str => "{score}"

fn restore_state(s: str) {
    score = str.parse_int(s) or 0
}

struct Player {
    name: str
}

fn tick() {
    while true {
        score += 1
        print("score {score}")
        wait(0.1)
    }
}

fn main() {
    go tick()
}
```

Add a field to `Player` and save: the tool prints `colibri: restarted (a struct, class, enum or
interface changed, state carried)` and the score goes on from where it was. The edits
are applied while the program is waiting, between event-loop ticks, so a program that never waits
cannot be reloaded. The editor's debugger does the same with `"watch": true` in its launch
configuration. `--watch` does not combine with `--leaks` or `--profile`.

## Stopping a program: Ctrl-C and `SIGTERM`

By default Ctrl-C (`SIGINT`) and `SIGTERM` end the program at once: the process is gone, no `defer`
runs and no `Drop` hook runs. That is fine for a script and wrong for a service, which has files to
close and a database to flush. A program that wants to shut down cleanly asks to be told:
`os.interrupted()` gives a `Channel[str]` that receives `"interrupt"` for Ctrl-C and `"terminate"`
for `SIGTERM`. The first call is what turns the handler on, so a program that never calls it
behaves as before.

```colibri
import os

fn main() {
    let signals = os.interrupted()
    // Nothing was sent: `try_recv` does not wait, and gives `none`.
    print(signals.try_recv())
}
```

```output
none
```

A signal waits in the channel until the program takes it, with `recv`, `try_recv`, `for name in
signals` or `task.select` (to wait for a signal and something else at once). From then on Ctrl-C
does not end the program; the program ends when it decides to. A service starts a coroutine that
waits for the signal and stops the server, so `serve` returns and `main` ends the usual way, with
its `defer`s and `Drop` hooks run and exit code 0:

```colibri,no-run
import httpd
import os

fn main() -> Result[()] {
    let server = httpd.listen("127.0.0.1:8080")?
    let signals = os.interrupted()
    go fn() {
        if let some(name) = signals.recv() {
            print("stopping on {name}")
        }
        // Idle connections close, busy ones finish their response; after 5 seconds the rest
        // are cancelled.
        server.stop(5.0)
    }()
    defer print("closed the database")
    return server.serve(fn(r: httpd.Request) => ok(httpd.text(200, "hello\n")))
}
```

A few rules:

- Every call of `os.interrupted()` gives a channel of its own, and a signal goes to all of them.
- A coroutine that only waits for the signal does not keep the program alive: if `main` and
  everything else end first, the program ends and the waiting coroutine is cancelled. (A `main`
  that itself waits for such a coroutine, with `join`, waits for the signal.)
- Two signals less than 300 ms apart count as one Ctrl-C. A later one is put in the channel like
  the first, so a program can take Ctrl-C more than once, to cancel a job or to hurry a shutdown.
- Shutdown must not hang you. A signal that comes while an earlier one still lies **untaken** in a
  channel ends the process at once, with exit code 130 (`SIGINT`) or 143 (`SIGTERM`), and no
  `defer` runs. So a program that is busy in a loop that never waits, or that never reads its
  channel, is ended by the second Ctrl-C; and a shutdown that takes the first signal and then
  hangs is ended by the third. A program that keeps reading its channel in a loop takes every
  Ctrl-C itself and is never ended this way: stop it with `SIGKILL` (`kill -9`) or give it its own
  way out.
- A program that never called it, or let go of all its channels, is ended by the signal as before
  (the exit status says it was killed by the signal).
- Only the main program asks. `os.interrupted()` in a thread task panics; call it in `main` and
  pass the channel to the task.
- `colibri test` leaves the signals alone: in a test the channel never receives anything. A program
  that embeds Colibri keeps its own signal handling too (`StdConfig.signals`, [embedding](embedding.md));
  the channel it gives never receives anything (a `recv()` on it with nothing else to run waits for
  ever), and the host decides how a program is told to stop.
- On Windows the same applies to the console's Ctrl-C and Ctrl-Break (`"interrupt"`), and to closing
  the console window, logoff and shutdown (`"terminate"`; the system ends the process a few seconds
  after the event, so a program has little time to clean up).
- `colibri run --watch` for a package with Rust bindings passes a `SIGINT` or `SIGTERM` that
  another process sent to it (`kill`) on to the program, which shuts down as above, and ends with
  it. A Ctrl-C of the terminal reaches the program by itself.
- A signal the process was started ignoring (`nohup`) stays ignored.

## The leak detector

Memory is reference counted, so it is freed the moment the last reference goes. The one thing
counting cannot free is a **cycle**: objects that point at each other keep each other alive. This
program leaks:

```colibri
class Node {
    name: str
    next: Node? = none
}

fn main() {
    let a = Node { name: "a" }
    let b = Node { name: "b", next: some(a) }
    a.next = some(b) // a cycle: reference counting never frees it
    print(a.name)
}
```

```output
a
```

`colibri run --leaks` finds such cycles when the program ends and says where they were made:

```console
$ colibri run --leaks cycle.colibri
a
warning: 1 leaked reference cycle (reference counting never frees a cycle; make one link `weak`)
  leak: a cycle of 2 objects: Node(name: "a") -> next -> Node(name: "b") -> next -> Node(name: "a")
    allocated at Node at cycle.colibri:7, Node at cycle.colibri:8
```

The cure is to make the link that points back `weak`, as in a tree whose children point at their
parent. A `weak` field reads as an optional, and does not keep its target alive:

```colibri
class Node {
    name: str
    next: weak Node
}

fn main() {
    let a = Node { name: "a", next: none }
    let b = Node { name: "b", next: a }
    a.next = b
    print(a.name)
}
```

```output
a
```

With `--leaks=error` the exit code is 1 when there is a leak, which suits CI, and
`colibri test --leaks` checks each test. A cycle is reported when it passes through a class object
or a closure; a cycle made only of lists, maps and sets is not seen.

## The profiler

`colibri run --profile` samples the program about every thousand steps and, when it ends, writes a
flame graph (`profile.svg`, or the file you name with `--profile=FILE`) and the stacks it was drawn
from (`profile.folded`, one `main;load;parse 1234` line per stack, which other flame graph tools
read too), and prints the heaviest functions and lines. Open the SVG in a browser.

```colibri
fn fib(n: int) -> int {
    if n < 2 {
        return n
    }
    return fib(n - 1) + fib(n - 2)
}

fn main() {
    print(fib(24))
}
```

```output
46368
```

```console
$ colibri run --profile fib.colibri
46368
profile: 34.0 ms
written: profile.folded, profile.svg

  self   total  function
100.0%  100.0%  fib

  self  line
 50.3%  fib.colibri:2
 25.7%  fib.colibri:5
 24.0%  fib.colibri:3
```

*Self* is the time spent in the function's own code, *total* includes what it called. A coroutine's
stack starts at `go name`, a built-in written in Colibri shows as its own name (`List.map`), and
a call into the host or the standard library shows as `[native: name]`. Time the program spends
waiting (`wait`, the event loop between ticks) is the root `[idle]`, so a program that mostly waits
shows mostly that. By default a sample weighs real time, so the profile changes from run to run;
`--profile-weight=steps` weighs by steps instead, and gives the same profile every time, which is
what you want when comparing two versions of a function. `colibri test --profile` makes one
profile of all the tests. Profiling costs a few percent, and a program shorter than a thousand
steps has no sample to draw from.

**Reference-count traffic.** Passing a string, list, map or struct to a function, reading it from a
collection and letting it go out of scope each take or give up a reference, and in a hot loop that
adds up. `colibri run --profile-rc` counts those operations for each line and prints the lines with
the most, which are where passing less around, or reading an item once instead of on every trip,
pays off:

```console
$ colibri run --profile-rc names.colibri
rc traffic: 4003 operations

  share    copies     drops    clones  line
 50.0%      1001      1001         0  names.colibri:7
 50.0%      1000      1000         0  names.colibri:4
  0.0%         0         1         0  names.colibri:1
```

*Copies* are references taken, *drops* are references given up, *clones* are the deep copies that
`x.clone()` makes. The counting makes the run slower (10 to 30% for most programs), prints and
computes exactly what it did without the flag, and does not need `--profile`.

## The native tier: `--native`

`colibri` can compile the hot functions and loops of a program to machine code and run them there.
It is on by default in the `colibri` command on Linux, macOS and Windows: the mode is `auto`, which
compiles a function after about a thousand calls or loop trips, so a short script never pays for a
compile. A small closure of numbers that `map`, `filter`, `any`, `all`, `find`, `find_index` or
`fold` run over a list gets a compiled loop of its own once it has run over a few thousand elements.
The program means
the same thing either way: the same output, panics and exit codes, only faster for code that
runs long. The native tier is part of `colibri` on Linux (x86_64 and aarch64), macOS on Apple
silicon (aarch64) and Windows (x86_64). On other systems, and in the web runner, `colibri` runs
every program in the interpreter.

On macOS the machine code lives in `MAP_JIT` memory. A program that is notarised, or otherwise
signed with the hardened runtime (`codesign --options runtime`), may only have such memory if it
carries the `com.apple.security.cs.allow-jit` entitlement, given to `codesign` in a property list
(here `jit.entitlements`):

```text
<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0"><dict>
  <key>com.apple.security.cs.allow-jit</key><true/>
</dict></plist>
```

```console
$ codesign --force -s "Developer ID Application: ..." --options runtime \
    --entitlements jit.entitlements tool
```

Without it the process is not killed: the system refuses the memory, the tier turns itself off
and the program runs in the interpreter, a little slower. If you would rather not ask for the
entitlement, that is the result; to be sure of it, start the program with `COLIBRI_NATIVE=off`.
`colibri build` signs the program it writes ad hoc and without the hardened runtime, which needs
no entitlement; signing with your own identity for notarisation is yours to do, with the flags
above.

```console
$ colibri run --native=off tool.colibri       # the interpreter only
$ COLIBRI_NATIVE=off colibri run tool.colibri
$ colibri run --native=always tool.colibri    # compile at the first call, for testing
```

`--native=off|auto|always` decides for one run, and the environment variable `COLIBRI_NATIVE`
(the same three words) decides when there is no flag; the flag wins. Both reach `run`, `test`,
`repl` and a program made by `colibri build`, which reads `COLIBRI_NATIVE` when it starts. A
`--native` of `auto` or `always` in a `colibri` that was built without the tier is an error, and
`COLIBRI_NATIVE` there only prints a warning. Running with `--profile`, `--profile-rc` or under the
debugger uses the interpreter. So does a package with `[rust-dependencies]`: it runs in its
[project runner](rust-bindings.md), with `colibri run` as with the program `colibri build` makes of
it, and a project runner is built without the tier (it would otherwise compile Cranelift for
every project). The tier belongs to the `colibri` command: a Rust program that
embeds Colibri gets it only by asking, see [embedding](embedding.md#the-native-tier).

## Building: `build`

`colibri build` writes one executable that holds a program: its modules, the sources of its git
dependencies and the standard library, which is part of `colibri` itself. Copy the file to another
machine of the same kind and run it. It needs no `colibri`, no source files and no Rust.

```console
$ colibri build tool.colibri -o tool
built tool (3 source files, 14293760 bytes)
$ ./tool one two
```

It is a copy of `colibri` with the program appended, and it runs the way `colibri run` does: the
same output and exit codes (101 after a panic), every capability granted, and every argument
given to it goes to the program, including ones such as `--version` that `colibri` would read.
The program is checked first, and nothing is written if it does not check. `--release` makes
`@when(debug)` false, and `--feature` and `--no-default-features` decide the features, as for
`run`: the executable keeps the result. Without `-o` the file is named after the script or the
package folder. Files named under `[build] assets` in `colibri.toml` go inside, and `import assets`
reads them there.

The files that are not packed (a `ui/` folder next to the program, say) are found with
`os.program_dir()`, which is the folder of the executable; `os.exe_path()` is the executable
itself. Under `colibri run` and `colibri test` the same call gives the package folder (or the
folder of the script), whatever the current folder is.

**Another platform.** By default the executable is for the platform of the `colibri` that wrote it.
For another one, give a `colibri` of that platform and the same version (from its release; nothing is
downloaded) and name it:

```console
$ colibri build tool.colibri --target windows-x86_64 --runner ./colibri-windows/colibri.exe
built tool.exe (3 source files, 14551040 bytes)
```

The platforms are `linux-x86_64`, `linux-aarch64`, `macos-x86_64`, `macos-aarch64`, `windows-x86_64`
and `windows-aarch64`. `@when(os == ..)` and `@when(arch == ..)` are decided for the target.

**A shared library.** `--lib` writes a shared library (`.so`, `.dll` or `.dylib`) instead of an
executable: the program is appended to a *library runner*, a library that someone built to carry a
program (a plugin, an extension of another application), and that finds its program when it is
loaded. `colibri` is no library, so `--lib` needs `--runner`:

```console
$ colibri build app --lib --runner ./target/release/libhost.so -o app.so
built app.so (2 source files, 5242880 bytes)
```

The runner is looked at, never run, with the checks of an executable runner: it must be a shared
library of the target's system and processor (an ELF shared object that is no position-independent
program, a PE with the DLL flag, a Mach-O dylib or bundle), and say that it is the same `colibri`
version, and for a package with Rust bindings hold exactly its bindings. The other way round, a
library is refused as the runner of an executable (and by `run --runner`). Without `--target` the platform is this one. Without `-o` the
file is named after the program, with the suffix of the target. A library that is already a built
program is refused, like an executable.

The library reads its program from the end of its own file, with `colibri-pack` and
`colibri-runtime` (no `colibri-lang`; see [Embedding](embedding.md#a-library-that-carries-its-program)).
Sign the result after the pack is appended: a signature made before is no longer valid.

**For a web page.** `colibri build --web` writes a folder that any static file server can serve,
with the program running in the page:

```console
$ colibri build --web examples/web -o site
built site (1 source file, 1 asset; colibri.wasm 3595681 bytes, app.pack 1488 bytes): serve it with ...
```

The folder holds `index.html`, `colibri.js`, `colibri.wasm` (the runner, which is the engine built
for WebAssembly) and `app.pack` (the program). Serve it, because a page opened from disk cannot load
its files. `print` writes into the page, and `wait` hands control back to the browser, so the
program never blocks it. In a web build `os` is `"web"` and `arch` is `"wasm32"`, and the standard
library is the part that does not touch a machine: `math`, `json`, `str`, `regex`, `rand`, `time`,
`datetime`, `vec`, `base64`, `hex`, `hash`, `toml`, `csv`, `path`, `args` and `assets`. `fs`, `os`,
`io`, `process`, `net`, `websocket`, `http`, `httpd`, `extern` blocks and `task.run` are compile errors there,
and `colibri check --web` finds them without building. The web runner is part of the `colibri` of a
release; one built from source without it says so, and `--web-runner FILE` names one to use.

A package that calls Rust crates is built with a runner that has them inside, which needs Rust and
cargo once; see [Rust bindings](rust-bindings.md#shipping-with-colibri-build).

## Building real-time code: `build-rt`

`colibri build-rt` compiles the `@realtime` code of a program to an object file for a host that is
not `colibri` to link (a plugin written in Rust or C), and writes the pack that goes with it. It
needs a `colibri` built with `cargo build --features aot` (the compiler is left out of the
release, which only runs programs), and no cargo project of yours.

```console
$ colibri build-rt dsp.colibri --object dsp.o --pack dsp.pack \
      --fn total --implements Block:process
built dsp.o (9800 bytes, x86_64-unknown-linux-gnu) and dsp.pack
  program hash 10a9377424538cca29951a0a6230bba4663e7982ae5337ebfb11d2fede370148
  2 entries, 2 functions compiled; stack bound 16 bytes (limit 262144)
  entry total (key 0, role 1): budget 4194304 + 0/frame + 0/event, at most 4294967296
  entry Gain.process (key 41, role 1): budget 0 + 0/frame + 0/event, at most 4294967296
```

The program is checked first and nothing of it runs. The roots are named with `--fn NAME` (key 0,
role 1, 2, .. in the order given) and `--implements INTERFACE:method,method` (for every non-generic
class that implements the interface: the class's type number as key, the position of the method in
the list as role). Every root must be `@realtime` (a method too): the checker's rules for real-time
code then hold for everything the object holds, and a root that is not is refused by name. The
object holds the call graph of the roots; the build stops, naming the function, line, pc and
instruction, at a form that has no compiled form, and when an entry's static stack bound is over
`--stack-limit` (256 KiB by default). The object has no undefined symbol: the build checks it, so
the link of a plugin needs nothing but the object.

The compiler **inlines small functions** into their callers (a direct call, a method call on a
class, and the arms of a call through an interface): a callee of at most 160 Cranelift instructions
(after its own calls were inlined into it), up to eight times that much into one caller, never a
recursive one (recursion is refused). Faults, the loop budget and the results are what they are
without it: a fault in an inlined callee records the callee's function and line, and the caller
stops where it did. The static stack bound is computed from the code that is left: a callee that
was inlined is part of its caller's frame. That usually makes the bound smaller, but not always
(a caller's frame grows by what the inlined code spills, and it stays that size during the calls
it still makes), so a program close to `--stack-limit` can need `--no-inline`. The build prints
how many calls it inlined, and `--no-inline` turns it off (the object, and its program hash, then
differ).

In a loop that has no call, atomic or other synchronising operation left in it, a class field that
the loop reads (the fields of `self`, of a parameter, of a field that is itself an object, but not
those an interface method reaches through its receiver) is loaded once before the loop and kept in
a register; every store stays where it is, so a fault, a `break`, a `return` and a frozen object
behave exactly as without it. `floor`, `ceil`, `trunc`, `round`, `min` and `max` of floats and
`math.fract` are not calls at all on x86-64 and aarch64: the compiler writes them in line, with
the result of the interpreter's bit for bit (a NaN, a signed zero and a number of any size
included), so a loop that has only those is promoted on every target. A call of any other math function that the
compiler makes through the run-time table (`sin`, `exp`, `pow`, the `%` of two floats and the like)
is not such a call either: it reads and writes no object and cannot fault. `math.gcd`, which can
fault, the buffer operations and the host functions are. Integer and `bool` fields are kept across
such a call on every target. A `float` or `f32` field is kept across it on Windows x64 (in a register the
call leaves alone) and on aarch64 (saved to the stack around the call, which measured faster there),
up to eight floats in a loop; on x86-64 Linux and macOS it stays in memory in such a loop, since it
would only be saved to the stack, with no gain. The build prints how many fields it promoted, and
`--no-promote` turns it off (the object, and its program hash, then differ). It is also off with
`--tsan`.

A realtime host function (from an `--interface` file) is called through a **host shim**, a slot of
the run-time table the host fills. The build prints each one (`host shim 0 (slot 256): host.gain
fn(Float) -> Float`), and the object's record holds the same table: a host that is not `colibri`
fills the slots by name with `RtTableBuilder::with_object_shims` of `colibri-rt-abi`, and
`Vm::activate_object_with_shims` refuses, with `ActivateReason::Shim`, a host whose shims are
missing or have another signature than the code was compiled against.

The **program hash** (32 bytes, SHA-256) covers the pack's bytes (the program's sources, its
`@when` settings and the length and check sum of its assets), this version of `colibri`, the
layout numbers of the compiled code, every option that changes the code or what it means
(`--no-budget`, `--no-vectorize`, `--no-inline`, `--no-promote`, `--tsan`, `--rt-audit`, and the budget policy with its cap) and
the host shims the code calls, which the interface files decided. A host computes
the same hash from the pack it loaded, without the compiler, and `Vm::activate_object` refuses an
object whose hash differs with `ActivateReason::Program` (which tells a hook-mode object and
unreadable options apart; the hash itself cannot say which input differs): an object that was
built from other sources, by another `colibri`, or with other options never runs. The paths in the pack are the ones the program was read with, so
build from the same folder, with the same relative names, to get the same files and the same hash;
with the same inputs the two files are the same bytes.

Each entry records the **budget** that the host puts in `io.budget` for a call: `base + per_frame *
frames + per_event * events`, at most the cap (`BudgetHint::for_call`). The build derives the three numbers from the
loops the entry can reach: a counted `for` costs its trip count (`end - start`), a loop whose bound
is the number of frames (`--budget-frames-fn host.frames` names the host function that returns it)
or of events grows with them, and a loop whose count it cannot see (a `for x in list` among them,
unless the list is a module `const` written as a literal, whose length the build reads) is taken
to run `--budget-unknown-trip` times (1048576). A `while` has a count only when its counter starts at a
known value and steps up on every trip (`i += 1` after a `continue`, or on one branch, does not). The estimate is multiplied by `--budget-safety` (4). `--budget-base`, `--budget-per-frame`
and `--budget-per-event` replace the derived numbers. No call is given more than `--budget-max`
steps (4294967296 by default, about two seconds of the tightest loop, more than any call that
meets a deadline can do): loops whose counts the build cannot read multiply each other's estimate,
four of them nested would otherwise mean no limit at all, and the cap keeps a runaway loop
faulting. The build warns about an entry whose estimate for its largest call is over the cap,
naming the outermost loop it cannot count (`warning: the budget of entry nest (key 0, role 1) is
capped at 4294967296 steps ...; the most of it is the loop at line 4 of `nest`, whose count the
build cannot read ...`). The charge stays exact: a loop that runs over its budget faults with
`BUDGET`, whatever the numbers are. `--no-budget` records an unlimited budget, and no loop is
charged.

`--target` is `x86_64-unknown-linux-gnu`, `aarch64-unknown-linux-gnu` or `x86_64-pc-windows-msvc`
(the system `colibri` runs on, when it is one of them), and `@when(os == ..)` is decided for it.

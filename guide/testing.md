# Testing

Tests are part of the language. A `test "name" { ... }` block sits next to the code it checks, costs
nothing when the program runs (`colibri run` skips it), and runs with `colibri test`. There is
nothing to install and no framework to learn: a test is a block of statements, and it fails when
something in it panics.

- [Writing a test](#writing-a-test)
- [Assertions](#assertions)
- [What a failure looks like](#what-a-failure-looks-like)
- [Testing errors and panics](#testing-errors-and-panics)
- [Each test starts fresh](#each-test-starts-fresh)
- [Tests in a package](#tests-in-a-package)
- [Choosing tests, and seeing their output](#choosing-tests-and-seeing-their-output)
- [Limits, leaks and profiles](#limits-leaks-and-profiles)
- [Real-time functions: `--realtime`](#real-time-functions---realtime)
- [Time in tests](#time-in-tests)

## Writing a test

A test has a name, which is any string, and a body. It can call everything in its file, whether
the function is `pub` or not, and everything it imports. `colibri test FILE` runs the tests of a
single file (inside a package, as part of the package); `colibri test` with no argument runs the package in the current folder.

```colibri,test
fn clamp(x: int, lo: int, hi: int) -> int {
    if x < lo {
        return lo
    }
    if x > hi {
        return hi
    }
    return x
}

test "a value inside the range is kept" {
    assert_eq(clamp(5, 0, 10), 5)
}

test "a value outside is moved to the nearest end" {
    assert_eq(clamp(-3, 0, 10), 0)
    assert_eq(clamp(42, 0, 10), 10)
}
```

```output
running 2 tests
test sample::a value inside the range is kept ... ok
test sample::a value outside is moved to the nearest end ... ok

2 passed, 0 failed
```

Each line is `test MODULE::NAME ... ok`. The module is the file's name without `.colibri` (here
`sample`, the name the guide's tests give the file), and in a package it is the dotted path of the
file (`text.words_test`). The exit code is 0 when every test passed and 1 when any failed, so
`colibri test` fits a CI step as it is.

## Assertions

There are two, and both are ordinary functions that panic:

- `assert(condition)` and `assert(condition, "message")` fail when the condition is false. The
  message is for the one who reads the failure: say what should have been true.
- `assert_eq(left, right)` fails when the two are not equal, and shows both. It works for
  anything that can be compared with `==`: numbers, strings, lists, maps, structs, enums, tuples,
  optionals and results, so most checks are one line.

```colibri,test
struct Point {
    x: int
    y: int
}

fn parse_point(text: str) -> Point? {
    let (a, b) = text.split_once(",")?
    return some(Point { x: a.len(), y: b.len() })
}

test "compare whole values" {
    assert_eq(parse_point("ab,c"), some(Point { x: 2, y: 1 }))
    assert_eq(parse_point("nothing"), none)
    assert_eq([3, 1, 2].sorted(), [1, 2, 3])
    assert_eq("a-b".split("-"), ["a", "b"])
}

test "a condition with a reason" {
    let xs = [1, 2, 3]
    assert(xs.len() == 3, "the list should have three items")
    assert(!xs.is_empty())
}
```

```output
running 2 tests
test sample::compare whole values ... ok
test sample::a condition with a reason ... ok

2 passed, 0 failed
```

Prefer `assert_eq` to `assert(a == b)`: when it fails you see both values, not just that the
condition was false. Floating point numbers compare exactly, so for a computed `float` compare a
difference: `assert((got - want).abs() < 0.0001)`.

A test is code, so a table of cases is a loop. Put what identifies the case in the message, so a
failure says which row it was:

```colibri,test
fn fizz(n: int) -> str {
    if n % 15 == 0 {
        return "fizzbuzz"
    }
    if n % 3 == 0 {
        return "fizz"
    }
    if n % 5 == 0 {
        return "buzz"
    }
    return "{n}"
}

test "fizzbuzz" {
    let cases = [(1, "1"), (3, "fizz"), (5, "buzz"), (15, "fizzbuzz"), (16, "16")]
    for (n, want) in cases {
        assert(fizz(n) == want, "fizz({n}) gave {fizz(n)}, wanted {want}")
    }
}

test "close enough" {
    let got = 0.1 + 0.2
    assert((got - 0.3).abs() < 0.0001)
}
```

```output
running 2 tests
test sample::fizzbuzz ... ok
test sample::close enough ... ok

2 passed, 0 failed
```

## What a failure looks like

A failing test does not stop the others. After the list, `colibri test` prints each failure with
what the test printed before it failed, the message, and the place, and the run ends with exit
code 1:

```console
$ colibri test t.colibri
running 3 tests
test t::doubling ... ok
test t::doubling is wrong ... FAILED
test t::with message ... FAILED

failures:

---- t::doubling is wrong ----
about to check
panic: assertion failed: `left == right`
  left: 4
 right: 5
  at test "doubling is wrong" (t.colibri:11:5)

---- t::with message ----
panic: one doubled is two
  at test "with message" (t.colibri:15:5)

1 passed, 2 failed
```

A test fails for any panic, not only for an assertion: an index out of range, a division by zero,
a failed `expect`, an overflow. The stack trace under the message names the functions that were
running, as for any panic.

## Testing errors and panics

An error that a function returns is a value, so a test looks at it: `is_err()`, `is_ok()`,
`message()` on the error, or `assert_eq` against `ok(..)`.

A panic is not a value, so a test that wants to see one cannot look at a return value.
`assert_panics(f)` runs the function `f` where a panic stops short of the test itself, and passes
when `f` panics. It returns the message of the panic, so a test can check it. When `f` returns
instead, `assert_panics` fails the test: `assert_panics(f, "why it must panic")` adds your words to
that failure. (It is an ordinary function of the prelude, and a function of your own with the same
name takes its place, like `assert_ne`.)

```colibri,test
import str

fn parse_age(text: str) -> Result[int] {
    let n = str.parse_int(text)?
    if n < 0 {
        return err(error("negative age"))
    }
    return ok(n)
}

fn must_be_positive(n: int) -> int {
    if n <= 0 {
        panic("not positive: {n}")
    }
    return n
}

test "a good age" {
    assert_eq(parse_age("42"), ok(42))
}

test "bad ages are errors" {
    assert(parse_age("x").is_err())
    let negative = parse_age("-1")
    match negative {
        ok(_)  => panic("expected an error")
        err(e) => assert_eq(e.message(), "negative age")
    }
}

test "a function that panics" {
    let message = assert_panics(fn() => must_be_positive(0))
    assert_eq(message, "not positive: 0")
}
```

```output
running 3 tests
test sample::a good age ... ok
test sample::bad ages are errors ... ok
test sample::a function that panics ... ok

3 passed, 0 failed
```

## Each test starts fresh

Every test runs on its own (the tests of a file in the order they are written), with the
module-level variables of the program set to their initial values. A `let mut` at the top of a file
that one test changes is back at its start in the next, so tests cannot depend on each other, and
one test that fails halfway leaves nothing behind for the next.

```colibri,test
let mut counter = 0

fn bump() -> int {
    counter += 1
    return counter
}

test "the first bump is 1" {
    assert_eq(bump(), 1)
    assert_eq(bump(), 2)
}

test "the counter starts over" {
    assert_eq(bump(), 1)
}
```

```output
running 2 tests
test sample::the first bump is 1 ... ok
test sample::the counter starts over ... ok

2 passed, 0 failed
```

What lives outside the program does not start over: a file a test wrote is still there for the
next one, and so is anything a test sent to the network. Give each test its own file name, and
remove what it made.

A test that touches the file system picks a path of its own and cleans up with `defer`, which
runs when the test ends, passed or failed:

```colibri,test
import fs

test "write and read back" {
    let path = "guide-testing-note.txt"
    defer fs.remove(path)
    fs.write(path, "hello").expect("write")
    assert_eq(fs.read(path).expect("read"), "hello")
}
```

```output
running 1 test
test sample::write and read back ... ok

1 passed, 0 failed
```

Coroutines work in a test, and so do `wait` and `Signal`. A `wait` takes real time, so keep the
numbers small:

```colibri,test
fn produce(ch: Channel[int]) {
    for i in 1..=3 {
        ch.send(i)
        wait(0.01)
    }
    ch.close()
}

test "a coroutine feeds a channel" {
    let ch = Channel[int]()
    go produce(ch)
    let got: List[int] = []
    for v in ch {
        got.push(v)
    }
    assert_eq(got, [1, 2, 3])
}
```

```output
running 1 test
test sample::a coroutine feeds a channel ... ok

1 passed, 0 failed
```

## A test with a server

A test that starts a server and then talks to it from the same program has a way to hang forever:
if the client side fails before it stops the server, `serve` never returns. Give every such test a
guard coroutine that stops the server after a generous deadline (a limit nobody should reach, not
a time the test depends on), run the client in a coroutine of its own, and cancel the guard when
`serve` returns. Listen on port `0` so that the system picks a free port, and read it back with
`server.addr()`: a fixed port is taken by the next test run, or by a test that runs beside this one.

```colibri,test
import http
import httpd

fn guard(server: httpd.Server, seconds: float) {
    wait(seconds)
    server.stop(0.0)
}

fn client(base: str, server: httpd.Server, got: List[str]) {
    defer server.stop()
    let reply = http.get("{base}/hello") or |e| {
        got.push("failed: {e.message()}")
        return
    }
    got.push("{reply.status} {reply.body}")
}

test "the server answers a request" {
    let router = httpd.Router()
    router.get("/hello", fn(req) => ok(httpd.text(200, "hi")))
    let server = httpd.listen("127.0.0.1:0").expect("listen")
    let got: List[str] = []
    let group = CoGroup()
    group.go(guard(server, 60.0))
    group.go(client("http://{server.addr()}", server, got))
    server.serve(router.handler()).expect("serve")
    group.cancel()
    assert_eq(got, ["200 hi"])
}
```

```output
running 1 test
test sample::the server answers a request ... ok

1 passed, 0 failed
```

A handler alone needs no server: `httpd.test_request` builds a request and the router is a
function (see the [tutorial](tutorial.md#13-a-small-http-service)).

## Tests in a package

In a package, `colibri test` finds the `test` blocks in every file of the package, in the
file that has the code or in a file of their own (a name like `words_test.colibri` is the
convention), and runs them all. Only the package's own tests run: a dependency's tests are for
its own authors.

A test file is a module like any other, so it imports what it tests.

```toml,pkg=stats,file=colibri.toml
[package]
name = "stats"
```

```colibri,pkg=stats,file=stats/summary.colibri
pub struct Summary {
    pub count: int
    pub total: int
}

pub fn summarize(xs: List[int]) -> Summary {
    return Summary { count: xs.len(), total: xs.fold(0, fn(a, b) => a + b) }
}

pub fn mean(s: Summary) -> float? {
    if s.count == 0 {
        return none
    }
    return some(float(s.total) / float(s.count))
}
```

```colibri,pkg=stats,file=main.colibri
import stats.summary

fn main() {
    let s = summary.summarize([1, 2, 3, 4])
    print(summary.mean(s) or 0.0)
}

test "main sees the package too" {
    assert_eq(summary.summarize([]).count, 0)
}
```

```colibri,test,pkg=stats,file=stats/summary_test.colibri
import stats.summary

test "the summary counts and adds" {
    let s = summary.summarize([2, 4, 6])
    assert_eq(s.count, 3)
    assert_eq(s.total, 12)
}

test "the mean of nothing is none" {
    assert_eq(summary.mean(summary.summarize([])), none)
    assert_eq(summary.mean(summary.summarize([1, 2])), some(1.5))
}
```

```output
running 3 tests
test stats.summary_test::the summary counts and adds ... ok
test stats.summary_test::the mean of nothing is none ... ok
test main::main sees the package too ... ok

3 passed, 0 failed
```

`colibri run` on the same package prints `2.5` and ignores all three tests. The name of a test in
the list is its module and its name, which is what `--filter` matches. The `test` fence on the
sample above is how this guide's own test suite runs a package's tests.

A library package, one with a `lib.colibri` and no `main.colibri`, is tested the same way:
`colibri test` on its folder runs the tests of `lib.colibri` and of every other file in it.

To test one file of a package, give its path: `colibri test stats/report.colibri` finds the
nearest `colibri.toml` above the file and runs the file's tests (and those of the modules it
imports) as part of that package, so `import stats.summary` and the package's dependencies work.
A file with no manifest above it is read as a script, with its own folder as the root.

## Choosing tests, and seeing their output

- `colibri test --filter TEXT` runs the tests whose `module::name` contains the text. The summary
  says how many were left out (`1 passed, 0 failed (4 filtered out)`). A filter that matches
  nothing runs nothing, and that is not a failure.
- What a test prints is kept, and shown only if the test fails, under its name in the
  `failures:` list. `--nocapture` shows it at once, as the tests run, which is what you want when
  a test hangs or you are debugging with `print`.
- A test can use the whole standard library, and `main` is not run.

```console
$ colibri test t.colibri --filter prints --nocapture
running 1 test
hello from a test
test t::prints ... ok

1 passed, 0 failed (5 filtered out)
```

## Limits, leaks and profiles

A test that never ends would hang the run, so each test has a budget of steps (a step is a
statement, a call or a loop iteration). A test that uses it up fails, and the failure says so and
how to change it:

```console
---- t::runs forever ----
error: the instruction budget is exhausted
  at test "runs forever" (t.colibri:24:5)
hint: an endless loop? raise the limit with `--budget <steps>` (0 is unlimited)
```

A built-in that works on a string or a `Bytes` costs one step for each 64 bytes it touches
(a slice costs only the range it copies, not the buffer it is cut from), and one step for each
element of a list, map or set it walks. Printing, comparing, hashing or copying a large value
costs a step for each part of it that it visits. When one large call uses the budget up, the
failure names it (``note: the last call, `slice` of 7100000 bytes, cost 110937 steps``) and the
hint says that it is one large call, not necessarily a loop.

The same flags that `colibri run` has work here: `--leaks` reports the reference cycles that
each test leaked (`--leaks=error` fails the test), and `--profile` and `--profile-rc` make one
profile of all the tests. See [the tools page](tools.md).

## Real-time functions: `--realtime`

A [`@realtime`](builtins.md#realtime-code-for-an-audio-thread) function promises to allocate and
free nothing. `colibri test --realtime` holds it to that in the tests. The tests are the ones you
already have; the flag changes how the calls into `@realtime` functions are run:

```colibri,test
@realtime
fn scale(samples: Buffer[float], gain: float) -> float {
    let mut peak = 0.0
    for i in 0..samples.len() {
        samples[i] = samples[i] * gain
        if samples[i] > peak {
            peak = samples[i]
        }
    }
    return peak
}

test "a gain of two doubles the peak" {
    let block = Buffer[float](4)
    for i in 0..4 {
        block[i] = 0.25 * float(i + 1)
    }
    assert_eq(scale(block, 2.0), 2.0)
}
```

```output
running 1 test
test sample::a gain of two doubles the peak ... ok

1 passed, 0 failed
```

`colibri test --realtime` runs the same test and prints the same thing on standard output (and the
same JSON with `--json`, and the same exit codes). It needs a `colibri` built with the allocation
counter: `cargo build --features rtaudit` (the counter, and the interpreter) or `--features aot`
(the counter, and the compiled code too, see below). The shipped release has neither, because the
counter is a check in every allocation of the process; it says so and exits with 2. What the flag
adds:

- **An allocation counter around each call.** Every call a test makes into a `@realtime` function
  runs with a counter of allocations and frees armed, and a call that allocates or frees anything
  fails the test, with the function's name, the counts and the line of the call in the test:
  ``realtime audit: `scale` allocated 3 times and freed 3 times in this call; a `@realtime`
  function allocates and frees nothing``. The counter is armed around the call and not around the
  test: the test builds its buffers and checks its results with whatever it needs, and only what
  the function does itself is counted. Calls the function makes to other functions are inside the
  window; a call from one `@realtime` function to another is not counted twice. The calls the
  runtime makes for the test are audited the same way: `==` that runs a `@realtime` `eq`, an
  operator of a type parameter, a callback a host function calls, `go f(x)`. A call that panics
  fails the test with its own panic, not an audit message (and so does a test that runs out of its
  `--budget` inside a call). The checker already refuses every form that allocates in a
  `@realtime` function, so this finds what it cannot see: a host function declared `@realtime`
  that allocates, or the interpreter itself.
- **The compiled code, side by side.** A `colibri` built with the `aot` feature (the one
  [`build-rt`](tools.md#building-real-time-code-build-rt) needs) also compiles each `@realtime`
  function the tests call, in the process, with the options `build-rt` uses, and runs every call
  twice: interpreted, and compiled on a copy of the arguments, with the budget the entry records
  (a call that uses it up is a `BUDGET` fault). The two must agree on the result, on every buffer
  argument afterwards and on a fault (the function, the line, the kind of fault and its detail,
  such as the message of a `panic`). A difference fails the test and says what differs, in place
  of the call's own panic if it had one. A buffer given twice (`gain(b, b, 2.0)`) is one buffer in
  both runs. A function the compiler refuses fails the test with the
  message `build-rt` prints (`not compilable: NAME: line N: pc P (op): reason`).
- **What cannot be compared is said, not failed.** Only `int`, `float`, `bool` and `Buffer`
  arguments can be copied for the second run, so a call with an object, a list or a handle, a
  function that reads a module-level value, or one that returns anything but a number or `bool`,
  runs interpreted only. After the summary `colibri` writes one line to standard error for each
  function: ``realtime: `scale` compared with compiled code (3 calls)`` or ``realtime: `process`
  interpreter only: ...`` with the reason. A `colibri` built with `rtaudit` and without `aot` runs the
  interpreter with the counter and writes one line saying that the comparison with compiled code
  is unavailable (and one line for each function that says it was audited for allocations only).

The counting is for the thread that runs the test: work a test hands to another thread is not
counted, and the calls a thread task (`task.run`) makes are not audited. `--realtime` runs the interpreter (there is no native tier in this mode), and cannot be
combined with `--leaks`, `--profile` or `--profile-rc`.

## Time in tests

Thread tasks (`task.run`), coroutines (`go`, `wait`, `Signal`) and channels work in tests. A test that calls `wait(0.5)` waits half a second of real time. Keep waits short, or
design the code to take the time it needs as a parameter.

`colibri test` reads the machine's clock, so a `wait` takes real time whether or not the test holds
host objects (a binding class that owns threads changes nothing). A program that embeds Colibri and
runs its tests on a fake clock (`VmBuilder::clock`) sees the clock jump at once at a `wait`, with one
exception that is on purpose:
while the program waits for external work (a `run_async` call such as `process.run`, the main
fiber's own wait for an operation, or `main` joining a coroutine that waits in the background),
the fake clock stands still and the wait takes real time, so that what the program does at a
given fake time does not depend on how long the work really takes. A coroutine that only listens
for the events of a host object (`Ctx::run_async_background`, or a channel the host feeds) while
`main` waits for something else is not that: it does not keep the clock from jumping.

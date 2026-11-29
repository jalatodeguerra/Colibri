# Colibri for Python and Go programmers

If you write Python or Go, most of Colibri will look familiar, and a few things are different on
purpose. This page puts the three side by side, topic by topic, and says where your habits help and
where they would mislead you. The Colibri samples run (the guide's tests check them); the Python
and Go lines are there for comparison.

Colibri sits between the two. Like Go it is **statically typed** and compiled to something that
catches your mistakes before the program runs, and it has no exceptions. Like Python it is
**comfortable to write**: types are inferred, there are no semicolons, strings interpolate, `for`
walks anything, and a file with statements in it runs as a script. Unlike both it has **no
garbage collector**: memory is reference counted and freed the instant the last reference goes.

- [The shape of a program](#the-shape-of-a-program)
- [Variables and types](#variables-and-types)
- [Functions](#functions)
- [Errors: no exceptions](#errors-no-exceptions)
- [Missing values: no `None`, no `nil`](#missing-values-no-none-no-nil)
- [Structs, classes and no inheritance](#structs-classes-and-no-inheritance)
- [Interfaces](#interfaces)
- [Generics](#generics)
- [Lists, maps and strings](#lists-maps-and-strings)
- [Enums and `match`](#enums-and-match)
- [Memory: reference counting](#memory-reference-counting)
- [Concurrency](#concurrency)
- [Packages and visibility](#packages-and-visibility)
- [Tests and tools](#tests-and-tools)
- [Habits to unlearn](#habits-to-unlearn)

## The shape of a program

A file with `fn main()` is a program, as in Go. A file with no `main` is a script whose statements
run from the top, as in Python.

```python
def main():
    print("hello")

if __name__ == "__main__":
    main()
```

```go
package main

import "fmt"

func main() {
    fmt.Println("hello")
}
```

```colibri
fn main() {
    print("hello")
}
```

```output
hello
```

There is no `package` line, no `if __name__` and no `import "fmt"` for printing: `print` is always
there. Braces and indentation are both required of you, and the formatter, `colibri fmt`, decides
the indentation, as `gofmt` does.

## Variables and types

Types are inferred and written only where they cannot be. `let` binds a name once. `let mut` makes
a variable you can assign to. The compiler warns about a `let mut` that is never assigned, so
`mut` marks the variables that change.

```python
count = 0
count += 1
name: str = "Ana"
```

```go
count := 0
count++
var name string = "Ana"
```

```colibri
fn main() {
    let name = "Ana"
    let mut count = 0
    count += 1
    let ratio: float = 0.5
    print("{name} {count} {ratio}")
}
```

```output
Ana 1 0.5
```

The numbers are `int` and `float` (both 64-bit) and the sized ones (`i8` to `u64`, `f32`). They
never convert silently, as in Go, and you write the conversion as a call: `float(n)`, `int(x)`.
Integer division **truncates** like Go's and unlike Python's `//`, `%` takes the sign of the left
side like Go's, and overflow **panics** instead of wrapping (Go) or growing (Python).

```colibri
fn main() {
    print(7 / 2)
    print(-7 / 2)
    print(-7 % 3)
    print(float(7) / 2.0)
    print(int.MAX.checked_add(1))
}
```

```output
3
-3
-1
3.5
none
```

There is no `++`, no ternary `?:`, and a condition must be a `bool`: `if xs {` for a non-empty list
is an error, so write `if !xs.is_empty() {`. `if` is an expression, which covers the ternary:

```colibri
fn main() {
    let n = 7
    let kind = if n % 2 == 0 { "even" } else { "odd" }
    print(kind)
}
```

```output
odd
```

## Functions

Parameter and result types are written, as in Go. Parameters can have defaults and arguments can
be named, as in Python. A function that returns several things returns a tuple, which you take
apart with a pattern, where Go returns several values.

```python
def area(w, h=1):
    return w * h

print(area(3, h=4))
```

```go
func divmod(a, b int) (int, int) {
    return a / b, a % b
}

func main() {
    q, r := divmod(17, 5)
    fmt.Println(q, r)
}
```

```colibri
fn area(w: int, h: int = 1) -> int => w * h

fn divmod(a: int, b: int) -> (int, int) => (a / b, a % b)

fn main() {
    print(area(3, h: 4))
    let (q, r) = divmod(17, 5)
    print("{q} {r}")
}
```

```output
12
3 2
```

`=>` makes the body one expression, and a `{ }` body uses `return`. Closures are `fn(x) => x * 2`.
A parameter cannot be assigned to; write `mut` before it (`fn f(mut n: int)`) to get a local copy
you may change. The caller's variable never changes. A list, map, set or class object is a
reference, so `xs.push(1)` inside the function still reaches the caller's list, as in both
languages.

## Errors: no exceptions

This is the biggest change from Python, and the biggest relief from Go. There is no `raise` and no
`try`/`except`, and no `if err != nil` after every call. A function that can fail returns
`Result[T]`, which is `ok(value)` or `err(error)`. The `?` after a call returns the error from the
current function if there is one, and gives you the value if not.

```python
def load_age(text):
    try:
        n = int(text)
    except ValueError as e:
        raise ValueError(f"bad age {text!r}") from e
    if n < 0:
        raise ValueError("negative age")
    return n
```

```go
func loadAge(text string) (int, error) {
    n, err := strconv.Atoi(text)
    if err != nil {
        return 0, fmt.Errorf("bad age %q: %w", text, err)
    }
    if n < 0 {
        return 0, errors.New("negative age")
    }
    return n, nil
}
```

```colibri
import str

fn load_age(text: str) -> Result[int] {
    let n = str.parse_int(text).context("bad age {text}")?
    if n < 0 {
        return err(error("negative age"))
    }
    return ok(n)
}

fn main() {
    print(load_age("42"))
    print(load_age("-1"))
    print(load_age("x") or 0)
}
```

```output
ok(42)
err(negative age)
0
```

`.context("...")` adds a message in front, as `%w` does in Go. `or` gives a fallback, or a block
that returns or continues: `let n = load_age(s) or { return }`. There is one error type, `Error`,
which keeps the original value so a caller can ask what it was (`e.is[fs.Error]()`), and a
`match` on `ok(v)` and `err(e)` takes a result apart. The compiler warns when you drop a `Result`
without looking at it, which is the check that `errcheck` does for Go.

A **panic** is for bugs: an index out of range, a division by zero, a failed `expect`. It prints a
stack trace and exits with code 101, running every `defer` on its way out, as in Go. It is not
caught with `try`; it ends the program, a test or a task. Anything you want a caller to handle is a
`Result`.

`defer` is like Go's, with one difference: it runs a statement when the enclosing **block** ends (not
the function), on `return`, on `?` and on a panic, last in first out. A `defer` in a loop body runs
on every trip. It is also what you use where Python has `finally` or `with`.

```colibri
fn main() {
    defer print("closing")
    print("working")
}
```

```output
working
closing
```

## Missing values: no `None`, no `nil`

There is no null. A value that may be absent has the type `T?`, which is `some(x)` or `none`, and
the compiler makes you look before you use it. This replaces `None` checks in Python and `nil`
pointers and `(value, ok)` pairs in Go.

```python
user = users.get("ana")
name = user.name if user else "nobody"
```

```go
user, ok := users["ana"]
name := "nobody"
if ok {
    name = user.Name
}
```

`?` on an optional returns `none` from the function that contains it, so that function returns an
optional too (the same `?` works on a `Result` in a function that returns a `Result`):

```colibri
fn first_double(xs: List[int]) -> int? {
    let first = xs.first()?
    return some(first * 2)
}

fn main() {
    let ages = {"ana": 31}
    print(ages.get("ana"))
    print(ages.get("bo") or 0)
    if let some(age) = ages.get("ana") {
        print("ana is {age}")
    }
    print(first_double([4, 5]))
    print(first_double([]))
}
```

```output
some(31)
0
ana is 31
some(8)
none
```

`m[k]` on a map **panics** when the key is missing, as Python's `KeyError` does. Go's zero value
for a missing key does not exist here; use `get` (an optional) or `get_or(k, default)`.

## Structs, classes and no inheritance

Colibri has two kinds of record, and the choice is the one Go makes with `T` versus `*T`.

- A **`struct`** is a value. Assigning, passing and returning copy it, like a Go struct.
- A **`class`** is an object with identity. Assigning shares it, like a Python object or a Go
  pointer, and it is freed when the last reference goes.

Methods go in `impl` blocks, apart from the data, as in Go. `self` reads; `mut self` changes a
struct in place. There is no inheritance and no method resolution order: you compose, with a field
that holds another type, and share behaviour with an [interface](#interfaces).

```python
class Counter:
    def __init__(self):
        self.n = 0

    def bump(self):
        self.n += 1

a = Counter()
b = a          # same object
b.bump()
print(a.n)     # 1
```

```go
type Counter struct{ n int }

func (c *Counter) Bump() { c.n++ }

a := Counter{}
b := a         // a copy
b.Bump()
fmt.Println(a.n) // 0
```

```colibri
struct Point {
    x: int
    y: int
}

impl Point {
    fn moved(self, dx: int) -> Point => Point { x: self.x + dx, y: self.y }
}

class Counter {
    n: int = 0
}

impl Counter {
    fn bump(self) {
        self.n += 1
    }
}

fn main() {
    let p = Point { x: 1, y: 2 }
    let q = p.moved(10)
    print("{p} {q}")

    let a = Counter {}
    let b = a
    b.bump()
    print(a.n)
}
```

```output
Point { x: 1, y: 2 } Point { x: 11, y: 2 }
1
```

A struct built with a literal needs every field that has no default, so there are no "zero
values" to forget to set, and nothing is `None` unless its type says `?`. Equality, hashing, printing,
ordering and `clone()` come from the fields without any code (`__eq__`, `__repr__`, `==` on Go
structs): print a struct and you see its fields, compare two and they compare field by field.
A class compares by identity unless you implement `Eq`.

## Interfaces

An interface lists methods, like a Go interface or a Python `Protocol`. The difference from Go is
that a type **says** it implements one, with `impl Interface for Type`: matching methods are not
enough. The difference from Python is that the check happens before the program runs.

```go
type Shape interface {
    Area() float64
}

type Square struct{ side float64 }

func (s Square) Area() float64 { return s.side * s.side } // that is all Go needs
```

```colibri
interface Shape {
    fn area(self) -> float
    fn name(self) -> str => "shape"
}

struct Square {
    side: float
}

struct Circle {
    r: float
}

impl Shape for Square {
    fn area(self) -> float => self.side * self.side
    fn name(self) -> str => "square"
}

impl Shape for Circle {
    fn area(self) -> float => 3.0 * self.r * self.r
}

fn describe(s: Shape) {
    print("{s.name()} with area {s.area()}")
}

fn main() {
    let shapes: List[Shape] = [Square { side: 2.0 }, Circle { r: 1.0 }]
    for s in shapes {
        describe(s)
    }
}
```

```output
square with area 4.0
shape with area 3.0
```

An interface can give a default for a method (`name` above), which Go interfaces cannot. Used as
a type (`List[Shape]`) it dispatches at run time; used as a bound (`T: Shape`) it is checked at
compile time. You may implement your own interface for any type, and a built-in one (`Show`,
`Eq`, `Ord`, `Hash`, `Drop`) for your own types. The operators are interfaces too: `impl Add for
Money` is `__add__`.

## Generics

Square brackets, bounds after a colon, and the arguments are inferred at the call. Functions,
structs, classes, enums and interfaces can all be generic.

```go
func Largest[T cmp.Ordered](xs []T) (T, bool) {
    var zero T
    if len(xs) == 0 {
        return zero, false
    }
    best := xs[0]
    for _, x := range xs {
        if x > best {
            best = x
        }
    }
    return best, true
}
```

```colibri
fn largest[T: Ord](items: List[T]) -> T? {
    let mut best = items.first()?
    for x in items {
        if x > best {
            best = x
        }
    }
    return some(best)
}

struct Pair[A, B] {
    first: A
    second: B
}

fn main() {
    print(largest([3, 9, 4]))
    print(largest(["pear", "apple"]))
    print(Pair { first: 1, second: "a" })
}
```

```output
some(9)
some("pear")
Pair { first: 1, second: "a" }
```

There is no variance: a `List[Square]` is not a `List[Shape]`. There are no type annotations that
are ignored at run time, as in Python's `typing`; a type is checked or it is an error.

## Lists, maps and strings

`List[T]`, `Map[K, V]` and `Set[T]` are built in, are references (assigning shares them, as in
Python), and compare by contents with `==`. A `Map` and a `Set` remember the order things were
inserted, as a Python `dict` does and a Go `map` does not. There are no comprehensions: `map`,
`filter` and `fold` take closures, and a `for` loop builds what you need.

```python
squares = [x * x for x in range(5) if x % 2 == 0]
counts = {}
for w in words:
    counts[w] = counts.get(w, 0) + 1
```

```go
counts := map[string]int{}
for _, w := range words {
    counts[w]++
}
```

```colibri
fn main() {
    let squares = (0..5).to_list().filter(fn(x) => x % 2 == 0).map(fn(x) => x * x)
    print(squares)

    let words = ["b", "a", "b", "c", "b"]
    let counts = Map[str, int]()
    for w in words {
        counts[w] = counts.get_or(w, 0) + 1
    }
    for (w, n) in counts {
        print("{w}: {n}")
    }

    let xs = [10, 20, 30, 40]
    print(xs[1..3])
    for (i, x) in xs.enumerate() {
        print("{i} {x}")
    }
}
```

```output
[0, 4, 16]
b: 3
a: 1
c: 1
[20, 30]
0 10
1 20
2 30
3 40
```

A `str` is immutable UTF-8, like a Go string and unlike a Python one: `len()` and slices count
**bytes**, so `"héllo".len()` is 6. `{expr}` inside a string is an
interpolation, like an f-string, with a format after `:` (`{price:.2}`, `{n:>6}`, `{255:x}`). You
cannot index a string by number: slice by byte range, or iterate `chars()`. Slices of lists use a
range, `xs[1..3]`, and do not copy the way a Go slice shares its array: the result is a new list.

## Enums and `match`

An enum is a tagged union whose cases carry data, which Python reaches with dataclasses and
`match`, and Go with an `iota` constant and a struct that has a field for every case. `match`
must cover every case, so adding a case to an enum later makes every `match` that missed it a
compile error, which is the point.

```colibri
enum Event {
    Click(x: int, y: int)
    Key(code: str)
    Quit
}

fn describe(e: Event) -> str {
    return match e {
        Click(x, y) if x < 0 => "off screen"
        Click(x, y)          => "click at {x},{y}"
        Key(code)            => "key {code}"
        Quit                 => "quit"
    }
}

fn main() {
    print(describe(.Click(x: 3, y: 4)))
    print(describe(.Click(x: -1, y: 0)))
    print(describe(.Key(code: "a")))
    print(describe(.Quit))
}
```

```output
click at 3,4
off screen
key a
quit
```

`match` is an expression, patterns take apart tuples, structs and enums, and an arm can have an `if`
guard. `Option` and `Result` are enums, and `some`/`none` and `ok`/`err` are their cases, so
everything above about missing values and errors is `match` underneath.

## Memory: reference counting

Python also counts references, but adds a collector for cycles. Go has a tracing collector. Colibri
has only the counting: a value is freed **the moment** the last reference goes, in a fixed order
(locals in reverse order at the end of their scope), with no pauses and no finalizer that runs at
some later time. That makes `Drop` reliable, which is the thing `__del__` and Go finalizers are not:
a class that implements `Drop` can release a file, a socket or a lock, and it runs when the object
dies.

```colibri
class Connection {
    name: str
}

impl Drop for Connection {
    fn drop(self) {
        print("closing {self.name}")
    }
}

fn main() {
    let a = Connection { name: "a" }
    {
        let b = Connection { name: "b" }
        print("using {b.name}")
    }
    print("using {a.name}")
}
```

```output
using b
closing b
using a
closing a
```

The price is that a **cycle is never freed**, because nothing collects it: two objects that point at
each other keep each other alive for ever. Make the link that points back a `weak` field, which
reads as an optional and does not keep its target alive. `colibri run --leaks` reports the cycles
that were never freed when the program ends, with where they were made (see
[the tools](tools.md#the-leak-detector)). A parent that holds its children in a list, and children
that point back with `weak`, is the usual shape.

```colibri
class Node {
    name: str
    parent: weak Node
    children: List[Node] = []
}

fn main() {
    let root = Node { name: "root" }
    let kid = Node { name: "kid", parent: root }
    root.children.push(kid)
    if let some(p) = kid.parent {
        print("{kid.name}'s parent is {p.name}")
    }
}
```

```output
kid's parent is root
```

There is no `new` and no `free`, and no ownership or borrowing to think about: a struct is copied
when you pass it, an object or collection is shared, and `.clone()` makes a deep copy.

## Concurrency

Here Colibri borrows from Go and changes one thing. `go f()` starts a coroutine and `Channel[T]`
carries values between them, as goroutines and channels do. But a coroutine is not a thread:
**coroutines all run on one thread, one at a time**, and switch only where they wait. That
means they share objects without a data race or a lock, and a function never needs to be marked
`async`: any function can `wait`.

```python
async def fetch(name, secs):
    await asyncio.sleep(secs)
    return f"{name} done"

async def main():
    a, b = await asyncio.gather(fetch("slow", 0.2), fetch("fast", 0.1))
```

```go
ch := make(chan string)
go func() { time.Sleep(100 * time.Millisecond); ch <- "fast done" }()
fmt.Println(<-ch)
```

```colibri
fn fetch(name: str, secs: float) -> str {
    wait(secs)
    return "{name} done"
}

fn main() {
    let slow = go fetch("slow", 0.2)
    let fast = go fetch("fast", 0.1)
    print(fast.join())
    print(slow.join())

    let ch = Channel[str]()
    go fn() {
        wait(0.01)
        ch.send("from a coroutine")
    }()
    print(ch.recv() or "closed")
}
```

```output
fast done
slow done
from a coroutine
```

Go's `select` is a function here: `task.select([a, b], timeout: 1.0)` waits for the first of
several channels (all of one element type) and gives `some((index, value))`, or `none` when the
time is up; `timeout: 0` is Go's `default` case. A `select` with send cases has no counterpart:
`ch.try_send(v)` is the send that does not wait.

For real parallelism, which in Python means `multiprocessing` and in Go just more goroutines,
Colibri has **thread tasks**: `task.run(f)` runs a closure on a worker thread, one per core. The
difference from both languages is that a task gets **copies**: what the closure captures is copied
to it and the result is copied back, so no two threads ever hold the same object. There are no
data races to find, no locks to forget and no GIL; the price is that a write to a captured
variable would be lost, so the compiler refuses it.

```colibri
fn sum_to(n: int) -> int {
    let mut total = 0
    for i in 1..=n {
        total += i
    }
    return total
}

fn main() -> Result[()] {
    let a = task.run(fn() => sum_to(1000))
    let b = task.run(fn() => sum_to(2000))
    print("{a.join()?} {b.join()?}")
    return ok(())
}
```

```output
500500 2001000
```

To share data on purpose, use `Shared(x)` for a big table that tasks only read, and `Mutex(x)` for
a value that tasks change one at a time. The page on [coroutines and tasks](tasks.md) has the
rest, including the worker-pool pattern with channels.

## Packages and visibility

A folder with a `colibri.toml` is a package, as a folder with a `go.mod` is a module. A file is a
module, and `import store.cart` reads `store/cart.colibri`; there is no `__init__.py`. Dependencies
come from a path or a git repository and are pinned by commit in `colibri.lock`, which you commit
(as you do `go.sum`); there is no registry. Visibility is `pub`, where Go uses a capital letter and
Python a leading underscore by habit, and a **folder** is the unit that shares names without
`pub`. The [packages page](packages.md) has the details.

## Tests and tools

| Python | Go | Colibri |
|--------|----|---------|
| `pytest`, `unittest` | `go test` | `colibri test`, with `test "name" { ... }` blocks next to the code |
| `assert x == y` | `if got != want { t.Errorf(...) }` | `assert_eq(x, y)` shows both sides |
| `black`, `ruff format` | `gofmt` | `colibri fmt` (one style, no options) |
| `mypy`, `pyright` | the compiler, `go vet` | `colibri check` (and `run`, `test` check first) |
| `python script.py` | `go run .` | `colibri run script.colibri` for a file, `colibri run` for a package |
| `pip install`, `venv` | `go get`, `go mod tidy` | dependencies in `colibri.toml`, `colibri update` |
| `PyInstaller`, `zipapp` | `go build` | `colibri build` writes one executable |
| `cProfile`, `py-spy` | `pprof` | `colibri run --profile` writes a flame graph |
| `pdb`, `debugpy` | `dlv` | `colibri debug`, from an editor |
| the REPL | the playground | `colibri repl` |

See [testing](testing.md) and [the tools](tools.md).

## Habits to unlearn

From Python:

- A condition must be a `bool`. Empty lists, zero and empty strings are not false.
- `m[k]` panics on a missing key; `m.get(k)` is the `dict.get` that returns an optional.
- There are no comprehensions, no `*args` and no decorators; there are closures, default and named
  arguments, and `@` attributes such as `@when`, `@deprecated` and `@rename` that the compiler knows.
- A name has one type for life. `let x = 1` then `x = "a"` does not compile.
- A string cannot be indexed by number. `"héllo"[1]` would be a byte, not a letter, so you ask for
  `chars()` or slice by byte range.
- `len()` and slices of a `str` count bytes, not characters: `"héllo".len()` is 6.
- Integers do not grow: an `int` is 64 bits, and arithmetic that overflows panics. There is no big
  integer in the language.

From Go:

- Errors are values of one type, `Error`, in a `Result`, and `?` replaces the `if err != nil`
  ladder. Nothing is returned alongside `nil`.
- There are no zero values: every field of a struct literal is given or has a default, and an
  absent value is an optional.
- Interfaces are implemented on purpose, with `impl ... for`.
- `defer` runs at the end of its block, not of the function, so one in a loop body runs on every trip.
- A `Map` keeps insertion order, and ranging over it is deterministic.
- `select` is `task.select(list_of_channels, timeout: seconds)`, receive only, on channels of one
  type; the index in the result says which channel it was.
- `go f()` is cheap and does not run in parallel with the code that started it. Use `task.run` for
  that, and know that it copies.
- Slices are lists: `xs[1..3]` is a new list and `append` is `push`, which changes the list you
  have in place.
- There is no `nil` map or slice to trip over, no pointer arithmetic outside `unsafe` and no `&`/`*`: structs are
  values and classes are references.

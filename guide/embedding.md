# Embedding Colibri in a Rust program

The `colibri-runtime` crate runs Colibri scripts inside a Rust program: the program loads a script,
calls its functions with typed arguments, and gives it Rust functions and types to call in turn. A
game that scripts its levels, a tool whose users write rules, a job runner whose logic changes
without a rebuild: all of them are a Rust host and a Colibri script.

The Rust samples on this page are compiled and run by the project's tests, like the Colibri
samples elsewhere in the guide. The complete reference is the crate's documentation (`cargo doc -p
colibri-runtime --open`), and [`examples/host_jobs`](../examples/host_jobs/README.md) is a larger
program built the way this page describes.

- [Load a script and call it](#load-a-script-and-call-it)
- [Give the script Rust functions](#give-the-script-rust-functions)
- [Host state](#host-state)
- [Lend a buffer to the script](#lend-a-buffer-to-the-script)
- [Exporting Rust types](#exporting-rust-types)
- [Rust functions for `@realtime` code](#rust-functions-for-realtime-code)
- [Callbacks](#callbacks)
- [Errors and panics](#errors-and-panics)
- [Capabilities](#capabilities)
- [Budgets and the memory limit](#budgets-and-the-memory-limit)
- [Cancelling a run](#cancelling-a-run)
- [Coroutines and `tick`](#coroutines-and-tick)
- [The standard library](#the-standard-library)
- [Thread tasks in an embedded program](#thread-tasks-in-an-embedded-program)
- [Running untrusted scripts](#running-untrusted-scripts)
- [Interface files](#interface-files)
- [Running a script's tests from the host](#running-a-scripts-tests-from-the-host)
- [A library that carries its program](#a-library-that-carries-its-program)

The samples start with this line, which renames the crate to the shorter name the macros and the
documentation use:

```rust
use colibri_runtime as colibri;

fn main() {
    let _vm = colibri::Vm::builder().build();
}
```

## Load a script and call it

A `Vm` runs one program. `Vm::builder()` sets it up, `load_source` (or `load_file`, or
`load_package` for a folder with a `colibri.toml`) reads and checks the program, and `get_fn` gives a
typed handle to one of its functions. The Rust types are the signature of the Colibri function, and
`get_fn` checks that they match when the handle is made, not when it is called.

```rust
use colibri_runtime as colibri;

fn main() -> Result<(), colibri::Error> {
    let mut vm = colibri::Vm::builder().build();
    vm.load_source(
        "rules.colibri",
        r#"
fn add(a: int, b: int) -> int => a + b

fn describe(name: str, tags: List[str]) -> str {
    return "{name}: {tags.len()} tags"
}

fn first_even(xs: List[int]) -> int? {
    for x in xs {
        if x % 2 == 0 {
            return some(x)
        }
    }
    return none
}
"#,
    )?;

    let add = vm.get_fn::<(i64, i64), i64>("add")?;
    assert_eq!(add.call(&mut vm, (40, 2))?, 42);

    let describe = vm.get_fn::<(&str, Vec<String>), String>("describe")?;
    let tags = vec!["a".to_string(), "b".to_string()];
    assert_eq!(describe.call(&mut vm, ("job", tags))?, "job: 2 tags");

    let first_even = vm.get_fn::<(Vec<i64>,), Option<i64>>("first_even")?;
    assert_eq!(first_even.call(&mut vm, (vec![3, 5, 8],))?, Some(8));
    assert_eq!(first_even.call(&mut vm, (vec![3, 5],))?, None);

    // A signature that does not match is an error when the handle is made.
    assert!(vm.get_fn::<(i64,), i64>("add").is_err());
    Ok(())
}
```

Arguments go in a tuple (a one-argument call is `(x,)`). The types that cross are the integers
and floats, `bool`, `String` and `&str`, `Vec<T>`, `Option<T>`, `Result<T, E>` for a Colibri
`Result[T]`, tuples of up to 8 values, `colibri::Bytes`, host handles and value types (below), and `colibri::Callback`.

A call allocates nothing for its arguments once the `Vm` has run a few: the entry call (`Fn::call`,
`Callback::call`), a script's call of a host function (`math.sqrt`), and a method call on a host
class reuse their buffers, as does a `Handle<T>` argument. A host that calls into a script from a
real-time thread (audio, a game loop) can pass numbers, `bool`s and handles and measure no
allocation. Strings, `Vec`s and the other heap values still allocate where a copy is made, and
so does the native tier (`VmBuilder::native`) when it compiles code that has become hot.
Inside the script, a passing `assert` or `assert_eq`, `compare`, an `int(x)` of a float that fits,
`ptr` reads and writes of numbers, a unit variant of an enum (`Color.Red`), the `none` of a failed
`checked_add` (and the other `checked_*`), a `for mut` loop over a list of numbers and the math
functions (`math.sin(x)`, `x.sin()`, `math.pow(x, y)`: operations of the VM, not host calls) also
allocate nothing once they have run a few times. A `checked_*` that succeeds still allocates its
`some(n)`, and a `for mut` over a list of structs still allocates.

What the script prints goes to the process's standard output unless the builder is given somewhere
else to write. `colibri::SharedBuffer` collects it, which is how a test checks it:

```rust
use colibri_runtime as colibri;

fn main() -> Result<(), colibri::Error> {
    let out = colibri::SharedBuffer::new();
    let mut vm = colibri::Vm::builder().stdout(Box::new(out.clone())).build();
    vm.load_source("hello.colibri", "fn main() {\n    print(\"hello from a script\")\n}\n")?;
    vm.run_main()?;
    assert_eq!(out.contents(), "hello from a script\n");
    Ok(())
}
```

`load_source` also runs the top-level statements of a script. `run_main` calls `fn main()` if the
program has one.

## Give the script Rust functions

`register_fn` makes a Rust closure callable from the script, with the name you give it. Register
before loading: a registration after a load is an error. The closure's parameter and result types
become the Colibri signature, and a `Result<T, E>` result, with any `E` that can be displayed,
becomes a Colibri `Result[T]` whose error carries the text. A Rust panic inside the closure becomes
a Colibri panic, and the `Vm` stays usable.

```rust
use colibri_runtime as colibri;

fn main() -> Result<(), colibri::Error> {
    let out = colibri::SharedBuffer::new();
    let mut vm = colibri::Vm::builder().stdout(Box::new(out.clone())).build();
    vm.register_fn("double", |x: i64| x * 2)?;
    vm.register_fn("checked_sqrt", |x: f64| -> Result<f64, String> {
        if x < 0.0 {
            Err(format!("cannot take the root of {x}"))
        } else {
            Ok(x.sqrt())
        }
    })?;
    vm.load_source(
        "main.colibri",
        r#"
fn main() {
    print(double(21))
    print(checked_sqrt(9.0) or -1.0)
    print(checked_sqrt(-1.0) or -1.0)
}
"#,
    )?;
    vm.run_main()?;
    assert_eq!(out.contents(), "42\n3.0\n-1.0\n");
    Ok(())
}
```

A closure has no parameter names, so its parameters are `a`, `b`, `c` in the interface and a call
with named arguments is refused. `register_fn_named` gives them real names. Registered functions
are in scope with no `import`. Related functions can be grouped in a named module with
`vm.module("physics")`, which the script uses with `import physics`.

## Host state

Rust state that scripts reach through your functions lives in the `Vm`. `insert_state` stores one
value of each type, a closure that takes `&mut colibri::Ctx` as its first parameter reaches it, and
`state_mut` reads it back between calls:

```rust
use colibri_runtime as colibri;

struct Score(i64);

fn main() -> Result<(), colibri::Error> {
    let out = colibri::SharedBuffer::new();
    let mut vm = colibri::Vm::builder().stdout(Box::new(out.clone())).build();
    vm.insert_state(Score(0));
    vm.register_fn("add_points", |cx: &mut colibri::Ctx, n: i64| {
        let score = cx.state_mut::<Score>().expect("the score was inserted");
        score.0 += n;
        score.0
    })?;
    vm.load_source(
        "game.colibri",
        "fn main() {\n    add_points(3)\n    print(add_points(4))\n}\n",
    )?;
    vm.run_main()?;
    assert_eq!(out.contents(), "7\n");
    assert_eq!(vm.state_mut::<Score>().map(|s| s.0), Some(7));
    Ok(())
}
```

## Share numbers with a script

A level meter, a counter or the parameter values of a plug-in are numbers that the script and the
host (or its audio thread) read and write at the same time. `colibri::Atomic<T>` (for `T` equal to
`bool`, `i64` or `f64`) and `colibri::ParamValues` are the host's side of the script's
`Atomic[T]` and `ParamValues` ([builtins](builtins.md#atomict-and-paramvalues)): each is an
`Arc` of one atomic cell (or table), so the value the host passes in is the same cell the script
holds, and what either stores the other loads, with acquire and release ordering and no lock.
They are `Send + Sync`, unlike the script's own handle: make them anywhere, hand a clone to
another thread, and pass another to the `Vm`. A function that returns one gives the host the
`Arc` of the script's cell.

```rust
use colibri_runtime as colibri;
use colibri::{Atomic, ParamValues};

fn main() -> Result<(), colibri::Error> {
    let mut vm = colibri::Vm::builder().build();
    vm.load_source(
        "meter.colibri",
        "fn bump(level: Atomic[float], p: ParamValues) {\n    level.store(level.load() + 0.5)\n    p.set(2, 1.5)\n}\n",
    )?;
    let bump = vm.get_fn::<(Atomic<f64>, ParamValues), ()>("bump")?;
    let level = Atomic::<f64>::new(0.0);
    let params = ParamValues::new(4);
    bump.call(&mut vm, (level.clone(), params.clone()))?;
    assert_eq!(level.load(), 0.5);
    assert_eq!(params.get(2), Some(1.5));
    Ok(())
}
```

The Rust type in the signature given to `get_fn` says which cell the parameter is: `Atomic<f64>`
for an `Atomic[float]`, `Atomic<i64>` for an `Atomic[int]`, `Atomic<bool>` for an `Atomic[bool]`.
`Atomic::cell()` and `ParamValues::array()` give the `Arc` of the payload (`colibri_core::sync`),
which an audio thread can load from and store to directly.

A `Ring[T]` (a bounded queue for one producer and one consumer, see [builtins](builtins.md#ringt))
is shared the same way with `colibri::Ring<T>`, for `T` equal to `bool`, `i64` or `f64`: make it
with `Ring::new(capacity)` (a power of two), hand a clone to the other thread and pass another to
the `Vm`. The host's `try_push` and `try_pop` answer `Ok(false)` or `Ok(None)` when the ring is
full or empty, and `Err(RingBusy)` if another thread is inside the same end at that moment.
A ring of records (a class) is made and used by the script; the host side is for rings of
numbers and bools.

```rust
use colibri_runtime as colibri;
use colibri::Ring;

fn main() -> Result<(), colibri::Error> {
    let mut vm = colibri::Vm::builder().build();
    vm.load_source(
        "emit.colibri",
        "fn emit(q: Ring[int]) -> bool {\n    return q.try_push_from(42)\n}\n",
    )?;
    let emit = vm.get_fn::<(Ring<i64>,), bool>("emit")?;
    let events = Ring::<i64>::new(8).expect("a power of two");
    assert!(emit.call(&mut vm, (events.clone(),))?);
    assert_eq!(events.try_pop(), Ok(Some(42)));
    assert_eq!(events.try_pop(), Ok(None));
    Ok(())
}
```

## Hand a buffer to a plug-in

A `BufferSlot[T]` (see [builtins](builtins.md#bufferslott)) swaps a whole buffer between the
main thread and an audio thread without a lock, and the audio side never allocates or frees.
`colibri::BufferSlot<T>` is the host's handle of one, for `T` equal to `f32`, `f64`, `i32`, `i64`
or `u8`; pass it to a script for a `BufferSlot[T]` parameter and the script's slot is the same
slot.

- The main side calls `publish(&[T])` (a copy of the data becomes the newest buffer) and
  `collect()` (frees the buffers the audio side gave back). The slot keeps up to four
  given-back buffers; when they are all waiting, `publish` collects them itself before it
  hands the new one over. Call `collect()` from a timer as well, so memory comes back even
  when nothing is published.
- The audio side calls `latch()` once per block, before it runs the block's code (a script's
  `@realtime` code only reads the slot): it takes the newest published buffer, if any, and
  `swapped()` says whether it did. `current()` copies the current buffer into a `Vec`; a real
  audio thread reads it in place with `SlotBuf::current_raw` instead (`colibri::BufferSlot::slot`
  gives the `Arc<SlotBuf>`, in `colibri_core::sync`) and never allocates.
- Each side is checked: a second thread entering the same side at the same moment gets
  `Err(colibri::SlotBusy)` instead of racing.

```rust
use colibri_runtime as colibri;
use colibri::BufferSlot;

fn main() -> Result<(), colibri::Error> {
    let mut vm = colibri::Vm::builder().build();
    vm.load_source(
        "table.colibri",
        "fn table(s: BufferSlot[float], n: int) {\n    let b = Buffer[float](n)\n    for i in 0..n {\n        b[i] = float(i) * 0.5\n    }\n    s.publish(b)\n}\n",
    )?;
    let table = vm.get_fn::<(BufferSlot<f64>, i64), ()>("table")?;
    let wave = BufferSlot::<f64>::new();
    table.call(&mut vm, (wave.clone(), 3))?;
    // The audio thread's block: latch, then read.
    assert_eq!(wave.latch(), Ok(true));
    assert_eq!(wave.current(), Ok(vec![0.0, 0.5, 1.0]));
    assert_eq!(wave.latch(), Ok(false));
    Ok(())
}
```

## Lend a buffer to the script

Numbers that a script processes in bulk (audio samples, for example) live in a `Buffer[T]`, and a
function that reads or writes them takes a `Slice[T]` or a `SliceMut[T]` (see
[`Slice[T]` and `SliceMut[T]`](builtins.md#slicet-and-slicemutt)). `colibri::NumBuffer<T>` is the
host's side of that memory, for `T` equal to `f32`, `f64`, `i32`, `i64` or `u8`: make it, fill it
and read it back from Rust. Pass `buffer.slice()` for a `Slice[T]` parameter, `buffer.slice_mut()`
for a `SliceMut[T]`, and `&buffer` for a `Buffer[T]`, which the script may keep. The Rust
signature given to `get_fn` must say which one, as it must say `i64` for an `int`:

```rust
use colibri_runtime as colibri;
use colibri::{NumBuffer, Slice, SliceMut};

fn main() -> Result<(), colibri::Error> {
    let mut vm = colibri::Vm::builder().build();
    vm.load_source(
        "gain.colibri",
        "fn gain(inp: Slice[f32], out: SliceMut[f32], g: float) {\n    for i in 0..out.len() {\n        let x: float = inp[i]\n        out[i] = f32(x * g)\n    }\n}\n",
    )?;
    let gain = vm.get_fn::<(Slice<f32>, SliceMut<f32>, f64), ()>("gain")?;
    let input = NumBuffer::<f32>::from_slice(&[1.0, 2.0, 3.0, 4.0]).expect("small");
    let output = NumBuffer::<f32>::new(4).expect("small");
    gain.call(&mut vm, (input.slice(), output.slice_mut(), 0.5))?;
    assert_eq!(output.to_vec(), [0.5, 1.0, 1.5, 2.0]);
    Ok(())
}
```

Nothing here is `unsafe`: the memory is reference counted, so a `Buffer[T]` the script kept is
still valid when the host drops its `NumBuffer`. A script cannot keep a `Slice` or a `SliceMut`
at all, so the call is the whole of its use. An index out of range in the script is a panic and
comes back as an `Err`, not as memory corruption.

A host function or a host class method may also return `buffer.slice()` or
`buffer.slice_mut()`: the script sees a function that returns a `Slice[T]` or a `SliceMut[T]`
(`vm.register_fn("input", move || input.slice())` with the buffer in an `Rc`), and keeps the
result in a local for the call it is in, as it does a parameter. Only the host can declare such a
function; a script function cannot return a slice. A buffer the script made part of a `const`
is frozen: `set` gives `false` and `copy_from_slice` an `Err(BufferError::Frozen)`, and
`is_frozen()` says so.

## Exporting Rust types

`#[colibri::export]` makes a Rust type a Colibri type.

- On a struct with `pub` fields, `#[colibri::export(value)]` makes a Colibri `struct`, which
  crosses by value: each crossing converts the fields. The struct need not be `Copy`;
  every field must be a type that converts (numbers, `String`, `Vec`, `Option`, another
  exported value type, ...). An exported `impl` of a value type has `&self` methods and
  associated functions only: a `&mut self` method is an error when the program is built,
  because the script holds a copy, not the Rust object.
- On a fieldless enum, `#[colibri::export(value)]` makes a Colibri `enum`.
- On any other type, `#[colibri::export]` makes a *host class*: an object that stays in Rust, and
  that the script holds by reference and cannot look inside. `#[colibri::export] impl` on it
  exports its methods (`&self`, `&mut self`, and associated functions without `self`).

A script cannot build a host class with a literal; the host gives it one, through a function that
returns it. The Rust object is freed (and its `Drop` runs) when the script lets go of the last
reference.

```rust
use colibri_runtime as colibri;

/// A value type: a Colibri struct with the same two fields.
#[colibri::export(value)]
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Point {
    pub x: f64,
    pub y: f64,
}

/// A host class: the script holds a reference and calls its methods.
#[colibri::export]
pub struct Counter {
    count: i64,
}

#[colibri::export]
impl Counter {
    pub fn new() -> Counter {
        Counter { count: 0 }
    }

    pub fn bump(&mut self, by: i64) -> i64 {
        self.count += by;
        self.count
    }

    pub fn origin_distance(&self, p: Point) -> f64 {
        (p.x * p.x + p.y * p.y).sqrt()
    }
}

fn main() -> Result<(), colibri::Error> {
    let out = colibri::SharedBuffer::new();
    let mut vm = colibri::Vm::builder().stdout(Box::new(out.clone())).build();
    vm.register_type::<Point>()?;
    vm.register_type::<Counter>()?;
    vm.load_source(
        "main.colibri",
        r#"
fn main() {
    let c = Counter.new()
    c.bump(2)
    print(c.bump(3))
    let p = Point { x: 3.0, y: 4.0 }
    print(c.origin_distance(p))
}
"#,
    )?;
    vm.run_main()?;
    assert_eq!(out.contents(), "5\n5.0\n");
    Ok(())
}
```

Rust code that wants to keep an object between calls holds a `colibri::Handle<T>`: `vm.insert(obj)`
puts a host-owned object in the `Vm` and gives a handle, `vm.get_mut(handle)` borrows it, and
`vm.remove(handle)` destroys it. A handle is a slot and a generation, never a pointer, so a stale
one is an error and not a crash, and a script that uses an object the host destroyed gets a panic
that says so. Methods may also take `colibri::Ref<T>`, `colibri::RefMut<T>` or `&mut colibri::Ctx`.

A crate that is only a library of such types and functions, for Colibri packages to use through
`import`, is a [binding](rust-bindings.md): it writes one `#[colibri::module]` function instead of
registering into a `Vm` itself.

## Rust functions for `@realtime` code

A function written [`@realtime`](builtins.md#realtime-code-for-an-audio-thread) may call a Rust
function only if the host says it is safe there: it neither allocates nor blocks, and it takes
and returns what costs nothing to pass. Say so with `realtime` in the export attribute for a
function, and with `#[colibri(realtime)]` on a method of a host class (the `impl` block itself
takes no `realtime`; each method says it):

```rust
use colibri_runtime as colibri;

#[colibri::export]
pub struct Meter {
    level: f64,
}

#[colibri::export]
impl Meter {
    /// Not marked: it makes an object, so `@realtime` code cannot call it.
    pub fn new(level: f64) -> Meter {
        Meter { level }
    }

    #[colibri(realtime)]
    pub fn level(&self) -> f64 {
        self.level
    }

    #[colibri(realtime)]
    pub fn set_level(&mut self, level: f64) {
        self.level = level;
    }
}

#[colibri::export(realtime)]
pub fn gain(x: f64, k: f64) -> f64 {
    x * k
}

fn main() -> Result<(), colibri::Error> {
    let out = colibri::SharedBuffer::new();
    let mut vm = colibri::Vm::builder().stdout(Box::new(out.clone())).build();
    vm.register_type::<Meter>()?;
    gain::register(&mut vm)?;
    vm.load_source(
        "main.colibri",
        r#"
@realtime
fn mix_level(m: Meter, a: float) -> float {
    m.set_level(a)
    return gain(m.level(), 0.5)
}

fn main() {
    let m = Meter.new(1.0)
    print(mix_level(m, 3.0))
}
"#,
    )?;
    vm.run_main()?;
    assert_eq!(out.contents(), "1.5\n");
    assert!(vm.interface_text().contains("@realtime fn gain(x: float, k: float) -> float"));
    Ok(())
}
```

The mark is the one `Registration::realtime()` sets on a function you register by hand
(`vm.register_fn(..)?.realtime()`), `TypeBuilder::realtime()` sets on the method described last,
and an interface file spells `@realtime` (`colibri bindings` writes it). A function or method
that is not marked is refused in `@realtime` code, with a message that names the three ways to
mark it.

What a marked function may take and return is what the real-time design allows across the
boundary: numbers and `bool`, buffers and their views, and host objects (a `Handle<T>`, `&T` or
`&mut T` of an exported class) go in, and nothing, a number, a `bool`, a `Slice<T>` or
`SliceMut<T>`, or a `Handle<T>` to an object that already exists comes out. A `String`, a `Vec`,
an `Option`, a `Result`, a value type, or a host object by value (a fresh object) would be made and
freed by the call, so the macro refuses it when the crate is built (an error at the type, saying
which trait it lacks). So a marked function does not return a `Result`: it fails with a panic,
which is a fault for the script. It takes no `Ctx` either (the macro refuses one): through it a
call could make objects, call into the script or wait. A function you register by hand has no
such check at the registration, because the mark is set after it: the program is refused when it
is loaded, and `write_interface` and `verify_interface` refuse it too, with
`Error::Registration` that names the function and the type. Marking is a promise that only you can
keep: the build cannot see whether the Rust code allocates or locks. A `realtime` method of a
`#[colibri::export(value)]` type is an error too, since a value is copied in and out of every
call; for now only a host class has `realtime` methods.

## Callbacks

A script can pass a function to Rust. A parameter of type `colibri::Callback<A, R>` receives a
Colibri function value with the Rust signature `A -> R`, and the host keeps it and calls it
later, any number of times. This is how a script registers a hook, a timer or an event handler.

```rust
use colibri_runtime as colibri;
use std::cell::RefCell;
use std::rc::Rc;

fn main() -> Result<(), colibri::Error> {
    let out = colibri::SharedBuffer::new();
    let mut vm = colibri::Vm::builder().stdout(Box::new(out.clone())).build();

    let handlers: Rc<RefCell<Vec<colibri::Callback<(i64,), ()>>>> = Rc::default();
    let sink = handlers.clone();
    vm.register_fn("on_event", move |f: colibri::Callback<(i64,), ()>| {
        sink.borrow_mut().push(f);
    })?;
    vm.load_source(
        "main.colibri",
        r#"
fn main() {
    let mut seen = 0
    on_event(fn(n) {
        seen += n
        print("event {n}, total {seen}")
    })
}
"#,
    )?;
    vm.run_main()?;

    // Later, when something happens in the host:
    for n in [1, 2, 3] {
        for handler in handlers.borrow().iter() {
            handler.call(&mut vm, (n,))?;
        }
    }
    assert_eq!(out.contents(), "event 1, total 1\nevent 2, total 3\nevent 3, total 6\n");
    Ok(())
}
```

`Vm::find_fn` gives the same kind of handle to a function the script may or may not define (it is
`None` when there is none), which is how a host offers optional hooks: `init`, `update`, `on_click`.

## Errors and panics

Every entry returns `Result<_, colibri::Error>`. The variants that matter in practice:

| Variant | Meaning |
|---------|---------|
| `Compile(report)` | the script has errors; `report` holds the diagnostics, which render like `colibri check`'s |
| `Panic { message, stack, .. }` | the script panicked (an index out of range, `panic(..)`, a failed `expect`) |
| `MainReturnedErr { message }` | `main` returned `err(..)` |
| `FnNotFound`, `SignatureMismatch` | `get_fn` found no such function, or the Rust types do not match |
| `BudgetExhausted { .. }`, `MemoryLimit { .. }` | the limits below |
| `Cancelled { .. }` | the host cancelled the run with a `CancelHandle` ([below](#cancelling-a-run)); `Error::cancelled()` builds the same error for a host that stops a run itself |

A panic leaves the `Vm` usable: the next call works. The script's state (module-level `let mut`s,
host objects) is whatever it was when the panic happened, so a host that cares can reload.

```rust
use colibri_runtime as colibri;

fn main() -> Result<(), colibri::Error> {
    let mut vm = colibri::Vm::builder().build();
    vm.load_source(
        "main.colibri",
        "fn at(xs: List[int], i: int) -> int => xs[i]\n",
    )?;
    let at = vm.get_fn::<(Vec<i64>, i64), i64>("at")?;
    match at.call(&mut vm, (vec![1, 2, 3], 7)) {
        Err(colibri::Error::Panic { message, .. }) => {
            assert!(message.contains("out of bounds"), "{message}");
        }
        other => panic!("expected a panic, got {other:?}"),
    }
    // The Vm is fine.
    assert_eq!(at.call(&mut vm, (vec![1, 2, 3], 1))?, 2);

    // A script with a type error never loads.
    let mut other = colibri::Vm::builder().build();
    match other.load_source("bad.colibri", "fn f() -> int => \"text\"\n") {
        Err(colibri::Error::Compile(report)) => {
            assert!(!report.diagnostics.is_empty());
        }
        other => panic!("expected a compile error, got {other:?}"),
    }
    Ok(())
}
```

Warnings (an unused `mut`, say) do not stop a load: `vm.warnings()` lists them, and
`vm.on_warnings(hook)` calls you when a load has some.

## Capabilities

A script can only reach what the host allows. Anything that touches the world outside the
program is tagged with a capability: `Cap::Fs` for the file system, `Cap::Os` for processes, the
environment and sleeping, `Cap::Clock` for reading the wall clock (`time.unix`, `datetime.now`),
`Cap::Net` for the network and `Cap::Ffi` for `extern` blocks. Granting `Cap::Os` grants
`Cap::Clock` too, so a host that allowed `Os` still reads the clock; a sandbox that wants the
time and nothing else grants `Clock` alone. (`time.now` and `time.monotonic`, which count from
the start of the program, need no capability.) A
`Vm` starts with none, and a script that uses the standard library's `fs`, `process`, `http` or
`net` then fails to **check**, at the call, with a message that names the capability, so the failure
is at load time and not halfway through a run. `VmBuilder::allow(cap)` grants one,
and `allow_all()` grants them all, which is what the `colibri` tool does for trusted scripts.

```rust
use colibri_runtime as colibri;

const SCRIPT: &str = r#"
import fs

fn exists(path: str) -> bool => fs.exists(path)
"#;

fn main() -> Result<(), colibri::Error> {
    // No capability: the script does not load.
    let mut locked = colibri::Vm::builder().build();
    colibri_std::install(&mut locked)?;
    assert!(matches!(
        locked.load_source("main.colibri", SCRIPT),
        Err(colibri::Error::Compile(_))
    ));

    // With `Cap::Fs` it does.
    let mut vm = colibri::Vm::builder().allow(colibri::Cap::Fs).build();
    colibri_std::install(&mut vm)?;
    vm.load_source("main.colibri", SCRIPT)?;
    let exists = vm.get_fn::<(&str,), bool>("exists")?;
    assert!(!exists.call(&mut vm, ("no/such/file",))?);
    Ok(())
}
```

A host function you write can require a capability too, so that your own `read_save_file` is
off for a script that was not given the file system; see `Registration::requires` in the crate
documentation.

## Budgets and the memory limit

A script from a user can loop for ever or eat all the memory, and the host decides how much it may
do. Both limits end the call with an error and leave the `Vm` usable.

`instruction_budget(steps)` limits the work of each entry from the host (`call`, `load_source`,
`run_main`, each coroutine resumption of a `tick`): a step is a statement, a call, a loop
iteration, or an element visited by a looping built-in or by printing, comparing, hashing or
copying a value (past the first few), or by looking up a large `Map` or `Set` key. The encoders
of the standard library (`json.encode`, `toml.encode`, the `==` and `hash()` of a `json.Value`)
charge the elements they write the same way (and the text they write, a step per 64 bytes), and
so do the whole-file reads of `fs`, `gzip` and `zip`, a block of bytes at a time. The count is
approximate and belongs to the engine, so treat it as a bound ("this stops"), not as a measure.
`set_instruction_budget` changes it later.

```rust
use colibri_runtime as colibri;

fn main() -> Result<(), colibri::Error> {
    let mut vm = colibri::Vm::builder().instruction_budget(100_000).build();
    vm.load_source(
        "main.colibri",
        r#"
fn forever() {
    while true {
    }
}

fn quick() -> int => 1 + 1
"#,
    )?;
    let forever = vm.get_fn::<(), ()>("forever")?;
    assert!(matches!(
        forever.call(&mut vm, ()),
        Err(colibri::Error::BudgetExhausted { .. })
    ));
    // The next entry gets a fresh budget.
    let quick = vm.get_fn::<(), i64>("quick")?;
    assert_eq!(quick.call(&mut vm, ())?, 2);
    Ok(())
}
```

`memory_limit(bytes)` limits what the script's values may hold. Counting needs the program's
cooperation: install `colibri::CountingAlloc` around your allocator, or `build` panics and tells you
how. The limit is checked every few thousand steps and by the built-ins that allocate in proportion
to an argument (`str.repeat`, `join`, `json.decode`), so it too is a bound with a small overshoot.
When it is passed, the script unwinds like a panic (its `defer`s and `Drop`s run) and the call
returns `Error::MemoryLimit`.

```rust
use colibri_runtime as colibri;
use std::alloc::System;

#[global_allocator]
static ALLOC: colibri::CountingAlloc<System> = colibri::CountingAlloc(System);

fn main() -> Result<(), colibri::Error> {
    let mut vm = colibri::Vm::builder()
        .memory_limit(8 * 1024 * 1024)
        .build();
    vm.load_source(
        "main.colibri",
        r#"
fn hog() -> int {
    let xs: List[int] = []
    for i in 0..100_000_000 {
        xs.push(i)
    }
    return xs.len()
}
"#,
    )?;
    let hog = vm.get_fn::<(), i64>("hog")?;
    assert!(matches!(
        hog.call(&mut vm, ()),
        Err(colibri::Error::MemoryLimit { .. })
    ));
    Ok(())
}
```

Other builder settings worth knowing: `max_call_depth` (how deep scripts may recurse),
`worker_threads` (the pool that runs [thread tasks](tasks.md): by default one thread for each core;
see [below](#thread-tasks-in-an-embedded-program)),
`max_background_operations` (how many process, file, HTTP and listen calls the program may have
waiting on threads at once, shared by the main `Vm` and its task workers: default 1,024; one more
fails at once with a panic that names the limit, see [tasks](tasks.md#the-limit-on-background-operations)),
and `feature("name")` and `release()`, which decide `@when` conditions as `--feature` and
`--release` do.

## The native tier

The `colibri` command compiles hot code to machine code by default (see
[the tools](tools.md#the-native-tier---native)). A `Vm` in your program does not: its mode is
`NativeMode::Off`, and the `colibri-runtime` crate has no `native` feature on unless you turn it on
(`features = ["native"]`). Even then a `Vm` stays in the interpreter until you ask with
`VmBuilder::native(NativeMode::Auto)` (or `Always`); the library reads no environment variable. The
tier needs x86_64 or aarch64 and is not built on the web or on Windows aarch64 and macOS x86_64:
`colibri_runtime::NATIVE_AVAILABLE` says whether this build has it, and `native` then has no effect.

## Cancelling a run

A block the user cancels, or one that runs too long, is stopped from another thread with a
`CancelHandle`. `vm.cancel_handle()` gives it (take it before the run; it is `Send`, `Sync` and
`Clone`, and the same handle comes back every time), and `handle.cancel()` ends what the `Vm` is
doing with `Error::Cancelled`. That is not `BudgetExhausted`, which stays for a program that really
used up its budget, so the host does not have to remember separately that it cancelled.

```rust
use colibri_runtime as colibri;
use std::time::Duration;

fn main() {
    let mut vm = colibri::Vm::builder().build();
    vm.load_source("main.colibri", "fn main() {\n    wait(30)\n}\n").unwrap();
    let handle = vm.cancel_handle();
    std::thread::spawn(move || {
        std::thread::sleep(Duration::from_millis(100));
        // `cancel` says whether a run was in progress; it is false until `run_main` starts.
        // The loop only waits for that start, and gives up after a second: a watchdog that
        // kept trying would cancel whatever run came next.
        for _ in 0..100 {
            if handle.cancel() {
                break;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
    });
    // Ends after about 100 ms, not after 30 seconds.
    assert!(matches!(vm.run_main(), Err(colibri::Error::Cancelled { .. })));
}
```

What it does depends on what the `Vm` is doing:

- **Running code** (a loop in `main`, a callback, a coroutine inside a `tick`) stops at the next
  safepoint, every few thousand steps, and unwinds like a panic that the script cannot catch. The
  entry that was running (`run_main`, `call`, `tick`, `load_source`) returns
  `Err(Error::Cancelled { location, stack, .. })`, with the place where the script stopped.
- **Waiting** ends at once, without waiting for its time: `wait(seconds)` on the main fiber or in
  a coroutine, a `join`, a channel receive or send, a `select`, a `Mutex` lock, a host call that
  waits for a background operation (`Ctx::run_async`; the operation is given up as a cancelled
  waiter's is), and the sleep of the event loop. `time.sleep` of the standard library ends at once
  too.
- **A host function that blocks** its own thread is not interrupted, but the run ends as soon as
  it returns, whatever it returned. A host function that waits should wait on
  `cx.cancel_handle()` (`handle.wait(timeout)` blocks until the run is cancelled or the time
  passes, and says which) instead of sleeping, as `time.sleep` does.
- **A callback** (a host function calling back into the script) that is cancelled returns
  `Err(Error::Cancelled)` to the host function, and the whole run ends, not only the callback:
  the script that called the host function stops as it returns, even if it swallowed the error.
- **The event loop.** `run_event_loop` (and `run_event_loop_polling`) returns
  `Err(Error::Cancelled)` as soon as the cancel arrives, also when every coroutine is asleep in a
  `wait(30)` (`location` is `None` then: nothing was running).

The script's `defer` statements and `Drop` hooks run as the cancel unwinds it, and they run to
their end: a `defer` that waits (also in `time.sleep`), or that works for a while, is not cut short
by the cancel that started the unwind. A second `handle.cancel()` of the same run stops them too,
at their next safepoint, wait or host return, so a watchdog that cancels again after a grace of
its own ends even a `defer` that never ends. Only the cancel's own unwinding is shielded: the
`defer`s of a panic that was already unwinding, or of coroutines that `vm.cancel_coroutines()`
ends, stop at the first cancel.

A cancel is for the run in progress: the outermost entry from the host, or a `run_event_loop` with
its ticks. `handle.cancel()` returns whether there was one. A cancel made while nothing runs, or
one that loses the race with the end of the run, does nothing; it never ends a later run, so a
host can cancel "whatever is running" without cleaning up after it. `true` from `cancel()` means
a run was in progress, not that it will return `Cancelled`: a run that ends before its next
safepoint, wait or host return ends as it would have. The `Vm` stays usable: the
next `run_main`, `call` or `run_event_loop` starts clean. `handle.is_running()` and
`handle.is_cancelled()` say whether a run is in progress and whether it was cancelled.

What a cancelled run leaves behind:

- **Coroutines** that it started and that were waiting stay alive, as after a panic: a later
  `tick` or `run_event_loop` resumes them. `vm.cancel_coroutines()` (or `vm.shutdown()`) ends
  them, running their `defer`s. The coroutine that was running when the cancel came is unwound
  with the run.
- **Thread tasks** (`task.run`) are not stopped: a `join` on one is cancelled, but the task runs
  on its worker thread until it ends, or until `vm.shutdown()` (or dropping the `Vm`) stops the
  pool.

`Vm::stop_handle()`, which older embedders use (`#[doc(hidden)]`), still works as it did, side by
side with a `CancelHandle`: it reports `BudgetExhausted` and does not wake waits.

## Coroutines and `tick`

The host owns the clock. `go` and `wait` in a script are coroutines on the `Vm`'s own scheduler,
and `vm.tick(dt)` advances its time by `dt` seconds and resumes every coroutine that is due. A game
calls it once per frame with the frame time; a test calls it with whatever time it wants, so a
script that waits ten seconds runs in no time at all. A coroutine that panics ends only itself:
`tick` returns the panic and the others still ran.

```rust
use colibri_runtime as colibri;

fn main() -> Result<(), colibri::Error> {
    let out = colibri::SharedBuffer::new();
    let mut vm = colibri::Vm::builder().stdout(Box::new(out.clone())).build();
    vm.load_source(
        "main.colibri",
        r#"
fn blink(name: str, every: float) {
    for i in 0..3 {
        wait(every)
        print("{name} {i}")
    }
}

fn start() {
    go blink("fast", 0.5)
    go blink("slow", 1.0)
}
"#,
    )?;
    let start = vm.get_fn::<(), ()>("start")?;
    start.call(&mut vm, ())?;
    assert_eq!(vm.coroutine_count(), 2);
    for _ in 0..6 {
        vm.tick(0.5)?;
    }
    assert_eq!(
        out.contents(),
        "fast 0\nfast 1\nslow 0\nfast 2\nslow 1\nslow 2\n"
    );
    assert_eq!(vm.coroutine_count(), 0);
    Ok(())
}
```

`vm.run_event_loop()` is the other choice for a host with nothing else to do: it ticks in real time
until every coroutine has finished, as `colibri run` does.

A host whose own loop must be the main thread's (a window system) has a third way: `vm.run_main_loop`
(or a binding's `Ctx::take_main_loop`) hands the thread to a driver with a `MainLoop`, whose `step`
is one turn of `run_event_loop` and whose `LoopWaker` tells the driver's loop when something is due
early, so it sleeps instead of polling. See [A window system that owns the main
thread](rust-bindings.md#a-window-system-that-owns-the-main-thread).

## The standard library

The `Vm` knows no standard library until you install it. `colibri_std::install(&mut vm)` (the
`colibri-std` crate) registers `fs`, `json`, `math`, `str`, `time`, `http` and the rest, each one
loaded when a script first imports it. A host that wants no `fs`, or its own `time`, simply does not
call it, or calls `install_with` and a `StdConfig` that decides what the clock, the arguments,
the environment and the random seed look like to scripts (which makes a test hermetic). The
built-in types, `List`, `Map`, `str` and the rest, need no installation.

**Without the network client.** `colibri-std` has one cargo feature, `http`, on by default: the
`http` module (a blocking HTTP and HTTPS client). It is the only part of the standard library that
needs TLS, and with it come `ureq`, `rustls` and `ring`, which compiles C: a crate that embeds
`colibri-std` cannot `cargo check --target x86_64-pc-windows-msvc` from Linux without that
system's C toolchain. A host that gives scripts no `http` writes

```toml
colibri-std = { version = "0.1", default-features = false }
colibri-lsp = { version = "0.1", default-features = false }  # if it embeds `colibri_lsp::Analysis` too
```

and gets the rest of the standard library, `net` and `httpd` included, with no TLS crate in its
tree (the TLS names of `net` stay and fail with "this build of Colibri has no TLS"; the `tls`
feature alone brings TLS for `net` and https for `httpd` without the HTTP client). `import http`
is then the error of any module that does not exist (the same as in a web build, where the modules
that reach the machine are left out), and `colibri_std::MODULES` and `colibri_std::interfaces()`
do not list it. The `colibri` tool and the project runners keep the feature on. (`cargo tree -p
colibri-std --no-default-features` shows the tree without it; CI keeps it free of `ureq`,
`rustls`, `webpki-roots` and `ring`.)

The process's signals stay with the host. A script's `os.interrupted()` (a channel of Ctrl-C and
`SIGTERM`, see [the tools](tools.md#stopping-a-program-ctrl-c-and-sigterm)) installs no handler
unless the config says `signals: colibri_std::SignalMode::Process`, which is what the `colibri`
tool sets for `colibri run`. With the default, `SignalMode::Host`, the script gets a channel that
never receives anything and your own handlers are left as they are; a host that wants to tell a
script to stop does it with a function or a channel of its own. The handler is process-wide, so
`Process` is for a program whose process is the Colibri program.

```rust
use colibri_runtime as colibri;

fn main() -> Result<(), colibri::Error> {
    let out = colibri::SharedBuffer::new();
    let mut vm = colibri::Vm::builder().stdout(Box::new(out.clone())).build();
    colibri_std::install(&mut vm)?;
    vm.load_source(
        "main.colibri",
        r#"
import json
import math

fn main() {
    print(math.floor(math.PI * 100.0))
    print(json.encode([1, 2, 3]) or "")
}
"#,
    )?;
    vm.run_main()?;
    assert_eq!(out.contents(), "314.0\n[1,2,3]\n");
    Ok(())
}
```

## Thread tasks in an embedded program

A worker thread builds a `Vm` of its own for each program, and that `Vm` knows only what the
host tells it. `VmBuilder::worker_setup` takes a function that runs on every worker's fresh `Vm`
before the program is loaded; it registers what tasks may call, as the host did for the main `Vm`.
Without it a task that calls the standard library, or any host function, panics with a message
that says the function is not available in a thread task. What the setup registers must be
declared the same as on the main `Vm`, and the main `Vm`'s capabilities apply. `Vm::load_source`
and the other loaders give the workers the program to build from.

A worker reads the same standard input as the main `Vm`. When `StdConfig::stdin` is `None` (the
process's input, what `colibri run` uses), every worker reads it through the one reader the process
has: only a read that is pending takes bytes, it suspends only its own coroutine, and two reads
on any threads never get the same bytes. When the host gave the main `Vm` an input of its own
(`StdConfig::stdin` is `Some`: it is not `Send`, so it cannot be shared), `WorkerStd::from_config`
gives the workers an empty one, so a task never competes with `main` for it; `WorkerStd::with_stdin`
makes each worker an input of its own instead. Writes work the other way round: `print` in a task goes
through the writer given to `VmBuilder::stdout_shared`, or to the process's standard output.

```rust
use colibri_runtime as colibri;

fn main() -> Result<(), colibri::Error> {
    let out = colibri::SharedBuffer::new();
    let mut vm = colibri::Vm::builder()
        .stdout(Box::new(out.clone()))
        .worker_setup(|worker| {
            colibri_std::install(worker).expect("the standard library registers");
        })
        .build();
    colibri_std::install(&mut vm)?;
    vm.load_source(
        "main.colibri",
        r#"
import math

fn main() {
    let t = task.run(fn() => math.floor(2.5))
    print(t.join().expect("the task"))
}
"#,
    )?;
    vm.run_main()?;
    assert_eq!(out.contents(), "2.0\n");
    Ok(())
}
```

## A `Vm` that stays on one thread

`VmBuilder::thread_free()` builds a `Vm` that runs only on the thread that calls it. It never starts
a thread and never blocks that thread to wait for another, for a timer or for a background
operation. It is the configuration of the web build, chosen at run time, and the base for a `Vm`
that is moved between threads between calls. Everything that needs a second thread is refused with
a Colibri panic that says the `Vm` is thread-free, and the `Vm` stays usable afterwards:

- thread tasks (`task.run`) and everything that needs the worker pool;
- coroutines (`go`, `CoGroup.go`) and the waits that need one;
- `wait` on the main fiber, which would run the event loop and block the thread;
- `Channel`, `Shared` and `Mutex` values, however they are made: by the program, or by a host
  function that returns a `StrChannel`;
- background operations (`Ctx::run_async` and its variants, so the standard functions that wait
  on files, processes and sockets): they fail with `no threads here`, and so does a host
  function's wait for an operation that another thread completes.

`Vm::tick`, `Vm::start_entry`, `Vm::load_from_deferred`, `Vm::run_main_loop` and the event-loop
methods return `Error::ThreadFree`: there is nothing to tick. `worker_threads`, `worker_setup` and `worker_extra_cap` have no effect. The mode
does not reach threads that a host function or a standard module starts on its own (`colibri_std`'s
`net`, `process`, `signals`, `http` and standard input each may start one): a host that needs the
guarantee installs only modules it has checked.

```rust
use colibri_runtime as colibri;

fn main() -> Result<(), colibri::Error> {
    let mut vm = colibri::Vm::builder().thread_free().stdout_null().build();
    vm.load_source(
        "main.colibri",
        r#"
fn add(a: int, b: int) -> int => a + b

fn spawn() -> int {
    let c = go add(1, 2)
    return c.join()
}
"#,
    )?;
    let add = vm.get_fn::<(i64, i64), i64>("add")?;
    assert_eq!(add.call(&mut vm, (2, 3))?, 5);

    let spawn = vm.get_fn::<(), i64>("spawn")?;
    let refused = spawn.call(&mut vm, ()).unwrap_err();
    assert!(refused.render(false).contains("thread-free"));

    // The `Vm` holds nothing that ties it to its thread or to a call that is not over.
    assert!(vm.quiescence().is_quiescent());
    Ok(())
}
```

`Vm::quiescence()` reports, as a typed `Quiescence`, what ties a `Vm` to its thread or to a call
that is not over: no program loaded, an entry running or pending, coroutines and timers, host calls
parked on their own native stack, thread tasks, background operations, `Callback`s that are alive,
host objects that are borrowed, and native-code activations. It reads counters and takes no lock.
It cannot see a `Value`, `Handle` or `Ref` your own code keeps (they are `Rc`s into the `Vm`); a
host that moves a `Vm` between threads keeps none.

`Vm::quiesce()` drops what finished calls left in the main fiber's registers, so that nothing but
the graph you keep refers to its objects. It is for the hand-over of an object graph to compiled
real-time code. `Vm::activate(root)` checks that everything `root` reaches is what compiled code
expects (right types and tags, no outside references, nothing borrowed or being iterated),
replaces the frozen `const` data it reaches by private copies (a frozen object of a class with a
`Drop` hook is refused: its copy would run the hook a second time), and returns an `Activation`;
`Vm::deactivate` takes the graph back and frees it on the main thread. An `Activation` dropped
without `deactivate` leaks the graph on purpose, so that it is never freed on a thread that does
not own it. Call `quiesce` after your own `Value`s of the graph are dropped, and `activate`
between entries (during one, it refuses). `activate` refuses with the path of the first thing it
does not accept (`root.voices[3].cb`) and an `ActivateReason` that you can match on (a value of
another kind than the field's type, a closure or a map in the graph, a reference from outside,
a layout that is not the running binary's, and so on; the enum is `#[non_exhaustive]`).

`quiesce`, the `activate` and `activate_object` methods, `deactivate`, `program_id`, `plan_of`
and their types (`Activation`, `ActivateError`, `ActivateReason`, ...) are behind the `activate`
feature of `colibri-runtime`, which is off by default: a plain program has no compiled code to hand
a graph to, and the walk and the record reader would be dead weight in every binary.
A plugin's runner turns it on (`colibri-runtime = { version = "0.1", features = ["activate"] }`).
It needs no compiler, so a runner built without the `aot` feature can hand a graph over. Such a
runner has the **object record** that the build linked into the plugin (the bytes of the symbol
`colibri_object`) and no compiled program; `Vm::activate_object(root, record)` takes what to
expect from the record's activation plan (each field's declared type, the implementations, the
`const` table) instead of from the loaded program, and first compares the layout numbers and the
`IoBlock` abi and size the code was built with against the running binary's (`IoBlock` abi 8):
a record from a build of another layout is refused with
`ActivateReason::Layout`, a damaged or truncated one with
`ActivateReason::Object`, before anything is walked.

The record also holds the **program hash** its build computed (`colibri build-rt` prints it): a
SHA-256 of the pack the program was built from, the version of `colibri`, the layout numbers,
every option that changes the code (the budget, the vectorizer, the size of the functions that
are inlined, ThreadSanitizer hook mode, the audit) and the record's table of host shims. `activate_object` takes a `ProgramId`, made without the compiler from the bytes of the
pack you loaded (`colibri_pack::Pack::program_bytes`) with `colibri_runtime::program_id`, and
refuses a record whose hash differs: `ActivateReason::Program` says whether the record's options
are unreadable, whether it is a hook-mode object, or that the hash differs (another pack, version,
layout or set of options: the hash cannot say which). A record built in ThreadSanitizer hook mode is
refused unless the host says it runs such code.

The run-time table has fixed ranges that a host fills with the helpers of `RtTableBuilder`:
`with_math` (the math wrappers), `with_buffers` (the buffer kernels) and `with_strings` (`str_eq`,
slot 224, which compiled code calls to compare two strings: it reads the bytes of both and nothing
else). A table built by hand from these helpers is not checked: a plugin that runs code that compares
strings and calls only `with_math().with_buffers()` would leave `str_eq` null, a null call on the
audio thread. A host that fills its table from the object record with `with_object_shims` (below)
does not have the problem: it fills a null slot of these three ranges with the crate's own
function, and then refuses (`TableError::NullSlot`) a slot the record says the code calls (the
record's fixed-slot mask, object format 6) that is still null, such as a TSan hook of a hook-mode
object when `with_tsan` was not called first.

Code that calls realtime host functions reaches them through **host shims**, the slots of the
run-time table from 256 on. The record names each (its number, `module.name` and the signature the
code was compiled against), so a host fills them by name, `RtTableBuilder::with_object_shims(&view,
&shim_of)` of `colibri-rt-abi`, and activates with `Vm::activate_object_with_shims(root, record,
&id, &shim_of)`, which refuses a shim that is missing, has another signature or a null pointer
with `ActivateReason::Shim` (the function and the two signatures in the message).
`activate_object` is the same for a host with no shims, so a record whose code calls one is
refused by it. The activation plan in the record also holds the
declared types of every entry's parameters: `check_handle_param(&plan, fn_id, index, &value)` checks
an `Atomic` or `ParamValues` argument against them with no program loaded (`plan_of(record)` decodes
the plan once). An entry's parameter of an integer type narrower than `int` (`i8` to `u32`) is
passed as an `i64`: a value outside the type is the `CONVERT` fault, reported on the line of the
function's declaration, before the body runs. So is a `bool` parameter whose byte is not 0 or 1 (a
Rust or C `bool` cannot be, so only a host that builds one by hand can). The reader validates every
offset and length of the record and never reads past it.

A field is refused **by its declared type**, whatever it holds today: a class with a field of
type `Map[int, int]`, a tuple, or `List[Map[int, int]]` is refused even if the list is empty,
because compiled code may assume what the type says. Keep such state out of the processor's graph.

`Activation::const_entries()` is the const table that compiled code reads module values from
(`IoBlock.consts`). `activate_object` fills it from the record's plan and the program's module
values; a host that compiled the loaded program in its own process (no record) calls
`Vm::activate_with_consts(root, ids)` with the module values its code reads, in the compiler's
order, and gets the same table (`activate` alone checks the graph and fills none). The `const`s
and immutable `let`s of numbers and `bool`s are there by value, the `const` lists and objects
as the address of the private frozen copy `activate` made, and a `const` string as the address of
the string's value in the activation's table (compiled code reads its bytes from there). Point `IoBlock.consts` at it while the
activation is live; a write by compiled code to one of those
lists is the `FROZEN_WRITE` fault. A `const` made of literals (`const RATE = 48000.0`,
`const TWICE = N * 2`) is a constant of the compiled code and has no entry. A script-level `let`
whose initialiser has not run yet is refused with `ActivateReason::Object`: activate after the
module has loaded.

### Output that costs nothing when nothing is printed

Every entry from the host (`call`, `run_main`, a callback, a tick) ends by flushing the output
writer, but only if the entry wrote something since the last flush: a quiet entry makes no call
into the writer, so it takes no lock and makes no system call. This holds for every `Vm`, with
whatever writer. The output stays in order: what an entry printed is flushed before the entry
returns, as before. What changed is output that reached the same underlying stream by another
way (a clone of a shared buffer that your own Rust code writes to, say): an entry that wrote
nothing no longer flushes it, so flush what you wrote yourself.

`VmBuilder::stdout_null()` discards the output, in thread tasks too (`print` still formats its
argument; only the write is left out), and `NullWriter` is the writer it installs. It also suits
`stdout_shared`.

### Process-wide state that starts lazily

Three pieces of state are built on the first thread that needs them: the seed of the hash of `Map`
and `Set` (operating-system randomness), the parsed prelude, and the probe of the native tier.
`colibri_runtime::prime_process_globals()` builds them now, so that a host that runs a `Vm` on a
thread where a first touch must not happen calls it once while it sets up. It is idempotent and
keeps a seed set with `set_table_seed`. Every thread-local the engine has is a `const` `Cell` of a
plain value, with no destructor and no lazy start, except the ones listed and justified in
`crates/colibri-runtime/tests/thread_locals.txt`; a test fails when a new one appears.

## Running untrusted scripts

A `Vm` with no capabilities, an instruction budget and a memory limit is the sandbox for a script
you do not trust. It is not a closed one: a script can still use CPU, memory and some output, and
the host has to guard the rest. This section says what is left, what the host must guard, and
which grants end the sandbox. Each number is the one the engine has today. To report a hole in the
sandbox, see [`SECURITY.md`](../SECURITY.md).

**The `colibri` command is not a sandbox.** It grants every capability to every script it runs
(`allow_all`), so that scripts can read files, start programs and use the network, and `colibri
run` sets no budget or memory limit. A future release will let you narrow what a script may reach
from the command line; today it cannot. To run a script you do not trust, embed Colibri in your own
host, as below.

### What a script with no capabilities can still do

- **Use CPU on several threads, with no end.** The budget limits one entry from the host, not the
  program:
  - A thread task (`task.run`) runs under a fresh budget of its own, and so does each task that a
    task starts. A task that starts two tasks and returns keeps the pool busy for ever: nothing
    bounds the total work, only the work of each task. The second sample below runs more work in
    tasks than the budget allows in one entry.
  - Tasks outlive the entry that started them. The entry can return `Ok` while its tasks, and the
    tasks they start, go on running; a cancel does not stop them either. Only `vm.shutdown()` or
    dropping the `Vm` stops the pool (see [Cancelling a run](#cancelling-a-run)).
  - Tasks run on the pool: `worker_threads` threads (one for each core by default), plus up to 256
    temporary threads that the pool lends to tasks waiting on other tasks. Each thread has a
    64 MiB stack of address space.
  - A coroutine gets a fresh budget at each resumption. One that loops and waits (`while true {
    wait(0.01) }`) never runs out, so `run_event_loop` on a program that started one does not
    return by itself. `tick` is bounded because you call it.
- **Use memory, up to about twice the limit.** `memory_limit` counts the bytes the script's values
  hold, as the counting allocator sees them, and each isolate is limited separately. The main
  `Vm` may hold up to the limit itself, and its thread-pool workers together up to the limit again,
  so `memory_used` can reach about **twice the limit**, each part plus a small overshoot (the
  check runs every 4,096 steps and in the built-ins that allocate in proportion to an argument).
  Set the limit to about half of the cap you want. Not counted: what the host allocates outside an
  entry, the engine's bookkeeping before the first entry, and the machine code of the native tier
  when you turn it on (it is off in an embedded `Vm` by default). What a host function of yours
  allocates during an entry is counted, but only checked afterwards: one that allocates in
  proportion to an argument should call `cx.reserve_memory(bytes)` first, as the standard library
  does. Likewise, a call costs one step however long it runs, so a host function that works
  through a large input should call `cx.charge_steps(n)` as it goes, in blocks of a thousand
  elements or so: the steps count against the budget, and a cancel ends the function there (it
  does not return, as for `reserve_memory`). The arguments a host function takes as Rust values
  (`Vec`, `BTreeMap`, `String`, `Bytes`), and the result you read back from a call, are copies:
  a list that holds one large value many times is small in the `Vm` and large as a copy, so the
  copy asks the limit as it is made and fails with the memory-limit error when it does not fit.
- **Write to standard output.** `print` and `io.write` need no capability. The text goes to the
  writer given to `VmBuilder::stdout` or `stdout_shared`, and to the process's own standard output
  if you gave none. A writer given with `stdout` is not `Send`, so thread tasks do not reach it:
  they print to the process's standard output. Give `stdout_shared` when a script may start tasks.
  Nothing else bounds how much a script prints, so put a cap in the writer.
- **Write to standard error.** `io.eprint`, `io.eprintln` and the `log` module need no
  capability, and write to the process's standard error unless the host calls
  `colibri_std::set_stderr` on the main `Vm` (and gives workers `WorkerStd::with_stderr`).
- **Block, and spend no steps.** `wait(3600)`, a `recv` on a channel that nobody will ever write to
  and a `join` on a task that never ends use no budget while they wait. Nothing detects that a
  channel is abandoned, so the run ends when the host cancels it, and not before. A detached task
  that blocks this way keeps its worker thread until the pool stops.
- **Start coroutines.** `go` has no limit but the budget and the memory limit. No setting caps
  how many coroutines or thread tasks a script starts or how many handles it holds open, today.
- **Learn a little about the machine.** `os.args()`, `os.pid()`, `os.platform()` and
  `os.cpu_count()` need no capability, nor do `time.now` and `time.monotonic`, and `rand` is
  seeded from the clock unless the host chooses a seed.

### What the host must still guard

- **Wall-clock time.** The budget counts steps, and a wait costs none. Take `vm.cancel_handle()`
  before the run and cancel from another thread at a deadline, as the first sample does. A host
  function of your own that blocks is not interrupted by a cancel: make it wait on
  `cx.cancel_handle()`.
- **The FFI and host bindings.** Nothing on this page limits them (see the next part).
- **The native stack and the call depth.** `max_call_depth` is 10,000 calls by default and
  `native_stack_budget` is 1 MiB of Rust stack, which fits a default test thread. Past them a
  script panics with "stack overflow", and the engine counts on the thread really having that
  much stack: on a smaller one, lower `native_stack_budget` well under its size, and on a larger
  one raise it only to a little below the thread's size. Loading counts on it too: the parser
  refuses deep nesting (it counts up to 96 levels) and chains of more than 1,000 operators or
  calls, and checking stops with "nested too deeply" when it would use more than
  `native_stack_budget`, so hostile source fails to load instead of overflowing the host's stack.
  The type of an expression, and the type a type alias stands for, may have at most 4,096 parts,
  and checking refuses a larger one ("the type of this expression is too large"), so loading
  takes time in proportion to the source, not to the types it can build.
- **Thread tasks after a run.** Call `vm.shutdown()` or drop the `Vm` after each run of a script
  you do not trust, whether it ended well, failed or was cancelled: the tasks it started may still
  be running.
- **Output volume.** Cap the writers, as the sample does, or send standard error to
  `std::io::sink()`.
- **Threads.** Set `worker_threads` to what you can spare. The 256 temporary threads are on top.
  When you grant a capability, each call that waits on a thread of its own (a file, process, HTTP
  or listen call) can add one more, up to `max_background_operations` (1,024 by default).
- **What you register.** A host function with no `requires` is open to every script. Tag the
  ones that reach outside with `Registration::requires`.

### Which grants defeat any scope

A capability is all or nothing today: `Fs` is the whole file system as the host process sees it,
and `Net` is every address the host can reach. Three grants go further than their name, and
should never be given to a script you do not trust:

- **`Cap::Os`** lets a script start programs (`process.run`, `shell`, `spawn`) with the host's own
  rights, so it can do whatever the host's user can, whatever else you withheld. It also reads and
  changes the environment, and it grants `Clock` too.
- **`Cap::Ffi`** lets a script declare any function of any C library and call it with any
  arguments. A wrong declaration is undefined behaviour in the host process, and a right one can
  do anything the process can.
- **Host bindings**, that is, a Rust function you register or a binding crate (see
  [Rust bindings](rust-bindings.md)), run as your program. Whatever they can do, the script can.

### What each capability grants

`VmBuilder::allow(cap)` grants one. The standard library tags its functions when it registers them,
and a script that uses one that was not granted fails to check.

| Capability | Name | What it opens |
|------------|------|---------------|
| `Cap::Fs` | `fs` | All of `fs`, including `remove_tree`, `symlink` and `rename`, and the files of `fs.File` (`open`, `create`, `open_append`); the file functions of `gzip` (`compress_file`, `decompress_file`) and `zip` (`list_file`, `read_file`, `extract_file`, `create_file`). |
| `Cap::Os` | `os` | All of `process` (`run`, `output`, `status`, `shell`, `spawn` and their variants); `os.env`, `vars`, `set_env`, `unset_env`, `temp_dir`, `exe_path`, `program_dir`, `cwd`, `interrupted` and `exit`; standard input (`io.read_line`, `read_all`, `read_all_bytes`); `term`; `time.sleep`. Implies `Clock`. |
| `Cap::Net` | `net` | `net.listen`, `listen_tls`, `connect`, `connect_tls` and `connect_timeout`, and with them `httpd`; `websocket.connect` and `connect_with` (`ws` and `wss`; the server side, `websocket.accept` and `httpd.websocket`, works on a connection or a request that `net` or `httpd` already gave, so `listen` is what needs `net`); all of `http`. (`httpd` also needs `Clock`; `net.tls_server_files` needs `Fs`.) |
| `Cap::Ffi` | `ffi` | `extern` blocks. |
| `Cap::Clock` | `clock` | `time.unix`, `datetime.now` and `datetime.now_local`. |

Everything else in the standard library needs none: `json`, `toml`, `csv`, `regex`, `str`, `math`,
`rand`, `hash`, `hex`, `base64`, `url`, `path`, `args`, `assets`, `log`, the values of `datetime`
and the in-memory functions of `gzip` and `zip` (which the memory limit bounds). The page of each
function in [the reference](std/README.md) says which capability it needs.

**The HTTP loopback switch is not SSRF protection.** `Client.set_allow_loopback(false)` refuses
requests to loopback and unspecified addresses, also after a redirect and with a proxy set. It
does not block private ranges (`10.0.0.0/8`, `172.16.0.0/12`, `192.168.0.0/16`, `fc00::/7`) or
link-local addresses such as the cloud metadata address `169.254.169.254`. A program that fetches
URLs chosen by someone else must check the address itself, or run where the network does not reach
such hosts. Granting `Net` to a script lets it reach whatever the host can reach.

### A locked-down embedding

This host grants no capability, sets a budget, a memory limit and a call depth, sends output to a
capped buffer and ends a run at a deadline. Each case in `main` is a script that tries to get past
one of them.

```rust
use colibri_runtime as colibri;
use std::alloc::System;
use std::io::Write;
use std::sync::{Arc, Mutex, mpsc};
use std::time::Duration;

// Needed for `memory_limit`.
#[global_allocator]
static ALLOC: colibri::CountingAlloc<System> = colibri::CountingAlloc(System);

/// A writer that keeps the first `room` bytes and throws the rest away.
#[derive(Clone)]
struct Capped {
    room: usize,
    bytes: Arc<Mutex<Vec<u8>>>,
}

impl Write for Capped {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        let mut bytes = self.bytes.lock().unwrap();
        let take = buf.len().min(self.room.saturating_sub(bytes.len()));
        bytes.extend_from_slice(&buf[..take]);
        Ok(buf.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

fn sandbox(out: &Capped) -> colibri::Vm {
    let mut vm = colibri::Vm::builder()
        // No `allow(..)`: no capabilities.
        .instruction_budget(1_000_000)
        .memory_limit(1024 * 1024)
        .max_call_depth(500)
        .worker_threads(2)
        // `stdout_shared`, so that thread tasks write here too.
        .stdout_shared(Box::new(out.clone()))
        .build();
    colibri_std::install(&mut vm).expect("the library registers");
    // `io.eprint` and `log` have no capability: keep them off the host's terminal.
    colibri_std::set_stderr(&mut vm, Box::new(std::io::sink()));
    vm
}

/// Runs `run` and cancels it if it takes longer than `limit`. The watchdog is joined before
/// returning, so a late cancel cannot reach the next run.
fn with_deadline<T>(
    vm: &mut colibri::Vm,
    limit: Duration,
    run: impl FnOnce(&mut colibri::Vm) -> Result<T, colibri::Error>,
) -> Result<T, colibri::Error> {
    let handle = vm.cancel_handle();
    let (done, finished) = mpsc::channel::<()>();
    let watchdog = std::thread::spawn(move || {
        let mut wait = limit;
        // `cancel` is false until the run has started: try again until it has, or has ended.
        while let Err(mpsc::RecvTimeoutError::Timeout) = finished.recv_timeout(wait) {
            if handle.cancel() {
                break;
            }
            wait = Duration::from_millis(10);
        }
    });
    let result = run(vm);
    let _ = done.send(());
    watchdog.join().expect("the watchdog ends");
    result
}

const SCRIPT: &str = r#"
fn greet(name: str) -> str => "hello {name}"

fn spin() {
    while true {
    }
}

fn hog() -> int {
    let xs: List[int] = []
    for i in 0..100_000_000 {
        xs.push(i)
    }
    return xs.len()
}

fn deep(n: int) -> int => deep(n + 1) + 1

fn nap() {
    wait(3600)
}

fn flood() {
    for i in 0..50_000 {
        print("line {i}")
    }
}

fn rounds(n: int) {
    for _ in 0..n {
        let mut i = 0
        while i < 200_000 {
            i += 1
        }
        wait(0)
    }
}

fn ticker() {
    while true {
        wait(0.01)
    }
}

fn start(n: int) {
    if n > 0 {
        go rounds(n)
    } else {
        go ticker()
    }
}
"#;

/// Loads `source` into a `Vm` with the standard library and one capability.
fn load_granted(cap: colibri::Cap, source: &str) -> Result<(), colibri::Error> {
    let mut vm = colibri::Vm::builder().allow(cap).build();
    colibri_std::install(&mut vm)?;
    vm.load_source("main.colibri", source)
}

fn main() -> Result<(), colibri::Error> {
    let out = Capped {
        room: 4096,
        bytes: Default::default(),
    };
    let mut vm = sandbox(&out);
    vm.load_source("main.colibri", SCRIPT)?;
    let secs = |n| Duration::from_secs(n);
    let millis = |n| Duration::from_millis(n);

    // Well-behaved code runs.
    let greet = vm.get_fn::<(&str,), String>("greet")?;
    assert_eq!(greet.call(&mut vm, ("ana",))?, "hello ana");

    // A loop that never ends: the budget.
    let spin = vm.get_fn::<(), ()>("spin")?;
    let r = with_deadline(&mut vm, secs(30), |vm| spin.call(vm, ()));
    assert!(
        matches!(r, Err(colibri::Error::BudgetExhausted { .. })),
        "{r:?}"
    );

    // A list that grows: the memory limit.
    let hog = vm.get_fn::<(), i64>("hog")?;
    let r = with_deadline(&mut vm, secs(30), |vm| hog.call(vm, ()));
    assert!(
        matches!(r, Err(colibri::Error::MemoryLimit { .. })),
        "{r:?}"
    );

    // Recursion: the call depth.
    let deep = vm.get_fn::<(i64,), i64>("deep")?;
    let r = with_deadline(&mut vm, secs(30), |vm| deep.call(vm, (0,)));
    assert!(
        matches!(&r, Err(colibri::Error::Panic { message, .. }) if message.contains("500")),
        "{r:?}"
    );

    // A wait costs no steps: only the deadline ends it.
    let nap = vm.get_fn::<(), ()>("nap")?;
    let r = with_deadline(&mut vm, millis(100), |vm| nap.call(vm, ()));
    assert!(matches!(r, Err(colibri::Error::Cancelled { .. })), "{r:?}");

    // A coroutine gets a fresh budget at each resumption: ten rounds of work, each well under
    // the budget, finish although together they are more than it.
    let start = vm.get_fn::<(i64,), ()>("start")?;
    start.call(&mut vm, (10,))?;
    with_deadline(&mut vm, secs(30), |vm| vm.run_event_loop())?;

    // So one that loops and waits never runs out: only the deadline ends it.
    start.call(&mut vm, (0,))?;
    let r = with_deadline(&mut vm, millis(100), |vm| vm.run_event_loop());
    assert!(matches!(r, Err(colibri::Error::Cancelled { .. })), "{r:?}");
    vm.cancel_coroutines();

    // Output: all of it is printed, and the writer keeps what fits.
    let flood = vm.get_fn::<(), ()>("flood")?;
    with_deadline(&mut vm, secs(30), |vm| flood.call(vm, ()))?;
    assert_eq!(out.bytes.lock().unwrap().len(), 4096);

    // Anything that reaches outside does not even load, and loads once its capability is given.
    use colibri::Cap;
    let reaching_out = [
        (Cap::Fs, "import fs\nfn f() -> bool => fs.exists(\"/\")\n"),
        (
            Cap::Os,
            "import process\nfn f() -> bool => process.shell(\"id\").is_ok()\n",
        ),
        (
            Cap::Os,
            "import os\nfn f() -> bool => os.env(\"HOME\").is_some()\n",
        ),
        (
            Cap::Net,
            "import http\nfn f() -> bool => http.get(\"http://example.com\").is_ok()\n",
        ),
        (
            Cap::Net,
            "import net\nfn f() -> bool => net.listen(\"127.0.0.1:0\").is_ok()\n",
        ),
    ];
    for (cap, source) in reaching_out {
        let mut locked = sandbox(&out);
        let denied = locked.load_source("main.colibri", source);
        assert!(
            matches!(denied, Err(colibri::Error::Compile(_))),
            "{source}"
        );
        load_granted(cap, source)?;
    }
    // `extern` blocks are refused without `Cap::Ffi` (granting it would load a C library).
    let ffi = "@link(\"m\")\nextern \"C\" {\n    fn cos(x: float) -> float\n}\nfn f() -> float => cos(0.0)\n";
    assert!(matches!(
        sandbox(&out).load_source("main.colibri", ffi),
        Err(colibri::Error::Compile(_))
    ));
    Ok(())
}
```

The deadline is the host's job. The watchdog tries again until the run has started, because a
cancel made before it does nothing, and it is joined before `with_deadline` returns, so that a
late cancel cannot reach the next run. Neither a cancel nor the end of a run stops thread tasks,
so a host that runs scripts for strangers calls `vm.shutdown()` or drops the `Vm` after each run.

A budget bounds one entry, not a program, because a thread task has a budget of its own. This
script does 400,000 loop trips in tasks, in a `Vm` whose budget cannot pay for 400,000 trips in
one entry:

```rust
use colibri_runtime as colibri;
use std::alloc::System;

#[global_allocator]
static ALLOC: colibri::CountingAlloc<System> = colibri::CountingAlloc(System);

const SCRIPT: &str = r#"
fn count(n: int) -> int {
    let mut i = 0
    while i < n {
        i += 1
    }
    return i
}

fn alone() -> int => count(400_000)

fn in_tasks() -> int {
    let tasks: List[Task[int]] = []
    for _ in 0..8 {
        tasks.push(task.run(fn() => count(50_000)))
    }
    let mut total = 0
    for t in tasks {
        total += t.join() or 0
    }
    return total
}
"#;

fn main() -> Result<(), colibri::Error> {
    let mut vm = colibri::Vm::builder()
        .instruction_budget(200_000)
        .memory_limit(8 * 1024 * 1024)
        .worker_threads(2)
        .build();
    vm.load_source("main.colibri", SCRIPT)?;
    let alone = vm.get_fn::<(), i64>("alone")?;
    assert!(matches!(
        alone.call(&mut vm, ()),
        Err(colibri::Error::BudgetExhausted { .. })
    ));
    let in_tasks = vm.get_fn::<(), i64>("in_tasks")?;
    assert_eq!(in_tasks.call(&mut vm, ())?, 400_000);
    Ok(())
}
```

## An interactive console

`colibri repl` keeps a session between entries: declarations and `let` bindings stay defined, an
expression entry shows its value and type. A host that has a
console of its own (an editor pane, a debug window) gets the same session from `colibri::Repl`
instead of porting it. `Repl::new(vm)` starts a session on a `Vm` (build the `Vm` with the host
functions and modules the console should reach), and `eval(entry)` runs one entry:

- an entry that is one expression gives `Some("= 3 : int")`; any other entry gives `None`;
- an error comes back as a `ReplError` whose `rendered()` text (and `Display`) is the rendered
  diagnostics, pointing into what was typed: its `<repl>:L:C` is the place `span()` gives and its snippet is a line of your entry, with the hints (so you can show it as it is); a panic shows the places of the entry too, and a place in code of an earlier entry is `<session>:L:C` (a place in the program the session builds from all the entries: not text you can show, and it moves from entry to entry). To point at the entry in your own UI, it also has
  `kind()` (`Incomplete`, `Syntax`, `Check`, `Runtime` or `Cancelled`, a `#[non_exhaustive]`
  enum: an entry that is not whole yet, text that does not parse, a refusal of the checker, a
  failure while it ran, a run the host cancelled), `message()` (the first error's message, one
  line, with no place or prefix) and `span()` (`Some((line, column))`, both 1-based and in the
  text you passed, or `None` when the error is not at a place of it). A host that stops a run
  itself, between steps, reports the engine's own error with `Error::cancelled()`. An entry runs top to bottom in pieces (a `let` that follows a statement starts a new
  one, so that it sees what the statement did), and a failure stops it there: the pieces before
  keep what they defined and did, and only the failing piece is dropped;
- warnings are in `ReplOutput::notes` and come first in `eval`'s text; `set_warning_sink` gets them
  as soon as they are found, before the entry runs, which is how `colibri repl` orders its output;
- coroutines that are due do not run inside `eval`: call `run_due()` after each entry (or on a
  timer), once you have shown the value. A coroutine that panics comes back as its error;
- `eval_full` gives the value in parts (`ReplValue { value, ty }`) and the warnings of the entry;
- `Repl::is_complete(text)` says whether the text typed so far is a whole entry, for a console
  that reads line by line and keeps reading while a bracket, a string or a trailing operator is
  open (`colibri repl` also submits on an empty line);
- `type_of(expr)`, `load(source)`, `reset()` and `run_event_loop()` are `:type`, `:load`, `:reset`
  and `:run`. Reading lines, history and the `:commands` are yours: nothing is printed by the
  `Repl`, and what the script `print`s goes where the `Vm`'s `stdout` goes.

`run_due` runs the coroutines that are due on the `Vm`'s clock since the previous call, so a
`wait` started in one entry advances later. A `Repl` is not `Send`, and the `Vm` it holds must not
be given `session_*` calls by hand (`reset` starts over).

```rust
use colibri_runtime as colibri;

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let mut vm = colibri::Vm::builder().build();
    vm.register_fn("host_answer", || 42i64)?;
    let mut repl = colibri::Repl::new(vm)?;

    assert_eq!(repl.eval("let x = host_answer()")?, None);
    assert_eq!(repl.eval("x + 1")?.as_deref(), Some("= 43 : int"));

    // A line that leaves a bracket open continues on the next one.
    assert!(!colibri::Repl::is_complete("fn twice(n: int) -> int {"));
    repl.eval("fn twice(n: int) -> int {\n  return n * 2\n}")?;
    assert_eq!(repl.eval("twice(x)")?.as_deref(), Some("= 84 : int"));

    // An error leaves what was defined before it alone.
    assert!(repl.eval("x + \"a\"").is_err());
    assert_eq!(repl.eval("x")?.as_deref(), Some("= 42 : int"));
    Ok(())
}
```

## Interface files

`colibri check` and the editor know nothing of the functions you registered, so a script that calls
`double(21)` fails to check outside your program. The interface file fixes that: `vm.interface_text()`
describes everything that was registered, as a `.cbi` text in Colibri's own syntax, and
`vm.write_interface(path)` writes it (and does nothing if the file is already current, so it can run
on every start). `colibri check --interface host.cbi script.colibri` and the language server then
check scripts against it. `vm.verify_interface(path)` is the test that fails when the registrations
change and the committed file was not updated.

```rust
use colibri_runtime as colibri;

fn main() -> Result<(), colibri::Error> {
    let mut vm = colibri::Vm::builder().build();
    vm.register_fn_named("scale", ["factor", "value"], |f: f64, v: f64| f * v)?;
    let text = vm.interface_text();
    assert!(text.contains("fn scale(factor: float, value: float) -> float"), "{text}");
    Ok(())
}
```

## Completions and diagnostics in your own editor

A host that shows Colibri code (a notes app, a console with its own input box) can ask the
language server's analysis directly, without running the protocol over an in-memory connection.
The `colibri-lsp` crate has `colibri_lsp::Analysis`: `Analysis::new(Options::new()
.interface_text(vm.interface_text()))` takes the host's interfaces (the same `.cbi` text that
[`colibri check --interface`](#interface-files) and the server's `initializationOptions` take;
`interface_file(path)` reads one from disk, and a host module has its own text,
`vm.module("physics").interface_text()`), and then `diagnostics(source)`, `hover(source, offset)`,
`definition(source, offset)` and `completions(source, offset)` answer about a source text that
is checked as one script. The last text is kept, so the four questions about one text check it
once. `interface_problems()` lists interfaces that could not be read.

Offsets are **byte offsets into the UTF-8 source** everywhere, in and out (an offset inside a
character is moved back to its start). `position_of(source, offset)` and `offset_at(source, line,
column)` convert to and from the zero-based line and UTF-16 column the protocol and most editor
widgets count. The results are plain Rust types (`Diagnostic`, `Hover`, `Completion`) with no protocol type in
them. `colibri lsp` uses the same functions.

A `Completion` has the `label` shown in the list, the `kind` (the protocol's kinds, `Constant` and
`Value` among them, so icons match an editor's), the `detail`, `sort_text`, `deprecated`, and
`insert_text` with `insert_format` (`PlainText` or `Snippet`) for the text to insert when it is not
the label (`None` means the label; the server offers plain names today, so it is `None` until it
offers more). An `Analysis` is `Send`: make it on one thread and use it on another (not at the
same time), or keep it behind a `Mutex`. Checking recurses with the nesting of the source and
counts the native stack it uses: it stops with a diagnostic at `Options::stack_budget` (1 MiB by
default). That fits a thread Rust spawns (2 MiB) and the main thread on Linux and macOS (8 MiB);
the main thread on Windows has 1 MiB in all, and a thread made outside Rust can have less (512 KiB
on macOS), so there lower the budget well under what the thread has, or check on a thread of your
own. To check deeper programs raise the budget and run on a thread with that much stack to spare
(`colibri` checks on a 256 MiB thread with a 240 MiB budget).

## Running a script's tests from the host

A script's `test "name" { ... }` blocks are skipped when it runs, and `colibri test` cannot know
your host functions. A host runs them itself: `vm.load_tests(path)` loads a file or a folder with
its tests, `vm.tests()` lists them, and `vm.run_test(id)` runs one and gives its result. Module state
starts fresh for each test, and `vm.on_test_start(hook)` is where the host puts its own state back
before each one. `examples/host_jobs` does exactly that, and runs its scripts' tests in its own
test suite.

```rust
use colibri_runtime as colibri;

fn main() -> Result<(), colibri::Error> {
    let dir = std::env::temp_dir().join(format!("colibri-embedding-guide-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let file = dir.join("rules.colibri");
    std::fs::write(
        &file,
        r#"
test "double" {
    assert_eq(double(4), 8)
}

test "a wrong expectation" {
    assert_eq(double(4), 9)
}
"#,
    )
    .unwrap();

    let mut vm = colibri::Vm::builder().build();
    vm.register_fn("double", |x: i64| x * 2)?;
    vm.load_tests(&file)?;
    let mut passed = 0;
    let mut failed = 0;
    for test in vm.tests() {
        match vm.run_test(test.id) {
            Ok(()) => passed += 1,
            Err(_) => failed += 1,
        }
    }
    assert_eq!((passed, failed), (1, 1));
    std::fs::remove_dir_all(&dir).unwrap();
    Ok(())
}
```

## A library that carries its program

`colibri build --lib --runner LIB` writes a shared library (a plugin, say) with a program packed
after the code of `LIB`, a library you built that embeds `colibri-runtime` (see
[Building](tools.md#building-build)). The library finds its program at
run time with the crate `colibri-pack`, which is the format of the pack and its reader and needs
nothing of the `colibri` tool: no `colibri-lang`, so none of the language server, the debugger or the
command line, and none of the engine's default features either (no libffi, no C compiler step).

```toml
[dependencies]
colibri-pack = "0.1"
# `activate` only if the plugin hands object graphs to compiled `@realtime` code (see above)
colibri-runtime = { version = "0.1", default-features = false, features = ["activate"] }

[lib]
crate-type = ["cdylib"]
```

There are three ways to say which file holds the pack, all of them returning the `Pack` and the open
file that its assets are read from (`None` when the file has no pack, an error when it has a damaged
one or one of another format version):

- `colibri_pack::read_path(path)`: a path you were given. A plugin host gives the path of the
  library to the plugin when it initialises it; this is the way, and it works on every system.
- `colibri_pack::read_this_library()`: the library this code is linked into, found with `dladdr`
  (Linux and macOS). Use it when nothing tells the library where it is. The path is the one the
  loader opened the library with, so it is relative to the folder the process was in when a library
  was opened by a relative name. On Windows this is not written yet (it will use
  `GetModuleHandleExW`), and says so: use `read_path`.
- `colibri_pack::read_own()`: the running executable, as a built `colibri` program does.

Then `pack.file_system()` gives the files of the program, and `Vm::load_from` loads them:

```text
let (pack, _assets) = colibri_pack::read_path(path)?.ok_or("no program")?;
let (fs, start) = pack.file_system();
let mut vm = Vm::builder().thread_free().build_cfg(pack.cfg.clone()).build();
match &start {
    Start::File(file) => vm.load_from(&fs, Entry::File(Path::new(file)))?,
    Start::Package(dir) => vm.load_from(&fs, Entry::Package(Path::new(dir)))?,
}
vm.run_main()?;
```

`crates/colibri-lib-fixture` is a complete library that does this (about fifty lines); its tests pack
a program into it with `colibri build --lib`, load the result with `dlopen`, run the program from
the library by path and by `dladdr`, and check with `cargo metadata` that `colibri-lang` is not in
its dependency tree.

For `colibri build --runner` to take the library it must hold the version marker: call
`colibri_pack::marker::own_version()` from a function the library exports (the linker drops a static
that nothing reads), and for a package with Rust bindings the bindings marker that `colibri bindings`
puts in a project runner. A signature (Authenticode, `codesign`) goes on after the pack is appended.
A Windows library signed with Authenticode is not read yet: the certificate table follows the data,
and the reader looks at the end of the file.

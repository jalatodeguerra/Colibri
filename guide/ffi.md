# Calling C libraries

A Colibri program can call functions in a C library, such as `libm`, the C library itself, or
one of your own, without writing any Rust or C glue. You declare the functions in an `extern "C"`
block, and call them like any other function. This page covers the declarations, how types cross, and
the `unsafe` block that raw pointers need. The web build does not have `extern` blocks.

- [Declaring functions](#declaring-functions)
- [Types that cross](#types-that-cross)
- [Structs by value](#structs-by-value)
- [Pointers and `unsafe`](#pointers-and-unsafe)
- [Packages and permission](#packages-and-permission)

A word of caution first. The compiler checks that a call matches your declaration. It cannot check
that your declaration matches the C function, and a wrong one is undefined behaviour, as it is in C.
The samples on this page are checked and formatted but not run by the guide's tests, because the
libraries they load are named differently on each operating system.

## Declaring functions

`@link("name")` before an `extern "C"` block says which library the functions come from (`"m"` is
`libm`, `"c"` the C library). The functions have no body, and the block can list as many as you like.

```colibri,no-run
@link("m")
extern "C" {
    fn cos(x: float) -> float
    fn hypot(x: float, y: float) -> float
    fn sqrtf(x: f32) -> f32
}

fn main() {
    print(cos(0.0))
    print(hypot(3.0, 4.0))
    print(sqrtf(16.0))
}
```

This prints `1.0`, `5.0` and `4.0`. A foreign function is called like a Colibri one, and a call
into C may block the thread it is on, so a coroutine that makes one holds everything else up while
it runs.

A function with a variable argument list (`printf`, `open`, `fcntl`) must not be declared: a call
goes through a fixed signature, and for a variadic function that is a different call on some
systems (on Apple's arm64 the variable arguments go on the stack, where a fixed call does not put
them). It may seem to work on another system and not on that one. Write a small C wrapper with
fixed parameters (`int say(const char *s)`) and declare that.

## Types that cross

| In Colibri | In C |
|------------|------|
| `i8` `i16` `i32` `i64` `u8` `u16` `u32` `u64`, `int` | the integer of that size (`int` is a 64-bit `long long`) |
| `float`, `f32` | `double`, `float` |
| `cstr` | a NUL-terminated `char *` |
| `ptr[T]` | `T *` |
| a `@repr(C)` struct | a struct, passed by value |
| `vec2`, `vec3`, `ivec4` and the like (`import vec`) | `n` consecutive `float` or `int32_t` |

A `str` passed where `cstr` is wanted is copied into a C string for the call, and a `cstr` that C
returns is copied back into a `str`, so neither side ever holds the other's memory. A `cstr?` result
is `none` when C returned `NULL`.

```colibri,no-run
@link("c")
extern "C" {
    fn strlen(s: cstr) -> u64
    fn getenv(name: cstr) -> cstr?
}

fn main() {
    print(strlen("héllo")) // bytes, not characters: 6
    print(getenv("HOME") or "no home")
}
```

## Structs by value

A struct marked `@repr(C)` has the layout C gives it, and can be passed to a C function and
returned from one by value. All its fields must be types that cross, and it cannot be generic. A
`class` cannot be `@repr(C)`.

```colibri,no-run
@repr(C)
struct DivT {
    quot: i32
    rem: i32
}

@link("c")
extern "C" {
    fn div(num: i32, den: i32) -> DivT
}

fn main() {
    let d = div(17, 5)
    print("{d.quot} {d.rem}")
    print(size_of[DivT]())
}
```

This prints `3 2` and `8`. `size_of[T]()` and `align_of[T]()` tell you the C size and alignment of
a type that crosses.

## Pointers and `unsafe`

C hands out raw memory, and a `ptr[T]` is how you hold it. You may pass a pointer around, store it,
compare it with `==` and read its address with `addr()` in ordinary code. Reading or writing through
it, offsetting it and casting it are what can go wrong, so those need an `unsafe` block, and
nothing in one is checked beyond the types. Freeing the memory is your job: a pointer is not
reference counted.

```colibri,no-run
@link("c")
extern "C" {
    fn malloc(size: u64) -> ptr[u8]
    fn free(p: ptr[u8])
}

fn main() {
    let p = malloc(8)
    print(p.addr() != 0)
    unsafe {
        p.write(42)
        p.offset(1).write(43)
        print(p.read() + p.offset(1).read())
    }
    free(p)
}
```

The methods are `read()`, `write(v)`, `offset(n)` (in elements of `T`), `cast[U]()` and `addr()`.
A closure inside an `unsafe` block is not itself unsafe, so it cannot use a pointer.

## Packages and permission

A single script may use `extern`. A **package** has to say so in its manifest, so that a reader
of `colibri.toml` can see that the code reaches outside the language:

```toml
[package]
name = "app"
ffi = true
```

Without it, a package with an `extern` block does not check. A git dependency that declares
`ffi = true` is refused unless the root package lists it in `allow-ffi = ["name"]`, because a
dependency is code that runs with your program's permissions (see
[packages](packages.md#dependencies-from-git)). An embedding host decides too: a `Vm` runs
`extern` blocks only when the host granted `Cap::Ffi` (see [embedding](embedding.md#capabilities)).

To use a Rust crate instead of a C library, see [Rust bindings](rust-bindings.md); it needs no
`unsafe` and no declarations to keep in step.

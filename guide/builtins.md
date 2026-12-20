# Built-in types and functions

The types and functions on this page need no `import`. The [standard library
reference](std/README.md) covers the modules you import. In the tables, `T` is the element type,
`K` and `V` are the key and value types of a map, and `U` is a type the method picks for itself.
An optional result, `T?`, is `none` when there is nothing to return.

- [Functions you can always call](#functions-you-can-always-call)
- [Numbers](#numbers)
- [`str`](#str)
- [`StrBuilder`](#strbuilder)
- [`List[T]`](#listt)
- [`Map[K, V]`](#mapk-v)
- [`Set[T]`](#sett)
- [Ranges](#ranges)
- [`Bytes` and `BytesBuilder`](#bytes-and-bytesbuilder)
- [`Buffer[T]`](#buffert)
- [`Slice[T]` and `SliceMut[T]`](#slicet-and-slicemutt)
- [`Atomic[T]` and `ParamValues`](#atomict-and-paramvalues)
- [`Ring[T]`](#ringt)
- [`BufferSlot[T]`](#bufferslott)
- [`@realtime`: code for an audio thread](#realtime-code-for-an-audio-thread)
- [Optionals, `Result` and `Error`](#optionals-result-and-error)
- [`Coroutine`, `CoGroup` and `Signal`](#coroutine-cogroup-and-signal)
- [`Task`](#task)
- [`Channel`](#channel)
- [`Shared`](#shared)
- [`Mutex`](#mutex)

## Functions you can always call

| Function | What it does |
|----------|--------------|
| `print(value)` | writes the value, shown as text, and a newline to standard output |
| `panic(message) -> !` | ends the program (or the test) with a message and a stack trace; a panic in a coroutine ends the program too, unless a `join_result` receives it |
| `assert(condition)`, `assert(condition, message)` | panics when the condition is false |
| `assert_eq(left, right)` | panics when the two are not equal, and shows both |
| `assert_ne(left, right)`, `assert_ne(left, right, message)` | panics when the two are equal, and shows both |
| `assert_ok(result) -> T`, `assert_ok(result, message) -> T` | returns the value of an `ok` `Result`, or panics with the error |
| `assert_err(result) -> E`, `assert_err(result, message) -> E` | returns the error of an `err` `Result`, or panics with the value |
| `assert_panics(f) -> str`, `assert_panics(f, message) -> str` | runs the function `f` and panics when it does not panic; returns the message of the panic it caused |
| `assert_near(actual, expected)`, `assert_near(actual, expected, eps, message)` | panics when two `float` values differ by more than `eps` (default `0.000001`) or either is `NaN` |
| `compare(a, b) -> int` | -1, 0 or 1 for two values of an ordered type (tuples work too) |
| `error(message) -> Error` | an `Error` made from a message |
| `some(x)`, `none`, `ok(x)`, `err(e)` | the cases of `T?` and `Result` |
| `int(x)`, `float(x)`, `u8(x)`, `i32(x)`, `f32(x)`, ... | convert between number types |
| `wait(seconds)` | pause the coroutine, or the program when called in `main` |
| `wait_real(seconds)`, `wait_until(condition)`, `wait_for(signal)` | pause a coroutine; they panic when not called from a coroutine started with `go`, `main` included |
| `Map[K, V]()`, `Set[T]()`, `Buffer[T](n)`, `StrBuilder()`, `BytesBuilder()`, `Bytes(list)`, `CoGroup()`, `Signal()` | make a value of a built-in type |

A function of your own at the top level with the name `assert_ne`, `assert_ok`, `assert_err`, `assert_panics`, `assert_near`, `compare` or `error` takes the place of that one in your program (there is no "defined more than once" error). `print`, `panic`, `assert`, `assert_eq`, `wait`, `wait_until`, `wait_real` and `wait_for` cannot be redefined.

```colibri
fn main() {
    assert(1 < 2)
    assert_eq(1 + 1, 2)
    assert_ne(1, 2)
    assert_near(0.1 + 0.2, 0.3)
    assert_panics(fn() { panic("boom") })
    let r_ok: Result[int, str] = ok(42)
    let r_err: Result[int, str] = err("nope")
    print(assert_ok(r_ok))
    print(assert_err(r_err))
    print(compare(1, 2))
    print(compare("b", "a"))
    print(compare((1, "z"), (1, "a")))
    let e = error("bad input").context("while testing")
    print(e)
}
```

```output
42
nope
-1
1
1
while testing: bad input
```

## Numbers

A number type's name converts to it: `int(3.9)` is `3`, and `u8(n)` panics when `n` does not fit.
`T.MAX` and `T.MIN` are the limits of an integer type, and `float.INFINITY`, `float.NAN` and
`float.EPSILON` exist. The module [`math`](std/math.md) has the rest of the maths.

| Method | On | What it does |
|--------|----|--------------|
| `abs()` | signed integers, floats | absolute value (panics for the smallest integer) |
| `min(other)`, `max(other)` | all numbers | the smaller or the larger of the two; for floats, a `nan` operand is ignored (`nan` only when both are), and for `0.0` and `-0.0` `min` gives `-0.0` and `max` gives `0.0`, in either order |
| `clamp(lo, hi)` | all numbers | `self` clamped between `lo` and `hi` (panics if `lo > hi` or either bound is `NaN`) |
| `pow(exp: int)` | integers | power; panics on overflow |
| `wrapping_add(o)`, `wrapping_sub(o)`, `wrapping_mul(o)` | integers | wrap around instead of panicking |
| `saturating_add(o)`, `saturating_sub(o)`, `saturating_mul(o)` | integers | stop at the limit |
| `checked_add(o)`, `checked_sub(o)`, `checked_mul(o)`, `checked_div(o)` | integers | `T?`, `none` on overflow or division by zero |
| `sqrt()`, `floor()`, `ceil()`, `trunc()`, `round()` | floats | `floor`, `ceil` and `trunc` are exact and keep the sign of a zero (`(-0.5).ceil()` is `-0.0`); `trunc` drops the fraction (toward zero); `round` rounds half away from zero |
| `sin()`, `cos()`, `tan()`, `asin()`, `acos()`, `atan()`, `sinh()`, `cosh()`, `tanh()`, `exp()`, `exp2()`, `ln()`, `log2()`, `log10()`, `cbrt()` | `float` | the function of the same name in [`math`](std/math.md) (radians); there are no `f32` versions: write `float(x).sin()` |
| `atan2(x)`, `pow(y)`, `hypot(y)` | `float` | `y.atan2(x)` is `math.atan2(y, x)`, `x.pow(y)` is `math.pow(x, y)` |
| `is_nan()` | floats | whether the value is not a number |
| `to_str()` | all numbers, `char`, `bool` | the text `"{x}"` gives, as a `str`: `42.to_str()` is `"42"` |

```colibri
fn main() {
    print(2.pow(10))
    print((-3).abs())
    print(u8(250).saturating_add(10))
    print(u8(250).wrapping_add(10))
    print(int.MAX.checked_add(1))
    print((2.5).round())
    print(float.NAN.is_nan())
    print(7.min(9))
    print(15.clamp(0, 10))
    print(3.5.clamp(0.0, 2.5))
    print([1, 2, 3].map(fn(n) => n.to_str()).join("+"))
}
```

```output
1024
3
255
4
none
3.0
true
7
10
2.5
1+2+3
```

The functions that are not exact arithmetic (`sin`, `exp`, `ln`, `pow`, ...) are computed by the
pure Rust `libm` crate, not by the C library of the machine, in the interpreter and in compiled
code alike: a program prints the same digits on every system. `math.sin(x)` and `x.sin()` are the
same operation, one VM instruction that neither allocates nor calls the host.

```colibri
import math

fn main() {
    let x = 0.5
    print(math.sin(x) == x.sin())
    print(2.0.pow(10.0))
    print(1.0.atan2(1.0))
    print((-0.5).trunc())
    print((-2.5).round())
    print(float.NAN.min(1.0))
}
```

```output
true
1024.0
0.7853981633974483
-0.0
-3.0
1.0
```

## `str`

A `str` is immutable UTF-8 text. Indexes and lengths count bytes, and `s[a..b]` slices by bytes
(it panics inside a character).

| Method | What it does |
|--------|--------------|
| `len()`, `is_empty()` | the length in bytes, and whether it is 0 |
| `chars()`, `bytes()` | iterators over the characters and over the bytes |
| `contains(sub)`, `starts_with(prefix)`, `ends_with(suffix)` | tests |
| `is_ascii()` | whether every byte is ASCII (true for the empty string) |
| `char_count()` | the number of characters, `int`; `len()` counts bytes |
| `find(sub)`, `rfind(sub)` | the byte index of the first or last match, `int?` |
| `find_from(sub, start)` | like `find`, from byte `start` on; the index counts from the start of the whole string. `none` when `start` is negative, past the end or inside a character |
| `is_char_boundary(i)` | whether byte `i` is at the start of a character, or is `0` or `len()`; `false` for a negative `i` or one past the end |
| `get(range)` | `s[a..b]` as `str?` for a range value (`s.get(1..3)`): `none` instead of a panic when an end is out of range, the range is backwards, or an end is inside a character |
| `split(sep)` | `List[str]` |
| `split_once(sep)`, `rsplit_once(sep)` | `(str, str)?`, split at the first or last `sep` |
| `trim()`, `trim_start()`, `trim_end()` | a new string without the white space around, at the start or at the end |
| `trim_matches(chars)`, `trim_start_matches(chars)`, `trim_end_matches(chars)` | a new string without any leading or trailing character that appears in `chars` |
| `to_upper()`, `to_lower()` | a new string |
| `strip_prefix(prefix)`, `strip_suffix(suffix)` | the text without `prefix` at its start (or `suffix` at its end), `str?`; `none` when it does not have it |
| `repeat(times)` | the text written `times` times; a negative count is a panic |
| `lines()` | `List[str]`, split at `\n` or `\r\n`; no empty piece after a final line end |
| `replace(from, to)` | a new string with every match replaced |
| `pad_left(width)`, `pad_right(width)` | pad with spaces to a width |
| `pad_left_with(width, fill)`, `pad_right_with(width, fill)` | pad with a `char` |
| `display_width()` | the columns the text takes in a terminal, `int` (see below) |
| `graphemes()` | `List[str]`: the extended grapheme clusters, what a person counts as one letter |
| `strip_ansi()` | the text without its terminal escape sequences |
| `truncate_width(width, ellipsis: "…")` | at most `width` columns, ending in `ellipsis` where text was cut |
| `to_bytes()` | the UTF-8 bytes, as `Bytes` |

The module [`str`](std/str.md) adds `parse_int`, `parse_float`, `parse_bool`, `ord` and `chr`;
parsing stays in the module: `str.parse_int("12")`. It still has `trim_start`, `trim_end`,
`strip_prefix`, `strip_suffix`, `repeat` and `lines` as functions too, for code written before they
were methods.

A `char` is one Unicode scalar value, and has these methods:

| Method | What it does |
|--------|--------------|
| `is_alphabetic()`, `is_alphanumeric()` | a letter of any script, or a letter or a number |
| `is_numeric()` | any Unicode number (`'٣'`, `'½'`, `'7'`) |
| `is_digit()` | one of `'0'` to `'9'` only: the test to use before reading a number |
| `is_whitespace()` | Unicode white space, including the no-break space |
| `is_uppercase()`, `is_lowercase()` | the case of a letter |
| `is_ascii()` | the code point is below 128 |
| `to_upper()`, `to_lower()` | the character in the other case, as a `str`, because it may take more than one character (`'ß'.to_upper()` is `"SS"`) |
| `to_str()` | the character as a one-character `str` |

To go between a `char` and its number (its Unicode code point), use
`str.ord(c) -> int` and `str.chr(code) -> char?`; `chr` gives `none` for a number that is not a
Unicode scalar value (negative, a surrogate in `0xD800..0xDFFF`, or past `0x10FFFF`).

```colibri
import str

fn main() {
    print(str.ord('a'))
    print(str.chr(98))
    print(str.chr(0xD800))
    for c in "abc".chars() {
        print(str.ord(c) - str.ord('a'))
    }
    print('é'.is_alphabetic())
    print('—'.is_alphanumeric())
    print("héllo".chars().filter(fn(c) => c.is_alphabetic()).count())
    print('ß'.to_upper())
}
```

```output
97
some('b')
none
0
1
2
true
false
5
SS
```

```colibri
fn main() {
    let s = "a-b-c"
    print(s.split("-"))
    print(s.split_once("-"))
    print(s.rsplit_once("-"))
    print(s.find("b"))
    print(s.replace("-", "+"))
    print("x".pad_left_with(3, '0'))
    print("héllo".len())
    print("  hi ".trim().to_upper())
    print(s.starts_with("a-"))
    print("///hi///".trim_matches("/"))
    print("///hi///".trim_start_matches("/"))
    print("///hi///".trim_end_matches("/"))
}
```

```output
["a", "b", "c"]
some(("a", "b-c"))
some(("a-b", "c"))
some(2)
a+b+c
00x
6
HI
true
hi
hi///
///hi
```

### Text in a terminal

`len()` counts bytes and `char_count()` counts characters, and neither is how wide a line looks:
Chinese, Japanese and Korean characters and most emoji take two columns, a combining accent or a
zero-width joiner takes none, and an emoji made of several characters (a flag, a family, a skin
tone) is one two-column cluster. `display_width()` follows Unicode's rules for that (the
`unicode-width` tables, with ambiguous characters one column wide, as outside East Asian contexts).
Escape sequences that colour or move the cursor (CSI such as `ESC [ 31 m`, OSC such as hyperlinks
that end in BEL or `ESC \`, and the other `ESC` sequences) take no columns, and neither do the other
control characters: a tab or a newline has no width of its own, because where it moves the cursor
depends on the terminal.

`graphemes()` splits at extended grapheme cluster boundaries (UAX #29), so a base letter keeps its
accents and an emoji sequence stays whole. `strip_ansi()` takes the escape sequences out and leaves
the rest, tabs and newlines included.

`truncate_width(width)` keeps the text if it fits and otherwise cuts it so that the result, with
the ellipsis, is at most `width` columns. It never cuts a cluster in two, so it may stop a column
early before a wide character. The ellipsis is `…` unless you pass another (`ellipsis: "..."`); one
that is wider than `width` is left out, and the text is cut to `width` alone. Escape sequences are
kept whole: those before the cut stay where they are, and those after it follow the ellipsis, so
text that was coloured is also reset. A negative width is a panic.

```colibri
fn main() {
    let line = "日本語のテキスト"
    print("{line.len()} bytes, {line.char_count()} characters, {line.display_width()} columns")
    print(line.truncate_width(9))
    print("hello world".truncate_width(8, ellipsis: "..."))
    let flag = "🇺🇸 ok"
    print("{flag.graphemes()} {flag.display_width()}")
    let coloured = "\u{1b}[31mred and blue\u{1b}[0m"
    print("{coloured.display_width()} {coloured.strip_ansi()}")
    print(coloured.truncate_width(6).strip_ansi())
}
```

```output
24 bytes, 8 characters, 16 columns
日本語の…
hello...
["🇺🇸", " ", "o", "k"] 5
12 red and blue
red a…
```

## `StrBuilder`

Builds text without copying it at every step. It is a reference type, like a list.

| Method | What it does |
|--------|--------------|
| `push(s)`, `push_char(c)` | append a string or a character |
| `write(value)` | append anything that can be shown |
| `len()`, `is_empty()`, `clear()` | size and reset |
| `to_str()` | the text |

```colibri
fn main() {
    let b = StrBuilder()
    b.push("a")
    b.push_char('b')
    b.write(42)
    print(b.to_str())
    print(b.len())
}
```

```output
ab42
4
```

## `List[T]`

A growable array. Assigning a list shares it. `xs[i]` panics when `i` is out of range. A few
methods need something of `T`: `sort`, `min`, `max` need `Ord`, `contains`, `index_of` and
`dedup` need `Eq`, `sum` needs numbers and `join` needs strings or characters.

| Method | What it does |
|--------|--------------|
| `len()`, `is_empty()`, `clear()` | size and reset |
| `push(item)`, `pop() -> T?` | add or take the last element |
| `insert(index, item)`, `remove(index) -> T` | add or take at a position |
| `extend(other)` | append another list |
| `first() -> T?`, `last() -> T?`, `get(index) -> T?` | safe reads |
| `contains(item)`, `index_of(item) -> int?` | search by `==` |
| `find(f) -> T?`, `find_index(f) -> int?`, `any(f)`, `all(f)` | search by a test |
| `map(f) -> List[U]`, `filter(f)`, `flat_map(f)`, `filter_map(f) -> List[U]` | new lists (`filter_map` keeps the `some` results) |
| `try_map(f) -> Result[List[U], E]` | map with `f: fn(T) -> Result[U, E]`, stopping at the first `err` |
| `retain(f)` | keep the elements `f` accepts, in place |
| `fold(init, f) -> U`, `for_each(f)` | walk the list |
| `sort()`, `sort_by(f)`, `sort_by_key(f)` | sort in place (stable); `f` of two elements gives an `int`, a key function gives anything ordered |
| `sorted()`, `sorted_by(f)`, `sorted_by_key(f)` | a sorted copy (stable) |
| `reverse()`, `dedup()` | in place; `dedup` drops neighbours that are equal |
| `min() -> T?`, `max() -> T?`, `sum() -> T`, `join(sep) -> str` | reductions |
| `zip(other) -> List[(T, U)]` | pairs |
| `chunks(size)`, `windows(size)` | `List[List[T]]` |
| `iter()`, `enumerate()` | iterate; `enumerate` gives `(int, T)` |

```colibri
fn main() {
    let xs = [3, 1, 2]
    xs.push(4)
    xs.insert(1, 9)
    print(xs)
    print(xs.remove(0))
    xs.sort()
    print(xs)
    print(xs.sorted_by(fn(a, b) => compare(b, a)))
    print(xs.map(fn(x) => x * 2).filter(fn(x) => x > 4))
    print(xs.find(fn(x) => x > 2))
    print(xs.find_index(fn(x) => x > 2))
    print(xs.index_of(9))
    print(xs.any(fn(x) => x > 8))
    print(xs.all(fn(x) => x > 1))
    print(xs.fold(0, fn(sum, x) => sum + x))
    print(xs.sum())
    print(xs.min())
    print(xs.max())
    print(["b", "a"].join("+"))
    print(['a', 'b', 'c'].join("-"))
    print(xs.zip(["a", "b", "c", "d"]))
    print(xs.chunks(3))
    print(xs.windows(3))
    print([[1], [2, 3]].flat_map(fn(x) => x))
    let d = [1, 1, 2, 2, 1]
    d.dedup()
    print(d)
    xs.retain(fn(x) => x != 9)
    xs.reverse()
    print(xs)
    xs.extend([7])
    print(xs.last())
    print(xs.get(10))
    xs.for_each(fn(x) {
        print(x)
    })
    print(["apple", "hi", "cat"].sorted_by_key(fn(w) => w.len()))
    print([1, 2, 3, 4].filter_map(fn(x) => if x % 2 == 0 { some(x * 10) } else { none }))
    print([1, 2].try_map(fn(x) -> Result[int, str] => ok(x + 1)))
}
```

```output
[3, 9, 1, 2, 4]
3
[1, 2, 4, 9]
[9, 4, 2, 1]
[8, 18]
some(4)
some(2)
some(3)
true
false
16
16
some(1)
some(9)
b+a
a-b-c
[(1, "a"), (2, "b"), (4, "c"), (9, "d")]
[[1, 2, 4], [9]]
[[1, 2, 4], [2, 4, 9]]
[1, 2, 3]
[1, 2, 1]
[4, 2, 1]
some(7)
none
4
2
1
7
["hi", "cat", "apple"]
[20, 40]
ok([2, 3])
```

`List[T]()` is an empty list. `List[T](capacity: n)` is an empty list whose storage already has room
for `n` elements, so `push` allocates nothing while the list holds at most `n`: build it where
allocating is fine (at start-up, for a list of voices or a work queue) and fill it where it is not.
The capacity is a promise about `push`, not a limit: a push past it grows the list as for any other
list. `clear()` hands the storage back, so a list that is emptied with `clear()` has no reserve any
more; `remove` and `pop` keep it. A negative `n`, and an `n` of more than 44739242 (1 GiB of
values), are panics, and the storage counts against the memory limit of the `Vm`, if there is one,
before it is asked for.

```colibri
fn main() {
    let queue = List[int](capacity: 3)
    print(queue.len())
    for i in 1..4 {
        queue.push(i * 10)
    }
    print(queue)
    queue.push(40)
    print(queue.remove(0))
    print(queue)
}
```

```output
0
[10, 20, 30]
10
[20, 30, 40]
```

## `Map[K, V]`

A hash map that keeps the order in which keys were first added. `K` must be hashable. Assigning
a map shares it. `m[k]` panics when the key is missing; `m[k] = v` adds or replaces.

| Method | What it does |
|--------|--------------|
| `len()`, `is_empty()`, `clear()` | size and reset |
| `get(key) -> V?`, `get_or(key, default) -> V` | reads that do not panic |
| `contains_key(key)` | whether the key is there |
| `insert(key, value)` | the same as `m[key] = value` |
| `extend(other)` | add all entries from `other` into this map, overwriting existing keys |
| `update(key, default, f)` | update `key` with `f` in place, starting from `default` when absent (`m[key] = f(m.get_or(key, default))`) |
| `remove(key) -> V?` | removes the key and gives its value |
| `keys() -> List[K]`, `values() -> List[V]` | copies, in order |
| `entries() -> List[(K, V)]` | the pairs, in order |
| `iter()` | iterate pairs; `for (k, v) in m` does the same |

```colibri
fn main() {
    let m = {"a": 1}
    m.insert("b", 2)
    m["c"] = 3
    print(m)
    print(m.get("a"))
    print(m.get_or("z", 0))
    print(m.contains_key("b"))
    print(m.remove("a"))
    print(m.keys())
    print(m.values())
    print(m.entries())
    for (k, v) in m {
        print("{k}={v}")
    }
    m.clear()
    print(m.is_empty())
    m.extend({"a": 1, "b": 2})
    m.update("a", 0, fn(n) => n + 10)
    m.update("z", 0, fn(n) => n + 1)
    print(m)
}
```

```output
{"a": 1, "b": 2, "c": 3}
some(1)
0
true
some(1)
["b", "c"]
[2, 3]
[("b", 2), ("c", 3)]
b=2
c=3
true
{"a": 11, "b": 2, "z": 1}
```

## `Set[T]`

A hash set that keeps insertion order. `T` must be hashable.

| Method | What it does |
|--------|--------------|
| `len()`, `is_empty()`, `clear()` | size and reset |
| `add(item)`, `remove(item) -> bool`, `contains(item)` | change and test |
| `union(o)`, `intersection(o)`, `difference(o)`, `symmetric_difference(o)` | a new set |
| `is_subset(o)`, `is_superset(o)`, `is_disjoint(o)` | tests |
| `iter()` | iterate; `for x in set` does the same |

```colibri
fn main() {
    let a = Set[int]()
    a.add(1)
    a.add(2)
    a.add(2)
    let b = Set[int]()
    b.add(2)
    b.add(3)
    print(a.len())
    print(a.union(b))
    print(a.intersection(b))
    print(a.difference(b))
    print(a.symmetric_difference(b))
    print(a.is_subset(b))
    print(a.contains(1))
    print(a.remove(1))
}
```

```output
2
Set([1, 2, 3])
Set([2])
Set([1])
Set([1, 3])
false
true
true
```

## Ranges

`a..b` stops before `b` and `a..=b` includes it. Ranges are iterable, work in patterns and slice
lists and strings.

| Method | What it does |
|--------|--------------|
| `contains(value)` | membership |
| `len()`, `is_empty()` | size |
| `iter()`, `rev()` | iterate forward or backward |
| `to_list()` | a list of the values |
| the methods of `Iter[int]` | `map`, `filter`, `fold`, `any`, `all`, `find`, `count`, `sum`, `min`, `max`, `last`, `zip`, `chain`, `skip`, `take`, `flat_map`, `take_while`, `skip_while`, `for_each` (see [Iterators](#iterators)) |

A call of an iterator method on a range acts on `r.iter()`, a fresh iterator each time, so the
range itself is never used up: `(0..4).map(f)` is `(0..4).iter().map(f)`.

```colibri
fn main() {
    let r = 1..5
    print(r.len())
    print(r.contains(5))
    print(r.to_list())
    for i in (0..3).rev() {
        print(i)
    }
    print((1..=4).map(fn(x) => x * x).to_list())
    print(r.sum())
    print(r.sum())
}
```

```output
4
false
[1, 2, 3, 4]
2
1
0
[1, 4, 9, 16]
10
10
```

## Iterators

`s.chars()`, `s.bytes()`, `xs.iter()`, `r.rev()`, `it.enumerate()` and the like give an `Iter[T]`,
and so does any type of your own that implements it. `for` runs over one, and it has these
methods (also on your own type that implements `Iter[T]`):

| Method | What it does |
|--------|--------------|
| `next()` | the next item, `T?` (from the interface) |
| `map(f)`, `filter(f)`, `take(n)`, `skip(n)` | **lazy**: a new `Iter` that does its work only as the items are asked for |
| `take_while(f)`, `skip_while(f)` | lazy: the leading items for which `f` holds, or the rest after them |
| `zip(other)`, `chain(other)` (`other` is any iterator, list or range) | lazy: `Iter[(T, U)]` pairs (ends with the shorter side), or this iterator's items and then `other`'s |
| `flat_map(f)` | lazy: `f` gives a `List[U]` or `Iter[U]` for each item, and its items come one after the other |
| `enumerate()` | lazy: `Iter[(int, T)]` |
| `to_list()`, `count()`, `last()` | **eager**: use up the iterator, giving a `List[T]`, the number of items, or the final item (`T?`) |
| `sum()`, `min()`, `max()`, `join(sep)` | eager: as on a list (`sum` of `int` or `float`, `min` and `max` give `T?` and need ordered items, `join` is for `Iter[str]` or `Iter[char]`); `sum`, `min` and `max` read one item at a time and keep no list; an empty iterator gives `0` (`0.0` for floats), `none`, `none`, `""` |
| `for_each(f)` | eager: calls `f` on each item |
| `any(f)`, `all(f)`, `find(f)`, `fold(init, f)` | eager: they stop early where they can (`any` at the first `true`, `all` at the first `false`, `find` at the first match) |

A lazy adapter does nothing when it is made: `it.map(f)` calls `f` only as the next item is read,
so `xs.iter().map(f).take(2)` calls `f` twice, and an iterator over a range of ten million integers
costs nothing until it is read. An eager method reads what is left, so a second call on the same
iterator sees an iterator that is already spent. An adapter holds the iterator it was made from and
reads from it, and nothing else should read from it meanwhile. `skip`, `zip`, `chain` and `take_while` stay at the end once what they read has ended and do not ask it again; `map`, `filter`, `take`, `skip_while` and `flat_map` pass each call on to their source. `take_while` stops reading at the
first item that fails and stays finished; `skip_while` tests only the leading items; `zip` asks the
left side first and does not ask the right once the left has ended; `flat_map` keeps the inner
iterator `f` gave (or over the list `f` gave) until it is spent. Ranges have
all of these too, see [Ranges](#ranges).

Budget: each item read costs the steps of the reads and calls made for it, as in a `for` loop; making
an adapter costs nothing. `List` keeps its own eager `map`, `filter`, `any`, `all` and `find`; call
`xs.iter()` first to be lazy.

```colibri
fn main() {
    let mut calls = 0
    let squares = (1..1000).iter().map(fn(x) {
        calls += 1
        return x * x
    })
    print(calls)
    print(squares.take(3).to_list())
    print(calls)
    print("hello world".chars().filter(fn(c) => c != 'o').take(5).to_list())
    print([3, 8, 5].iter().any(fn(x) => x > 7))
    print([3, 8, 5].iter().fold(0, fn(a, x) => a + x))
    print(["ab", "cd"].iter().flat_map(fn(s) => s.chars()).join("-"))
}
```

```output
0
[1, 4, 9]
3
['h', 'e', 'l', 'l', ' ']
true
16
a-b-c-d
```

## `Bytes` and `BytesBuilder`

`Bytes` is an immutable string of bytes. It is a value, can be a map key, and `b[i]` is a `u8`.
`BytesBuilder` builds one a piece at a time, and is a reference type.

| `Bytes` method | What it does |
|----------------|--------------|
| `len()`, `is_empty()` | size |
| `get(index) -> u8?`, `slice(start, end)` | reads; `b[a..b]` slices too |
| `iter()`, `to_list() -> List[u8]` | the bytes |
| `to_str() -> Result[str]`, `to_str_lossy() -> str` | decode UTF-8, or replace what is not |
| `starts_with(b)`, `ends_with(b)`, `contains(b)` | tests |
| `find(b) -> int?`, `rfind(b) -> int?`, `find_from(b, start) -> int?` | byte index of first match, last match, or first match from byte `start` (`none` if `start < 0` or past the end) |
| `u16_le(at)`, `u32_le(at)`, `u64_le(at)`, `i32_le(at)`, `i64_le(at)`, `f32_le(at)`, `f64_le(at)` | the little-endian number that starts at byte `at`, as the type in its name; a read that is not wholly inside the bytes is a panic, like `b[i]` |

`BytesBuilder` has `push(byte)`, `push_bytes(b)`, `push_str(s)`, `len()`, `is_empty()`,
`clear()` and `to_bytes()`, and `push_u16_le(v)`, `push_u32_le(v)`, `push_u64_le(v)`,
`push_i32_le(v)`, `push_i64_le(v)`, `push_f32_le(v)` and `push_f64_le(v)`, which append a number as
little-endian bytes. To see the bits of a float use `math.to_bits` and `math.from_bits`
(`math.f32_to_bits` and `math.f32_from_bits` for an `f32`).

```colibri
fn main() {
    let b = Bytes([104, 105, 255])
    print(b)
    print(b.len())
    print(b[0])
    print(b.to_str().is_err())
    print(b.to_str_lossy())
    print(b.find(Bytes([105])))
    let out = BytesBuilder()
    out.push(0xCA)
    out.push_str("hi")
    out.push_bytes(b)
    print(out.to_bytes())
    let hay = "ab--ab--ab".to_bytes()
    let needle = "ab".to_bytes()
    print(hay.find_from(needle, 3))
    print(hay.rfind(needle))
}
```

```output
b"hi\xff"
3
104
true
hi�
some(1)
b"\xcahihi\xff"
some(4)
some(8)
```

## `Buffer[T]`

`Buffer[T](n)` is a block of `n` numbers that all have the same type, set to zero, and it never
grows or shrinks. `T` is `f32`, `float`, `i32`, `int` or `u8`. A buffer is a reference type, like a
class: `let c = b` is the same buffer, and `b.clone()` is a copy. It is made once, and reading and
writing its elements allocates nothing, which is what makes it the storage for code that must not
allocate (audio, for example). `b == c` is true only for the same buffer, never for two buffers
with equal contents. The name `Buffer` is reserved, like `Channel`.

| Method or form | What it does |
|----------------|--------------|
| `Buffer[T](n)` | `n` elements, all zero; a negative `n`, or more than 1 GiB in all, panics |
| `b.len() -> int` | the number of elements |
| `b[i]` | the element; `i` outside `0..b.len()` panics with `index 9 out of bounds for Buffer[f32] of length 4` |
| `b[i] = x`, `b[i] += x` | write an element; the value must have the element type |
| `b.fill(x)` | set every element to `x` |
| `b.copy_from(src)` | copy every element of `src`, a buffer (or `Slice`) of the same type and the same length (panics if the lengths differ); `b.copy_from(b)` does nothing |
| `b.scale(k)` | multiply every element by the `float` `k` (`Buffer[f32]` and `Buffer[float]` only) |
| `b.add_from(src, k)` | add `k * src[i]` to every `b[i]`, for a `src` of the same length (`Buffer[f32]` and `Buffer[float]` only; `src` may be `b`) |
| `b.scale_from(src, k)` | set every `b[i]` to `k * src[i]`, for a `src` of the same length (`Buffer[f32]` and `Buffer[float]` only) |

An element of a `Buffer[i32]` or `Buffer[u8]` reads as an `int`, and one of a `Buffer[f32]` reads as
an `f32` that widens to a `float` where a `float` is wanted. A store does not narrow by itself: write
`b[i] = f32(x)`, `b[i] = i32(n)` or `b[i] = u8(n)` (a number that does not fit panics, as it does
everywhere). A number written as a literal takes the type of the element. A buffer is not
iterable: loop over `0..b.len()`. `Buffer[T]` can be a field, a list element or a value in a `Map`.
Sent through a `Channel` (with `.clone()`) or captured by `task.run`, it is copied; `Shared` and `const`
freeze it, and a write to a frozen buffer is refused.

```colibri
fn main() {
    let a = Buffer[float](4)
    let b = Buffer[f32](4)
    for i in 0..a.len() {
        a[i] = float(i) * 0.5
        b[i] = f32(a[i] + 0.1)
    }
    let c = a.clone()
    c.scale(2.0)
    a.add_from(c, 0.5)
    print(a[3])
    print(b[3])
    let n = Buffer[u8](2)
    n[0] = u8(200)
    n[1] = 100
    print(n[0] + n[1])
    print(n)
    print(a == c)
}
```

```output
3.0
1.6
300
Buffer[u8](len 2)
false
```

## `Slice[T]` and `SliceMut[T]`

A function that only reads or writes the samples of a buffer does not need to own it. `Slice[T]`
is memory that is lent to the function for one call, and read only; `SliceMut[T]` is lent memory
that can be written. `T` is the same five types as for a `Buffer`. A `Buffer[T]` is passed where
a `Slice[T]` or a `SliceMut[T]` is expected, and a `SliceMut[T]` where a `Slice[T]` is, with no
conversion to write; never the other way, and the element types must be the same. They are the
buffer itself, not a copy (writing through a `SliceMut` changes the buffer, and the same buffer
may be given as input and output: `gain(b, b, 2.0)` works in place).

A `Slice` has `len()` and `s[i]`, and nothing that writes: `s[i] = x`, `fill`, `copy_from`, `scale`,
`add_from` and `scale_from` are errors. A `SliceMut` has everything a `Buffer` has. A slice can be
the source of `copy_from`, `add_from` and `scale_from`. It is not iterable, has no `==`, order or
`clone()`, and `print` shows it as `Slice[f32](len 256)`. An index out of range panics as for the
buffer, and the message names the buffer (`index 9 out of bounds for Buffer[f32] of length 4`):
at run time a slice is the buffer's own object, which does not know the type it was lent as.

A lent value can only live as long as the call it was lent for, so a `Slice` or a `SliceMut` is
only a parameter or a local. It cannot be:

- returned from a function, or the result of a function value;
- the type of a field of a `struct`, `class` or `enum` variant, or of a module-level `let`, `let mut`
  or `const`;
- an element of a `List`, `Map`, `Set`, optional, tuple, `Channel`, `Shared`, `Mutex`, interface
  value or any other generic type, or a type argument of a generic function (`T` is never a slice);
- captured by a closure (pass it as the closure's parameter instead), including a closure for
  `task.run`;
- an argument of `go`.

To keep samples, copy them into a `Buffer` with `copy_from`. Each of these is an error that names
the first place where the slice is held.

```colibri
fn gain(inp: Slice[f32], out: SliceMut[f32], g: float) {
    for i in 0..out.len() {
        let x: float = inp[i]
        out[i] = f32(x * g)
    }
}

fn total(s: Slice[f32]) -> float {
    let mut t = 0.0
    for i in 0..s.len() {
        let x: float = s[i]
        t += x
    }
    return t
}

fn main() {
    let a = Buffer[f32](4)
    a.fill(f32(1.5))
    let b = Buffer[f32](4)
    gain(a, b, 2.0)
    print(total(b))
    gain(b, b, 0.5)
    print(total(b))
    let view: Slice[f32] = b
    print(view)
}
```

```output
12.0
6.0
Slice[f32](len 4)
```

A Rust program that embeds Colibri lends memory it owns the same way: see
[Lend a buffer to the script](embedding.md#lend-a-buffer-to-the-script).

## `Atomic[T]` and `ParamValues`

An `Atomic[T]` is one cell, a `bool`, an `int` or a `float`, that other threads can read and write
at any time without a lock. It is how a script and its host (or the audio thread of a plug-in)
share a number: a level meter, a counter, a flag. `ParamValues` is a table of `float`s numbered from
0, the parameters of a plug-in, shared the same way. Both are handles: `=`, `clone()` and a field
all name the same cell, so what one holder stores another loads.

```colibri
fn main() {
    let level = Atomic[float](0.5)
    level.store(0.75)
    print(level.load())
    let hits = Atomic[int](0)
    print(hits.fetch_add(2))
    print(hits.compare_exchange(2, 10))
    print(hits.load())
    let params = ParamValues(3)
    params.set(1, 0.25)
    print(params.get(1))
    print(params.len())
    let same = level.clone()
    same.store(1.0)
    print(level.load())
    print(level == same)
}
```

```output
0.75
0
true
10
0.25
3
1.0
true
```

| Form | |
| --- | --- |
| `Atomic[float](0.5)`, `Atomic[int](0)`, `Atomic[bool](false)` | a new cell holding the first value (the type goes in the brackets, as for `Buffer[T](n)`) |
| `a.load()` | the value (an acquire load) |
| `a.store(v)` | set the value (a release store) |
| `a.swap(v)` | set the value and return the old one |
| `a.fetch_add(d)` | `Atomic[int]` only: add `d` and return the old value. It **wraps around** on overflow, where `+` panics: it is one atomic step that cannot look at the result first |
| `a.compare_exchange(expected, new)` | `Atomic[int]` and `Atomic[bool]`: set `new` if the cell holds `expected`; `true` when it did. The old value is not returned, a retry loop loads it again |
| `ParamValues(n)` | a table of `n` parameters, all `0.0` (a plug-in gets its table from the host) |
| `p.get(id)`, `p.set(id, v)`, `p.len()` | a parameter (an acquire load, a release store) and the number of parameters. An `id` below 0 or at `len()` or more panics, like a list index |

The orderings are fixed (acquire for a load, release for a store, both for the others) and are not
a parameter. (Compiled `@realtime` code uses the machine's atomic instructions, which are
sequentially consistent: at least as strong as the ones above, so a program cannot tell the tiers
apart.) A `float` is stored as its bits, so `-0.0`, an infinity and the payload of a NaN come
back exactly as they went in. `a == b` says whether two handles name the same cell, and `hash`
agrees; there is no order. A handle crosses to a thread task (`task.run`) as a handle, so the task
and the caller share the cell. `const` and `Shared` do not freeze a handle (it stays one shared cell, not a copy). `show` prints the current value (`Atomic[int](3)`, `ParamValues(len 8)`).
An `Atomic` holds only a `bool`, an `int` or a `float`: anything bigger cannot change in one atomic
step, and belongs in a `Mutex`.

In `@realtime` code every method above is allowed (the handle is a leaf of the processor graph, kept
in a field), and making one (`Atomic[T](v)`, `ParamValues(n)`) is refused: the host hands them out
when it activates the plug-in. See [embedding](embedding.md#share-numbers-with-a-script).

## `Ring[T]`

A `Ring[T]` is a bounded queue between **one producer and one consumer**, usually a script and
its host or two threads of a plug-in, that never waits and never allocates after it is made. The
producer pushes, the consumer pops, and each call answers at once: a push says whether there was
room, a pop whether there was an element. It is how an audio thread sends events to a UI thread
(or the other way round) without a lock.

The capacity is a power of two, fixed when the ring is made, and is written by name:
`Ring[int](capacity: 64)`. `T` is an `int`, a `float` or a `bool`, or a class whose fields are all
numbers or bools (1 to 30 fields). The slots are allocated up front; a push **copies** the value
(or the fields of a class instance) into a slot and a pop copies it back, so the ring never holds
a reference to anything of the producer's.

```colibri
class Event {
    id: int
    gain: float
    on: bool
}

fn main() {
    let q = Ring[int](capacity: 4)
    for i in 1..=5 {
        print(q.try_push_from(i * 10))
    }
    print(q.try_pop_or(-1))
    print(q.try_pop_or(-1))

    let events = Ring[Event](capacity: 2)
    let out = Event { id: 7, gain: 0.5, on: true }
    print(events.try_push_from(out))
    out.id = 0
    let into = Event { id: 0, gain: 0.0, on: false }
    print(events.try_pop_into(into))
    print("{into.id} {into.gain} {into.on}")
    print(events.try_pop_into(into))
}
```

```output
true
true
true
true
false
10
20
true
true
7 0.5 true
false
```

| Form | |
| --- | --- |
| `Ring[T](capacity: n)` | a new empty ring. `n` must be a power of two from 1 to 16777216, and `n` times the fields of a class at most 67108864 (a panic otherwise) |
| `r.try_push_from(x)` | copy `x` (a number, a bool, or a class instance's fields) into the next slot; `false` and nothing changed when the ring is full |
| `r.try_pop_into(x)` | a ring of a class: write the oldest element into the fields of `x`, in place; `false` when the ring is empty. `x` must not be frozen (a panic: `const` and `Shared` objects are) |
| `r.try_pop_or(default)` | a ring of numbers or bools: the oldest element, or `default` when the ring is empty |

A scalar ring has no `try_pop_into` (a number cannot be written through a parameter) and a class
ring no `try_pop_or`; the checker says so. Like `Atomic`, a `Ring` is a handle: `=`, `clone()`
and a field name the same queue, and it crosses to a thread task as the same queue. The two ends
are the program's to keep apart: only one thread pushes and only one pops. The interpreter and
the embedding API refuse a second thread that enters the same end at the same moment (the call
panics, or answers `RingBusy` to the host) instead of racing; compiled `@realtime` code trusts
the promise and does not check it, so in a plug-in the end that the audio code uses is never used
by the main thread's code as well. Pushes and pops are release and acquire operations on the two
indices, so what the producer wrote into a slot is whole and visible to the consumer that pops it.

In `@realtime` code `try_push_from`, `try_pop_into` and `try_pop_or` are allowed, on a ring that
already exists (in a field); making one is refused, the host hands it out. See
[embedding](embedding.md#share-numbers-with-a-script).

## `BufferSlot[T]`

A `BufferSlot[T]` hands a whole buffer from one side to the other without a lock and without
the audio side ever allocating or freeing: a wavetable, an impulse response or a sample that the
main thread builds and an audio thread reads. `T` is one of the element types of a `Buffer`
(`f32`, `float`, `i32`, `int`, `u8`).

The **main side** builds a `Buffer[T]` and `publish`es it: the buffer's memory moves into the
slot and the `Buffer` you published is **empty** afterwards (its length is 0, and reading or
writing it panics with `buffer was published`), so nothing can write to what the other side
reads. The **audio side** is latched once per block, before the block's code runs: if a buffer
was published it becomes the current one (the newest, if several were published since the last
latch) and the one it replaces is given back. In a plug-in the host latches every slot of the
processor; in a test or a plain program you call `latch()` yourself. `current()` is the current
buffer as a `Slice[T]`, the same one for the whole block, and `swapped()` says whether the last
latch installed a new one. The main side frees what was given back in `collect()`; the audio side
frees nothing.

```colibri
fn main() {
    let slot = BufferSlot[float]()
    print(slot.current().len())

    let table = Buffer[float](3)
    table[0] = 0.25
    table[1] = 0.5
    table[2] = 0.75
    slot.publish(table)
    print(table.len())
    print(slot.latch())
    print(slot.swapped())
    let wave = slot.current()
    print("{wave.len()} {wave[1]}")

    let next = Buffer[float](2)
    next[0] = 2.0
    slot.publish(next)
    print(slot.latch())
    print(slot.current()[0])
    print(slot.collect())
    print(slot.latch())
}
```

```output
0
0
true
true
3 0.5
true
2.0
1
false
```

| Form | Side | |
| --- | --- | --- |
| `BufferSlot[T]()` | | a new slot with nothing published; `current()` is empty until the first latch |
| `s.publish(b)` | main | hand `b` over; `b` is empty afterwards. A panic if `b` was published already or is frozen (a `const`). When the slot holds [four buffers](embedding.md#hand-a-buffer-to-a-plug-in) that were given back and not collected, `publish` collects them first |
| `s.collect()` | main | free the buffers the audio side gave back; how many |
| `s.latch()` | audio (the host's) | take the newest published buffer, if there is one, and say whether there was |
| `s.current()` | audio | the latched buffer as a `Slice[T]` (empty before the first latch) |
| `s.swapped()` | audio | whether the last `latch()` installed a buffer |

Like `Atomic`, a `BufferSlot` is a handle: `=`, `clone()` and a field name the same slot, and it
crosses to a thread task as the same slot. There is **one thread on each side**: the interpreter
and the embedding API refuse a second thread that enters a side at the same moment (a panic, or
`SlotBusy` to the host), and compiled `@realtime` code trusts the promise. Every `current()` of a
slot is the same slice, which shows the buffer of the latest `latch()` or `current()`; a slice
never reads a buffer that was freed (once its slot is gone it is empty). In a script that runs on
one thread (a test, a plain program) you call all five yourself; in a plug-in the host latches
every slot of the processor before each block.

In `@realtime` code `current` and `swapped` are allowed on a slot that already exists (in a
field). `publish` and `collect` (the main thread's), `latch` (the host's: inside the block it
would give back the buffer that a slice from `current()` still reads) and making one are refused.
See [embedding](embedding.md#hand-a-buffer-to-a-plug-in).

## `@realtime`: code for an audio thread

A function or method written `@realtime` promises that it can run where nothing may wait: bounded
work, no allocation, no blocking, and no call to anything that does not promise the same. The
compiler checks the promise, and refuses anything it is not sure of with an error that names the
construct, the function and what to write instead. Calling a `@realtime` function from ordinary
code is always allowed; the other way round is an error, so every function that a `@realtime`
function calls is `@realtime` too.

```colibri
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
fn run(f: Filter, inp: Slice[float], out: SliceMut[float]) {
    for i in 0..inp.len() {
        out[i] = f.tick(inp[i])
    }
}

fn main() {
    let f = Filter {}
    let inp = Buffer[float](4)
    inp.fill(1.0)
    let out = Buffer[float](4)
    run(f, inp, out)
    print("{out[0]} {out[3]}")
}
```

```output
0.5 0.9375
```

The rule is an allow-list: a form is allowed only if it is listed, and everything else is refused,
there is no "probably fine". What a `@realtime` function can use is, in short:

- `int`, `float` and `bool` values and their operators, and `f32` and the other integer types
  (`i8` to `u64`) as values, parameters, results, fields and list elements, with the same
  arithmetic, shifts, conversions and faults as outside (a host function with a C-ABI shim can
  take or return any of these scalars, `Slice`/`SliceMut` views, or existing `Atomic`,
  `ParamValues`, `Ring` and `BufferSlot` handles), `if`, `while`, `match` on integers and
  bools, `for i in a..b`, `for x in list` over a list of numbers or bools (the list cannot be
  written while the loop runs: a write is a fault, as it is a panic elsewhere), `defer`, `return`,
  `break`, `continue`, `panic("text")` and `assert(cond, "text")` with a literal message (a fault,
  which the host reports from another thread; a fault runs no `defer`);
- `Buffer`, `Slice` and `SliceMut`: `[i]`, `len`, `fill`, `copy_from`, `scale`, `add_from`,
  `scale_from`;
- `Atomic[T]` and `ParamValues` that already exist (in a field): `load`, `store`, `swap`,
  `fetch_add`, `compare_exchange`, `get`, `set`, `len`;
- a `Ring[T]` that already exists (in a field): `try_push_from`, `try_pop_into`, `try_pop_or`;
- a `BufferSlot[T]` that already exists (in a field): `current`, `swapped` (the host latches it
  before the block);
- the elements of a `List` of numbers (`xs[i]`, `xs[i] = 1.0`, `xs.len()`), and the fields of a
  class: read any, write numbers and bools;
- strings as values that are passed along and compared: a string literal, a `const` string (or a
  list of them), a `str` field of a class or element of a list, a `str` local or parameter of a
  `@realtime` function, and `==` and `!=` of two of them (which compare the bytes). A string is
  never made, changed or measured: `+`, interpolation, the string methods, `<` and the other
  orders, a `match` on a string, and a function that returns a `str` are refused (return an `int`
  or a `bool`, and pass the string down as an argument);
- `let` bindings of any of these, including references that already exist (`let l = self.xs`);
- calls of `@realtime` functions, methods and interface methods (an impl of a `@realtime`
  interface method is written `@realtime` on a class: implementing it counts as opting in), and
  of host functions that the host marked `@realtime`;
- number conversions and methods (all but `checked_*`, which boxes its result), the functions of
  `math`, and module-level `const` values of numbers, strings, lists and classes (not of a
  `Buffer`, a map or a struct).

What is refused is what allocates, grows, frees or waits: building text, lists, maps, tuples,
objects, structs, enum values (but `none` and `some(object)`) and closures; writing a struct or
a reference into a field or an element; `push` and the other collection methods; `for mut` and
loops over maps, sets and strings; `Buffer[T](n)`, `Atomic[T](v)`, `ParamValues(n)`, `Ring[T](capacity: n)`, `BufferSlot[T]()`, `publish`, `collect` and `latch` of a slot, and `clone()`; channels, tasks, `go` and
`wait`; calls of functions that are not `@realtime`, of function values and through generics;
recursion; module-level `let mut` and module-level `let` of a list, class or struct (pass the
processor as an argument and keep state in its fields). A class that implements a `@realtime`
interface, and every class its fields can reach, cannot have a field of a struct, enum, tuple,
map, set, function or host object type, nor a `weak` one.

```colibri,error
let mut calls = 0

@realtime
fn count() -> int => calls
```

```output
a read of the module-level `let mut` `calls` is refused in the `@realtime` function `count`
pass the processor as an argument
```

`colibri check --realtime-report` lists, for each `@realtime` function, the forms it uses (with
the milestone of each), what it calls and every refusal: see [the report](tools.md#the-realtime-report).
A Rust host marks the functions that `@realtime` code may call, with `#[colibri::export(realtime)]`
(see [embedding](embedding.md#rust-functions-for-realtime-code)).

Some forms are allowed by the design but not yet by the compiler that will lower them
(`Option` of an object, strings). Until it does, the check says "not
yet supported by the compiler" with the milestone, and never accepts a program that it could not
compile.

## Optionals, `Result` and `Error`

| On | Method | What it does |
|----|--------|--------------|
| `T?` | `is_some()`, `is_none()` | tests |
| `T?` | `expect(msg) -> T` | the value, or a panic with the message |
| `T?` | `map(f) -> U?`, `and_then(f) -> U?` | change the value; `f` of `and_then` returns an optional |
| `T??` | `flatten() -> T?` | unwrap one layer of optional (`some(none)` becomes `none`) |
| `Result[T]` | `is_ok()`, `is_err()` | tests |
| `Result[T]` | `expect(msg) -> T` | the value, or a panic with the message |
| `Result[T]` | `map(f)`, `and_then(f)` | change the value; `f` of `and_then` returns a `Result` |
| `Result[T, E]` | `map_err(f) -> Result[T, F]` | transform the error value with `f(e)` when `err`, keeping `ok` untouched |
| `Result[Result[T, E], E]` | `flatten() -> Result[T, E]` | unwrap one layer of `Result` (both layers must share the same error type) |
| `Result[T]` | `ok() -> T?`, `err() -> Error?` | one side as an optional |
| `Result[T]` | `context(msg) -> Result[T]` | wrap an error with a message |
| `Error` | `message() -> str` | the message of this error alone, without the errors it wraps (`"{e}"` shows the whole chain) |
| `Error` | `context(msg) -> Error` | wrap with a message |
| `Error` | `cause() -> Error?` | the error that was wrapped |
| `Error` | `is[T]() -> bool`, `as[T]() -> T?` | whether the error holds a `T`, and the `T` |
| any interface value | `is[T]() -> bool`, `as[T]() -> T?` | whether it holds a `T` (a type that implements the interface), and the `T`: the same object for a class, a copy for a struct or enum |

```colibri
fn main() {
    let o: int? = some(2)
    print(o.map(fn(x) => x + 1))
    print(o.and_then(fn(x) => some(x * 5)))
    print(o.is_some())
    let r: Result[int] = ok(3)
    print(r.map(fn(x) => x + 1))
    print(r.and_then(fn(x) => ok(x * 2)))
    print(r.ok())
    let bad: Result[int] = err("boom")
    print(bad.err())
    print(bad.is_err())
    let e = error("inner").context("outer")
    print(e.message())
    print(e.cause())
    print(e.is[str]())
    let nested_opt: int?? = some(some(9))
    print(nested_opt.flatten())
    let nested_res: Result[Result[int, str], str] = ok(err("inner"))
    print(nested_res.flatten())
    let r_err: Result[int, str] = err("boom")
    print(r_err.map_err(fn(s) => s.len()))
}
```

```output
some(3)
some(10)
true
ok(4)
ok(6)
some(3)
some(boom)
true
outer
some(inner)
true
some(9)
err("inner")
err(4)
```

## `Coroutine`, `CoGroup` and `Signal`

`go f(args)` gives a `Coroutine[T]`, where `T` is what `f` returns.

| Type | Method | What it does |
|------|--------|--------------|
| `Coroutine[T]` | `join() -> T` | wait for the result |
| `Coroutine[T]` | `join_result() -> Result[T]` | wait; a panic or a cancel is an `err`, if this call is already waiting when the coroutine panics, or the coroutine panicked before its first pause and this call comes before the caller pauses again; otherwise a panic ends the program |
| `Coroutine[T]` | `cancel()`, `done() -> bool` | stop it at its next pause, its `defer`s run to their end (a second `cancel()` cuts a deferred wait); whether it ended |
| `CoGroup` | `go(call)` | start a coroutine that the group owns, as in `group.go(work(1))` |
| `CoGroup` | `join_all()`, `cancel()`, `count() -> int` | wait for all, cancel all, how many are running |
| `Signal` | `emit()` | wake every coroutine waiting on it with `wait_for(signal)` |

```colibri
fn work(n: int) -> int {
    wait(0.01)
    return n * 2
}

fn waiter(s: Signal) {
    wait_for(s)
    print("woken")
}

fn main() {
    let c = go work(4)
    print(c.join())
    print(c.done())
    let group = CoGroup()
    group.go(work(1))
    group.go(work(2))
    print(group.count())
    group.join_all()
    let s = Signal()
    go waiter(s)
    wait(0.01)
    s.emit()
    wait(0.01)
}
```

```output
8
true
2
woken
```

## `Task`

`task.run(f)` runs the closure `f` on a worker thread and gives a `Task[T]`, where `T` is what `f`
returns (see [thread tasks](tour.md#thread-tasks)). The closure runs on a copy of what it captures:
a write to a captured `let mut` inside it would be lost, so it is a compile error; return the
value from the task instead.

| Type | Method | What it does |
|------|--------|--------------|
| `Task[T]` | `join() -> Result[T]` | wait for the result; a panic, or a failure of the instruction budget or the memory limit, in the task is an `err`; the result can be taken once |
| `Task[T]` | `done() -> bool` | whether the task has ended |
| `Task[T]` | `try_join() -> Result[T]?` | the result if the task has ended, `none` if not; it does not wait |

```colibri
fn work(n: int) -> int {
    return n * 2
}

fn main() -> Result[()] {
    let t = task.run(fn() => work(21))
    print(t.join()?)
    print(t.done())
    return ok(())
}
```

```output
42
true
```

## `Channel`

`Channel[T]()` and `Channel[T](capacity: n)` (`n` at least 1) give a channel for values of type `T`
(see [channels](tour.md#channels)). A sent value is copied; the handle is shared by every thread
that holds it, and dropping a handle closes nothing.

| Type | Method | What it does |
|------|--------|--------------|
| `Channel[T]` | `send(v)` | copy `v` into the channel; waits while a bounded channel is full; panics if the channel is closed |
| `Channel[T]` | `try_send(v) -> Result[()]` | copy `v` in if that needs no waiting (a receiver waits, or there is room); `err` if the channel is full or closed. It never waits, so it is allowed inside `Mutex.with` |
| `Channel[T]` | `recv() -> T?` | wait for the next value; `none` when the channel is closed and empty |
| `Channel[T]` | `try_recv() -> T?` | the next value if one is there, `none` if not; it does not wait |
| `List[Channel[T]]` | `task.select(chans, timeout: s) -> (int, T?)?` | waits for the first channel of `chans` that has a value or is closed and empty, in list order, and gives `some((index, value))` (`value` is `none` for a closed channel). `none` when `timeout` seconds pass first (`timeout` can also be the second argument without its name, and the list can be named `chans:`); `timeout: 0` never waits, no `timeout` waits for ever. It panics inside `Mutex.with` unless `timeout` is 0 |
| `Channel[T]` | `close()` | no more sends; queued values can still be received; calling it again does nothing |

`for x in ch` receives until the channel is closed and empty.

```colibri
fn main() {
    let ch = Channel[str](capacity: 2)
    ch.send("a")
    ch.send("b")
    print(ch.try_send("c").is_err())
    ch.close()
    for s in ch {
        print(s)
    }
    print(ch.try_recv())

    let x = Channel[int]()
    let y = Channel[int]()
    y.send(7)
    print(task.select([x, y], timeout: 0))
    print(task.select([x, y], timeout: 0))
}
```

```output
true
a
b
none
some((1, some(7)))
none
```

## `Shared`

`Shared(x)` gives a `Shared[T]` for any `x: T` that a task could be sent (see
[Shared](tour.md#shared)). The handle is shared by every thread that holds it.

| Type | Method | What it does |
|------|--------|--------------|
| `Shared[T]` | `get() -> T` | this thread's frozen copy of the value, built on the first call and the same object after; a write to it panics |

## `Mutex`

`Mutex(x)` gives a `Mutex[T]` for any `x: T` that a task could be sent (see
[Mutex](tour.md#mutex)). The handle is shared by every thread that holds it.

| Type | Method | What it does |
|------|--------|--------------|
| `Mutex[T]` | `get() -> T` | a copy of the value |
| `Mutex[T]` | `set(v: T)` | puts a copy of `v` in |
| `Mutex[T]` | `with(f: fn(mut T) -> R) -> R` | runs `f` on a copy under the lock and stores the copy back when `f` returns; a panic in `f` stores nothing. `f` may not use a mutex, `wait`, `join`, `recv` or `send` on a channel with a capacity |

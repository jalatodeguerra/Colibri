//! The generator of random programs over the `@realtime` allow-list (design 6.2), for the fuzz
//! target of the compiler (`colibri_vm::aot::fuzz_one`, the `aot_diff` target of `fuzz/`) and for
//! the seeded test that runs a bounded number of them in every test run (`tests_diff.rs`).
//!
//! A program has a prelude (two classes and their constructors) and a few functions, each of which
//! may call the ones before it. A function takes scalars (`int`, `float`, `bool`), objects (`Cell`,
//! `Rack`: scalar fields, lists, `Atomic` and `ParamValues` handles), interface values (`Shape`: a
//! call dispatched on the class of the `Cell` or `Rack` it holds) and buffers and slices of every
//! element type, and has: scalar locals and control flow (`if`, `match`, counted `for` loops over a
//! literal or over a length, `for x in` a rack's list, `while` loops with a counter, `break`,
//! `continue`, early `return`, `defer`), `Option[Cell]` locals and fields (`none`, `some`, `match`
//! and `if let` on them, in loops and with a call that takes and gives them), strings (literals,
//! a `const` string and a `const` list of them, a rack's `str` field and list of `str`s, locals that
//! hold one, `==` and `!=` of two of them, in loops, and through a call that takes two), integer and float arithmetic with the edges (division by a
//! value that may be zero, `+` that may overflow, `int(float)` that may be out of range, narrowing
//! conversions), the numeric methods and the math functions, element reads and writes with indices
//! that may be out of bounds, field and list writes, the bulk operations of buffers (lengths that
//! may differ), the handles' operations, `assert` and `panic` with literals, module values (folded
//! `const`s, and the lists and values of the const table, which an activated graph's table gives
//! compiled code), and calls. Every loop is bounded by a literal or by the length of a buffer or
//! list the runner made, so that a program ends; the calls, the faults and the state they leave are
//! what the runner compares.
//!
//! Every draw of the generator is one `u16`: [`Rng::seeded`] makes them from a seed and records
//! them, [`Rng::from_bytes`] reads them (two bytes each, little endian, zero once the bytes are
//! used up), which is how the seed corpus of the fuzz target is made. It uses nothing but `std`.

use std::fmt::Write as _;

/// Writes a line of the program: the arguments are evaluated before the generator is borrowed.
macro_rules! line {
    ($g:expr, $($arg:tt)*) => {{
        let text = format!($($arg)*);
        $g.line(&text)
    }};
}

/// The source of every random choice of a generated program.
pub struct Rng {
    /// The bytes of a program from the fuzzer, and the position in them; `None` for a seeded one.
    bytes: Option<(Vec<u8>, usize)>,
    state: u64,
    /// What a seeded generator drew, as the bytes that make the same draws.
    recorded: Vec<u8>,
}

impl Rng {
    #[cfg(test)]
    pub fn seeded(seed: u64) -> Rng {
        // Splitmix, so that neighbouring seeds are unrelated.
        let mut z = seed.wrapping_add(0x9E37_79B9_7F4A_7C15);
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        Rng {
            bytes: None,
            state: (z ^ (z >> 31)) | 1,
            recorded: Vec::new(),
        }
    }

    #[cfg(feature = "aot-fuzz")]
    pub fn from_bytes(data: &[u8]) -> Rng {
        Rng {
            bytes: Some((data.to_vec(), 0)),
            state: 0,
            recorded: Vec::new(),
        }
    }

    /// The bytes that make a [`Rng::from_bytes`] generator draw what this one did.
    #[cfg(test)]
    pub fn recorded(&self) -> &[u8] {
        &self.recorded
    }

    fn draw(&mut self) -> u64 {
        if let Some((data, at)) = &mut self.bytes {
            let byte = |i: usize| data.get(i).copied().map_or(0, u64::from);
            let v = byte(*at) | (byte(*at + 1) << 8);
            *at += 2;
            return v;
        }
        self.state ^= self.state << 13;
        self.state ^= self.state >> 7;
        self.state ^= self.state << 17;
        let v = self.state >> 48;
        self.recorded.extend_from_slice(&(v as u16).to_le_bytes());
        v
    }

    fn below(&mut self, n: u64) -> u64 {
        self.draw() % n
    }

    fn chance(&mut self, percent: u64) -> bool {
        self.below(100) < percent
    }

    fn pick<'a, T>(&mut self, items: &'a [T]) -> &'a T {
        &items[self.below(items.len() as u64) as usize]
    }
}

/// The integer types other than `int`, by their names.
const NARROW_TYPES: [&str; 7] = ["i8", "i16", "i32", "u8", "u16", "u32", "u64"];

/// A scalar type of the language.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum T {
    Int,
    Float,
    Bool,
}

/// How a view of elements is spelled and so what it may be passed for.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum V {
    Buf,
    Mut,
    Slice,
}

/// What a reference parameter is.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum R {
    Cell,
    Rack,
    /// `Shape`: an interface value (a `Cell` or a `Rack`), called through its method.
    Shape,
    /// `Buffer[float]`, `SliceMut[float]`, `Slice[float]`.
    F64(V),
    F32(V),
    I32,
    U8,
    I64,
}

impl R {
    fn ty(self) -> &'static str {
        match self {
            R::Cell => "Cell",
            R::Rack => "Rack",
            R::Shape => "Shape",
            R::F64(V::Buf) => "Buffer[float]",
            R::F64(V::Mut) => "SliceMut[float]",
            R::F64(V::Slice) => "Slice[float]",
            R::F32(V::Buf) => "Buffer[f32]",
            R::F32(V::Mut) => "SliceMut[f32]",
            R::F32(V::Slice) => "Slice[f32]",
            R::I32 => "Buffer[i32]",
            R::U8 => "Buffer[u8]",
            R::I64 => "Buffer[int]",
        }
    }

    /// Whether an argument of kind `have` may be passed for a parameter of kind `self`: a
    /// `Buffer` for any view, a `SliceMut` for a `SliceMut` or a `Slice`.
    fn accepts(self, have: R) -> bool {
        match (self, have) {
            (R::F64(p), R::F64(h)) | (R::F32(p), R::F32(h)) => match p {
                V::Slice => true,
                V::Mut => h != V::Slice,
                V::Buf => h == V::Buf,
            },
            (p, h) => p == h,
        }
    }
}

#[derive(Clone, Debug)]
struct Var {
    name: String,
    ty: T,
    mutable: bool,
}

/// A function that is already written: what a later function may call.
#[derive(Clone, Debug)]
struct Sig {
    name: String,
    params: Vec<Param>,
    ret: Option<T>,
}

#[derive(Clone, Debug)]
enum Param {
    S(T),
    Ref(R),
}

/// What a generated program is: its source, the functions to compile and run, and the
/// constructors of the objects.
pub struct Generated {
    pub src: String,
    pub roots: Vec<String>,
    pub makers: Vec<&'static str>,
    /// The constructor of the root to activate: a program that reads the const table runs on
    /// an activated graph (`diff::Spec::activate`).
    pub activate: Option<&'static str>,
    /// The program runs a bulk kernel that combines two floats (`scale`, `add_from`,
    /// `scale_from`): its NaNs are compared by class (`diff::Spec::loose`).
    pub loose: bool,
}

pub(super) const PRELUDE: &str = r#"
class Cell { v: float, n: int, on: bool }
class Rack {
    xs: List[float], ns: List[int], c: Cell, k: float,
    level: Atomic[float], hits: Atomic[int], pv: ParamValues,
    link: Option[Cell], alt: Option[Cell],
    name: str, names: List[str],
}
fn same_str(a: str, b: str) -> bool => a == b
fn first_of(a: Option[Cell], b: Option[Cell]) -> Option[Cell] {
    match a {
        some(x) => { return some(x) }
        none => { return b }
    }
}
fn mk_cell() -> Cell { return Cell { v: 1.5, n: 3, on: true } }
interface Shape { fn area(self, x: float) -> float }
impl Shape for Cell { fn area(self, x: float) -> float => x * self.v + float(self.n) }
impl Shape for Rack {
    fn area(self, x: float) -> float {
        self.k = self.k + 1.0
        return x - self.k
    }
}
class Dot { }
impl Shape for Dot { fn area(self, x: float) -> float => x * 0.5 }
fn mk_shape(seed: int) -> Shape {
    if seed % 3 == 0 { return mk_cell() }
    if seed % 3 == 1 { return mk_rack(seed) }
    return Dot { }
}
const KEY = "ab"
const KEYS = ["ab", "", "abc"]
const GAIN = 0.5
const STEPS = 3
fn seven() -> int { return 7 }
const TABLE = [0.5, -0.25, 1.5, 0.0]
const IDS = [1, -2, 3]
let SCALE = 0.75
let COUNT = seven() * 2
fn mk_rack(seed: int) -> Rack {
    let link: Option[Cell] = if seed % 3 != 1 { some(Cell { v: 0.75, n: 5, on: true }) } else { none }
    let alt: Option[Cell] = if seed % 2 == 0 { some(Cell { v: -1.25, n: 9, on: false }) } else { none }
    return Rack {
        xs: [1.0, 2.0, 3.0], ns: [4, 5, 6], c: Cell { v: 0.5, n: 2, on: false }, k: 0.25,
        level: Atomic[float](0.5), hits: Atomic[int](1), pv: ParamValues(4),
        link: link, alt: alt,
        name: if seed % 3 == 0 { "ab" } else if seed % 3 == 1 { "" } else { "héllo" },
        names: ["ab", "abc", "ab ", if seed % 2 == 0 { "héllo" } else { "" }],
    }
}
"#;

const INT_LITS: [&str; 14] = [
    "0",
    "1",
    "-1",
    "2",
    "3",
    "7",
    "8",
    "100",
    "255",
    "65536",
    "2147483648",
    "9223372036854775807",
    "(-9223372036854775807 - 1)",
    "4611686018427387904",
];

const FLOAT_LITS: [&str; 16] = [
    "0.0",
    "1.0",
    "0.5",
    "-2.5",
    "3.0",
    "0.1",
    "1.5",
    "7.0",
    "-0.5",
    "1000.0",
    "1e300",
    "-1e300",
    "5e-324",
    "2.2250738585072014e-308",
    "(1e300 * 1e300)",
    "(0.0 / 0.0)",
];

/// The literals of a generated string: each the prefix of the next or its extension, the empty
/// string, one with a multi-byte character, one that differs in the case or by a trailing space.
const STR_LITS: [&str; 8] = ["ab", "", "abc", "héllo", "ab ", "AB", "a", "héllp"];

const MATH1: [&str; 14] = [
    "sin", "cos", "tan", "asin", "acos", "atan", "sinh", "cosh", "tanh", "exp", "ln", "log2",
    "cbrt", "trunc",
];

const MATH2: [&str; 3] = ["atan2", "pow", "hypot"];

struct Gen {
    rng: Rng,
    out: String,
    fns: Vec<Sig>,
    scopes: Vec<Vec<Var>>,
    /// The reference parameters of the function being written, with their names.
    refs: Vec<(String, R)>,
    uid: u32,
    /// How many loops enclose the statement being written.
    loops: u32,
    /// The name of the function being written (for the messages of `assert` and `panic`).
    me: String,
    /// What it returns.
    ret: Option<T>,
    /// The program may read the const table (decided once per program).
    consts: bool,
    /// It did.
    read_table: bool,
    /// It runs a bulk kernel that combines two floats.
    loose: bool,
}

impl Gen {
    fn name(&mut self, prefix: &str) -> String {
        self.uid += 1;
        // A trailing underscore keeps `i8`, `i32`, ... from shadowing the
        // conversion functions of the same name.
        if prefix.is_empty() {
            format!("{}", self.uid)
        } else {
            format!("{prefix}{}_", self.uid)
        }
    }

    fn vars(&self, ty: T) -> Vec<String> {
        self.scopes
            .iter()
            .flatten()
            .filter(|v| v.ty == ty)
            .map(|v| v.name.clone())
            .collect()
    }

    fn pick_var(&mut self, ty: T) -> Option<String> {
        let v = self.vars(ty);
        (!v.is_empty()).then(|| v[self.rng.below(v.len() as u64) as usize].clone())
    }

    fn refs_of(&self, f: impl Fn(R) -> bool) -> Vec<String> {
        self.refs
            .iter()
            .filter(|(_, r)| f(*r))
            .map(|(n, _)| n.clone())
            .collect()
    }

    /// An index into something of 3 to 8 elements: mostly in bounds, sometimes not.
    fn index(&mut self, d: u32) -> String {
        match self.rng.below(10) {
            0..=4 => format!("{}", self.rng.below(4)),
            5 => format!("{}", 5 + self.rng.below(5)),
            6 => "-1".to_string(),
            7 => match self.pick_var(T::Int) {
                Some(v) => format!("{v} % 4"),
                None => "1".to_string(),
            },
            _ => self.int(d.saturating_sub(1)),
        }
    }

    // ---- expressions ----

    fn int(&mut self, d: u32) -> String {
        if d == 0 || self.rng.chance(25) {
            return self.int_leaf();
        }
        let e = |g: &mut Gen| g.int(d - 1);
        match self.rng.below(22) {
            0 => format!("({} + {})", e(self), e(self)),
            1 => format!("({} - {})", e(self), e(self)),
            2 => format!("({} * {})", e(self), e(self)),
            3 => {
                let (a, b) = (e(self), e(self));
                if self.rng.chance(60) {
                    format!("({a} / (1 + ({b} % 5) * ({b} % 5)))")
                } else {
                    format!("({a} / {b})")
                }
            }
            4 => {
                let (a, b) = (e(self), e(self));
                if self.rng.chance(60) {
                    format!("({a} % (1 + ({b} % 5) * ({b} % 5)))")
                } else {
                    format!("({a} % {b})")
                }
            }
            5 => format!("(-{})", e(self)),
            6 => format!("{}.abs()", e(self)),
            7 => format!("{}.min({})", e(self), e(self)),
            8 => format!("{}.max({})", e(self), e(self)),
            9 => format!("{}.clamp({}, {})", e(self), e(self), e(self)),
            10 => format!(
                "{}.{}({})",
                e(self),
                self.rng
                    .pick(&["wrapping_add", "wrapping_sub", "wrapping_mul"]),
                e(self)
            ),
            11 => format!(
                "{}.{}({})",
                e(self),
                self.rng
                    .pick(&["saturating_add", "saturating_sub", "saturating_mul"]),
                e(self)
            ),
            12 => format!("{}.pow({})", e(self), self.rng.below(6)),
            13 => format!("int({})", self.float(d - 1)),
            // A conversion of a literal is the checker's: it refuses one that does not fit.
            14 => format!(
                "int({}({} + 0))",
                self.rng.pick(&["i32", "u8", "u16", "i8"]),
                e(self)
            ),
            15 => format!(
                "(if {} {{ {} }} else {{ {} }})",
                self.boolean(d - 1),
                e(self),
                e(self)
            ),
            16 => self.elem_int(d - 1),
            17 => self.call(T::Int, d - 1).unwrap_or_else(|| self.int_leaf()),
            18 => {
                let racks = self.refs_of(|r| r == R::Rack);
                match racks.first() {
                    Some(r) => match self.rng.below(3) {
                        0 => format!("{r}.hits.load()"),
                        1 => format!("{r}.hits.fetch_add({})", e(self)),
                        _ => format!("{r}.pv.len()"),
                    },
                    None => self.int_leaf(),
                }
            }
            // The narrow integer types and `f32` as values of the computation (row 9 part 3).
            19 | 20 => {
                let t = *self.rng.pick(&NARROW_TYPES);
                format!("int({})", self.narrow(t, d - 1))
            }
            21 => format!("int({})", self.single(d - 1)),
            _ => self.int_leaf(),
        }
    }

    /// An expression of the integer type `t` (`i8`, ..., `u64`): conversions of integers (a
    /// value out of range is the conversion's fault, which the interpreter makes too) under the
    /// operators, shifts, methods and a conversion between two types.
    fn narrow(&mut self, t: &'static str, d: u32) -> String {
        if d == 0 || self.rng.chance(25) {
            let e = self.int(d.min(1));
            return match self.rng.below(4) {
                // Mostly in range, sometimes not.
                0 => format!("{t}({e} + 0)"),
                _ => {
                    let m = match t {
                        "i8" => 100,
                        "u8" => 200,
                        "i16" => 30000,
                        "u16" => 60000,
                        "i32" => 2_000_000_000,
                        "u32" => 4_000_000_000_u64,
                        _ => 1 << 40,
                    };
                    if t.starts_with('i') {
                        format!("{t}({e} % {m})")
                    } else {
                        format!("{t}(({e} % {m}).abs())")
                    }
                }
            };
        }
        let signed = t.starts_with('i');
        let a = |g: &mut Gen| g.narrow(t, d - 1);
        match self.rng.below(16) {
            0..=4 => format!(
                "({} {} {})",
                a(self),
                self.rng.pick(&["+", "-", "*", "/", "%", "&", "|", "^"]),
                a(self)
            ),
            5 | 6 => {
                let n = self.int(d - 1);
                format!("({} {} ({n} % 70))", a(self), self.rng.pick(&["<<", ">>"]))
            }
            7 => format!("(~{})", a(self)),
            8 if signed => format!("(-{})", a(self)),
            9 if signed => format!("{}.abs()", a(self)),
            8..=10 => format!(
                "{}.{}({})",
                a(self),
                self.rng.pick(&["min", "max"]),
                a(self)
            ),
            11 => format!(
                "{}.{}({})",
                a(self),
                self.rng.pick(&[
                    "wrapping_add",
                    "wrapping_sub",
                    "wrapping_mul",
                    "saturating_add",
                    "saturating_sub",
                    "saturating_mul",
                ]),
                a(self)
            ),
            12 => format!("{}.clamp({}, {})", a(self), a(self), a(self)),
            13 => format!("{}.pow({})", a(self), self.rng.below(6)),
            // From another type, from a float, from an `f32`.
            14 => {
                let o = *self.rng.pick(&NARROW_TYPES);
                format!("{t}({})", self.narrow(o, d - 1))
            }
            _ => format!("{t}({})", self.single(d - 1)),
        }
    }

    /// An expression of type `f32`.
    fn single(&mut self, d: u32) -> String {
        if d == 0 || self.rng.chance(25) {
            return match self.rng.below(3) {
                0 => format!("f32({})", self.float_leaf()),
                1 => format!("f32({})", self.float(d.min(1))),
                _ => format!("f32({})", self.int(d.min(1))),
            };
        }
        let e = |g: &mut Gen| g.single(d - 1);
        match self.rng.below(14) {
            0..=3 => format!(
                "({} {} {})",
                e(self),
                self.rng.pick(&["+", "-", "*", "/", "%"]),
                e(self)
            ),
            4 => format!("(-{})", e(self)),
            5 | 6 => format!(
                "{}.{}()",
                e(self),
                self.rng.pick(&["abs", "sqrt", "floor", "ceil", "round"])
            ),
            7 | 8 => format!(
                "{}.{}({})",
                e(self),
                self.rng.pick(&["min", "max"]),
                e(self)
            ),
            9 => format!("{}.clamp({}, {})", e(self), e(self), e(self)),
            10 => {
                let t = *self.rng.pick(&NARROW_TYPES);
                format!("f32({})", self.narrow(t, d - 1))
            }
            _ => format!("f32(float({}))", e(self)),
        }
    }

    fn int_leaf(&mut self) -> String {
        match self.rng.below(10) {
            0..=2 => match self.pick_var(T::Int) {
                Some(v) => v,
                None => format!("({})", self.rng.pick(&INT_LITS)),
            },
            3 => {
                let cells = self.refs_of(|r| r == R::Cell);
                match cells.first() {
                    Some(c) => format!("{c}.n"),
                    None => "4".to_string(),
                }
            }
            4 => {
                let views = self.refs_of(|r| !matches!(r, R::Cell | R::Rack | R::Shape));
                match views.first() {
                    Some(b) => format!("{b}.len()"),
                    None => "8".to_string(),
                }
            }
            8 => "STEPS".to_string(),
            9 if self.consts => {
                self.read_table = true;
                match self.rng.below(4) {
                    0 => "COUNT".to_string(),
                    1 => "TABLE.len()".to_string(),
                    _ => format!("IDS[{}]", self.const_index()),
                }
            }
            _ => format!("({})", self.rng.pick(&INT_LITS)),
        }
    }

    /// An index into the const lists (`IDS` has 3 elements, `TABLE` 4): mostly in bounds.
    fn const_index(&mut self) -> String {
        match self.rng.below(6) {
            0..=3 => format!("{}", self.rng.below(4)),
            4 => "4".to_string(),
            _ => match self.pick_var(T::Int) {
                Some(v) => format!("{v} % 4"),
                None => "2".to_string(),
            },
        }
    }

    /// An element of a view of integers, or of a list of them.
    fn elem_int(&mut self, d: u32) -> String {
        let ints = self.refs_of(|r| matches!(r, R::I32 | R::U8 | R::I64));
        let racks = self.refs_of(|r| r == R::Rack);
        let i = self.index(d);
        if !ints.is_empty() && (racks.is_empty() || self.rng.chance(70)) {
            let b = &ints[self.rng.below(ints.len() as u64) as usize];
            format!("int({b}[{i}])")
        } else if let Some(r) = racks.first() {
            format!("{r}.ns[{i}]")
        } else {
            self.int_leaf()
        }
    }

    fn float(&mut self, d: u32) -> String {
        if d == 0 || self.rng.chance(25) {
            return self.float_leaf();
        }
        let e = |g: &mut Gen| g.float(d - 1);
        match self.rng.below(24) {
            0 => format!("({} + {})", e(self), e(self)),
            1 => format!("({} - {})", e(self), e(self)),
            2 => format!("({} * {})", e(self), e(self)),
            3 => format!("({} / {})", e(self), e(self)),
            4 => format!("(-{})", e(self)),
            5 => format!(
                "{}.{}()",
                e(self),
                self.rng.pick(&["abs", "sqrt", "floor", "ceil", "round"])
            ),
            6 => format!("{}.{}()", e(self), self.rng.pick(&MATH1)),
            7 => format!("{}.{}({})", e(self), self.rng.pick(&MATH2), e(self)),
            8 => format!("{}.min({})", e(self), e(self)),
            9 => format!("{}.max({})", e(self), e(self)),
            10 => format!("{}.clamp({}, {})", e(self), e(self), e(self)),
            11 => format!("float({})", self.int(d - 1)),
            12 => format!("float(f32({} * 1.0))", e(self)),
            13 => format!(
                "(if {} {{ {} }} else {{ {} }})",
                self.boolean(d - 1),
                e(self),
                e(self)
            ),
            14 | 15 => self.elem_float(d - 1),
            16 => self
                .call(T::Float, d - 1)
                .unwrap_or_else(|| self.float_leaf()),
            17 => {
                let racks = self.refs_of(|r| r == R::Rack);
                match racks.first() {
                    Some(r) => match self.rng.below(3) {
                        0 => format!("{r}.level.load()"),
                        1 => format!("{r}.level.swap({})", e(self)),
                        _ => format!("{r}.pv.get({})", self.index(d)),
                    },
                    None => self.float_leaf(),
                }
            }
            18 => {
                let shapes = self.refs_of(|r| r == R::Shape);
                match shapes.first() {
                    Some(s) => format!("{s}.area({})", e(self)),
                    None => self.float_leaf(),
                }
            }
            19 | 20 => format!("float({})", self.single(d - 1)),
            21 => {
                let t = *self.rng.pick(&NARROW_TYPES);
                format!("float({})", self.narrow(t, d - 1))
            }
            _ => self.float_leaf(),
        }
    }

    fn float_leaf(&mut self) -> String {
        match self.rng.below(10) {
            0..=2 => match self.pick_var(T::Float) {
                Some(v) => v,
                None => format!("({})", self.rng.pick(&FLOAT_LITS)),
            },
            3 => {
                let cells = self.refs_of(|r| r == R::Cell);
                match cells.first() {
                    Some(c) => format!("{c}.v"),
                    None => "0.75".to_string(),
                }
            }
            4 => {
                let racks = self.refs_of(|r| r == R::Rack);
                match racks.first() {
                    Some(r) => format!("{r}.k"),
                    None => "0.25".to_string(),
                }
            }
            8 => "GAIN".to_string(),
            9 if self.consts => {
                self.read_table = true;
                if self.rng.chance(30) {
                    "SCALE".to_string()
                } else {
                    format!("TABLE[{}]", self.const_index())
                }
            }
            _ => format!("({})", self.rng.pick(&FLOAT_LITS)),
        }
    }

    fn elem_float(&mut self, d: u32) -> String {
        let views = self.refs_of(|r| matches!(r, R::F64(_) | R::F32(_)));
        let racks = self.refs_of(|r| r == R::Rack);
        let i = self.index(d);
        if !views.is_empty() && (racks.is_empty() || self.rng.chance(70)) {
            let b = views[self.rng.below(views.len() as u64) as usize].clone();
            let is32 = self
                .refs
                .iter()
                .any(|(n, r)| *n == b && matches!(r, R::F32(_)));
            if is32 {
                format!("float({b}[{i}])")
            } else {
                format!("{b}[{i}]")
            }
        } else if let Some(r) = racks.first() {
            format!("{r}.xs[{i}]")
        } else {
            self.float_leaf()
        }
    }

    fn boolean(&mut self, d: u32) -> String {
        if d == 0 || self.rng.chance(20) {
            return match self.rng.below(5) {
                0 => "true".to_string(),
                1 => "false".to_string(),
                _ => match self.pick_var(T::Bool) {
                    Some(v) => v,
                    None => format!("({} < {})", self.int_leaf(), self.int_leaf()),
                },
            };
        }
        let cmp = ["<", "<=", "==", "!=", ">", ">="];
        match self.rng.below(12) {
            0..=2 => format!(
                "({} {} {})",
                self.int(d - 1),
                self.rng.pick(&cmp),
                self.int(d - 1)
            ),
            3..=5 => format!(
                "({} {} {})",
                self.float(d - 1),
                self.rng.pick(&cmp),
                self.float(d - 1)
            ),
            6 => format!("({} && {})", self.boolean(d - 1), self.boolean(d - 1)),
            7 => format!("({} || {})", self.boolean(d - 1), self.boolean(d - 1)),
            8 => format!("(!{})", self.boolean(d - 1)),
            9 => match self.rng.below(3) {
                0 => format!("{}.is_nan()", self.float(d - 1)),
                1 => format!(
                    "({} {} {})",
                    self.single(d - 1),
                    self.rng.pick(&cmp),
                    self.single(d - 1)
                ),
                _ => {
                    let t = *self.rng.pick(&NARROW_TYPES);
                    format!(
                        "({} {} {})",
                        self.narrow(t, d - 1),
                        self.rng.pick(&cmp),
                        self.narrow(t, d - 1)
                    )
                }
            },
            10 => {
                let cells = self.refs_of(|r| r == R::Cell);
                match cells.first() {
                    Some(c) => format!("{c}.on"),
                    None => "true".to_string(),
                }
            }
            _ => {
                let racks = self.refs_of(|r| r == R::Rack);
                match racks.first() {
                    Some(r) => format!(
                        "{r}.hits.compare_exchange({}, {})",
                        self.int(d - 1),
                        self.int(d - 1)
                    ),
                    None => "false".to_string(),
                }
            }
        }
    }

    /// A call of an earlier function that returns `ret` (`None` returns nothing), with arguments
    /// of the types it takes; `None` when there is none or an argument cannot be made.
    fn call(&mut self, ret: T, d: u32) -> Option<String> {
        let ok: Vec<usize> = (0..self.fns.len())
            .filter(|&i| self.fns[i].ret == Some(ret))
            .collect();
        if ok.is_empty() {
            return None;
        }
        let f = self.fns[ok[self.rng.below(ok.len() as u64) as usize]].clone();
        self.call_of(&f, d)
    }

    fn call_of(&mut self, f: &Sig, d: u32) -> Option<String> {
        let mut args = Vec::new();
        for p in &f.params {
            args.push(match p {
                Param::S(T::Int) => self.int(d.min(1)),
                Param::S(T::Float) => self.float(d.min(1)),
                Param::S(T::Bool) => self.boolean(d.min(1)),
                Param::Ref(r) => {
                    // A reference of the same kind that the caller has (a view that can be
                    // written stands for one that cannot).
                    let names = self.refs_of(|have| r.accepts(have));
                    names.first()?.clone()
                }
            });
        }
        Some(format!("{}({})", f.name, args.join(", ")))
    }

    // ---- statements ----

    fn block(&mut self, d: u32, n: u64) {
        self.scopes.push(Vec::new());
        for _ in 0..n {
            self.stmt(d);
        }
        self.scopes.pop();
    }

    fn line(&mut self, text: &str) {
        let _ = writeln!(self.out, "{text}");
    }

    fn stmt(&mut self, d: u32) {
        match self.rng.below(39) {
            0..=3 => {
                let ty = *self
                    .rng
                    .pick(&[T::Int, T::Float, T::Bool, T::Int, T::Float]);
                let mutable = self.rng.chance(60);
                let name = self.name("v");
                let e = self.expr_of(ty, 3);
                let m = if mutable { "mut " } else { "" };
                line!(self, "let {m}{name} = {e}");
                self.scopes
                    .last_mut()
                    .expect("a scope")
                    .push(Var { name, ty, mutable });
            }
            4..=7 => {
                let vars: Vec<Var> = self
                    .scopes
                    .iter()
                    .flatten()
                    .filter(|v| v.mutable)
                    .cloned()
                    .collect();
                if vars.is_empty() {
                    return self.stmt(d);
                }
                let v = vars[self.rng.below(vars.len() as u64) as usize].clone();
                let e = self.expr_of(v.ty, 3);
                if v.ty != T::Bool && self.rng.chance(40) {
                    let op = if v.ty == T::Int {
                        *self.rng.pick(&["+=", "-=", "*="])
                    } else {
                        *self.rng.pick(&["+=", "-=", "*=", "/="])
                    };
                    line!(self, "{} {op} {e}", v.name);
                } else {
                    line!(self, "{} = {e}", v.name);
                }
            }
            8..=10 if d > 0 => {
                let c = self.boolean(2);
                line!(self, "if {c} {{");
                let n = 1 + self.rng.below(3);
                self.block(d - 1, n);
                if self.rng.chance(50) {
                    self.line("} else {");
                    let n = 1 + self.rng.below(2);
                    self.block(d - 1, n);
                }
                self.line("}");
            }
            11..=12 if d > 0 && self.loops < 2 => self.for_loop(d),
            13 if d > 0 && self.loops < 2 => {
                let w = self.name("w");
                let k = 1 + self.rng.below(5);
                line!(self, "let mut {w} = 0");
                line!(self, "while {w} < {k} {{");
                line!(self, "{w} += 1");
                self.loops += 1;
                let n = 1 + self.rng.below(3);
                self.block(d - 1, n);
                self.loops -= 1;
                self.line("}");
            }
            14 if d > 0 => {
                if self.rng.chance(50) {
                    let e = self.int(2);
                    line!(self, "match {e} % 4 {{");
                    for k in 0..3 {
                        line!(self, "{k} => {{");
                        {
                            let n = 1 + self.rng.below(2);
                            self.block(d - 1, n);
                        }
                        self.line("}");
                    }
                    self.line("_ => {}");
                    self.line("}");
                } else {
                    let c = self.boolean(2);
                    line!(self, "match {c} {{");
                    self.line("true => {");
                    {
                        let n = 1 + self.rng.below(2);
                        self.block(d - 1, n);
                    }
                    self.line("}");
                    self.line("false => {");
                    {
                        let n = 1 + self.rng.below(2);
                        self.block(d - 1, n);
                    }
                    self.line("}");
                    self.line("}");
                }
            }
            15 if self.loops > 0 => {
                let c = self.boolean(2);
                let kw = *self.rng.pick(&["break", "continue"]);
                line!(self, "if {c} {{ {kw} }}");
            }
            16 => {
                let c = self.boolean(2);
                let r = match self.ret {
                    Some(t) => format!("return {}", self.expr_of(t, 2)),
                    None => "return".to_string(),
                };
                line!(self, "if {c} {{ {r} }}");
            }
            17..=20 => self.write_stmt(),
            21 => {
                let c = self.boolean(2);
                let m = self.name("");
                if self.rng.chance(50) {
                    line!(self, "assert({c}, \"A: {}{m}\")", self.me);
                } else {
                    line!(self, "if {c} {{ panic(\"P: {}{m}\") }}", self.me);
                }
            }
            22..=23 => {
                // A call as a statement (its result, if any, is bound).
                let ok: Vec<usize> = (0..self.fns.len()).collect();
                if ok.is_empty() {
                    return self.write_stmt();
                }
                let f = self.fns[ok[self.rng.below(ok.len() as u64) as usize]].clone();
                if let Some(c) = self.call_of(&f, 2) {
                    if f.ret.is_some() {
                        let n = self.name("r");
                        line!(self, "let {n} = {c}");
                    } else {
                        self.line(&c);
                    }
                }
            }
            24 => self.defer_stmt(),
            27..=29 => self.str_stmt(d),
            30..=32 => self.field_loop(d),
            33..=35 => self.option_stmt(d),
            // The writes (17..=20, 25..=26 and 36..=38 of the 39 draws): their share is the nine
            // of 36 they had before the statements of strings, options and field loops.
            _ => self.write_stmt(),
        }
    }

    /// A `defer` of a write: it runs at every normal exit of its scope (in a loop body at the
    /// end of every trip, and on `break`, `continue` and `return`) and on no fault, after the
    /// value of a `return` is computed.
    fn defer_stmt(&mut self) {
        let cells = self.refs_of(|r| r == R::Cell);
        let racks = self.refs_of(|r| r == R::Rack);
        let f64s = self.refs_of(|r| matches!(r, R::F64(V::Buf | V::Mut)));
        let vars: Vec<Var> = self
            .scopes
            .iter()
            .flatten()
            .filter(|v| v.mutable && v.ty != T::Bool)
            .cloned()
            .collect();
        let text = match self.rng.below(4) {
            0 if !cells.is_empty() => {
                let c = &cells[0];
                format!("{c}.v = {c}.v * 0.5 + {}", self.float(2))
            }
            1 if !racks.is_empty() => {
                let r = &racks[0];
                if self.rng.chance(50) {
                    format!("{r}.k = {r}.k + {}", self.float(2))
                } else {
                    format!("{r}.ns[{}] = {}", self.index(1), self.int(2))
                }
            }
            2 if !f64s.is_empty() => {
                let b = &f64s[0];
                format!("{b}[{}] = {}", self.index(1), self.float(2))
            }
            3 if !vars.is_empty() => {
                let v = vars[self.rng.below(vars.len() as u64) as usize].clone();
                let e = self.expr_of(v.ty, 2);
                format!("{} = {e}", v.name)
            }
            _ => return self.write_stmt(),
        };
        line!(self, "defer {text}");
    }

    fn expr_of(&mut self, ty: T, d: u32) -> String {
        match ty {
            T::Int => self.int(d),
            T::Float => self.float(d),
            T::Bool => self.boolean(d),
        }
    }

    fn for_loop(&mut self, d: u32) {
        let i = self.name("i");
        let views = self.refs_of(|r| !matches!(r, R::Cell | R::Rack | R::Shape));
        let racks = self.refs_of(|r| r == R::Rack);
        // A loop over the list of a rack binds its elements (the body may write the list: the
        // held-list fault of both tiers).
        let over_list = match racks.first() {
            Some(r) if self.rng.chance(20) => Some(if self.rng.chance(50) {
                (format!("{r}.xs"), T::Float)
            } else {
                (format!("{r}.ns"), T::Int)
            }),
            _ => None,
        };
        let (range, ty) = match over_list {
            Some((list, ty)) => (list, ty),
            None => {
                let range = match self.rng.below(6) {
                    0..=2 if !views.is_empty() => {
                        format!(
                            "0..{}.len()",
                            views[self.rng.below(views.len() as u64) as usize]
                        )
                    }
                    3 if !racks.is_empty() => format!("0..{}.xs.len()", racks[0]),
                    _ => format!("{}..{}", self.rng.below(3), 1 + self.rng.below(7)),
                };
                (range, T::Int)
            }
        };
        line!(self, "for {i} in {range} {{");
        self.scopes.push(vec![Var {
            name: i,
            ty,
            mutable: false,
        }]);
        self.loops += 1;
        let n = 1 + self.rng.below(3);
        for _ in 0..n {
            // The body of a loop over a view writes through the index.
            if self.rng.chance(40) {
                self.indexed_write();
            } else {
                self.stmt(d - 1);
            }
        }
        self.loops -= 1;
        self.scopes.pop();
        self.line("}");
    }

    /// An `Option[Cell]` expression: a field of a rack (`some` or `none` as its constructor made
    /// it), `none`, a `some` of a cell chosen at run time, or the call that takes two.
    fn option_expr(&mut self, cell: &str, rack: Option<&str>, d: u32) -> String {
        match self.rng.below(8) {
            0..=2 if rack.is_some() => format!(
                "{}.{}",
                rack.unwrap_or_default(),
                self.rng.pick(&["link", "alt"])
            ),
            3 => "none".to_string(),
            4 if d > 0 => format!(
                "first_of({}, {})",
                self.option_expr(cell, rack, d - 1),
                self.option_expr(cell, rack, d - 1)
            ),
            _ => format!(
                "(if {} {{ some({cell}) }} else {{ none }})",
                self.boolean(2)
            ),
        }
    }

    /// What a `some` arm does with the cell `c` it holds.
    fn some_arm(&mut self, c: &str, d: u32) {
        for _ in 0..1 + self.rng.below(2) {
            match self.rng.below(7) {
                0 => line!(self, "{c}.v = {}", self.float(2)),
                1 => line!(self, "{c}.n = {}", self.int(2)),
                2 => line!(self, "{c}.on = !{c}.on"),
                3 => {
                    if let Some(v) = self.pick_mut(T::Float) {
                        line!(self, "{v} += {c}.v")
                    }
                }
                4 => {
                    if let Some(v) = self.pick_mut(T::Int) {
                        line!(self, "{v} = {v}.wrapping_add({c}.n)")
                    }
                }
                5 => line!(self, "{c}.n = {c}.n * {}", self.int(1)),
                _ if d > 0 => {
                    let n = 1 + self.rng.below(2);
                    self.block(d - 1, n)
                }
                _ => {}
            }
        }
    }

    /// What a `none` arm does: nothing, a scalar update, a panic, or statements.
    fn none_arm(&mut self, d: u32) {
        match self.rng.below(6) {
            0 => {
                let c = self.boolean(2);
                let m = self.name("");
                line!(self, "if {c} {{ panic(\"P: {}{m}\") }}", self.me);
            }
            1 => {
                if let Some(v) = self.pick_mut(T::Float) {
                    line!(self, "{v} -= 1.0")
                }
            }
            2 if d > 0 => {
                let n = 1 + self.rng.below(2);
                self.block(d - 1, n)
            }
            _ => {}
        }
    }

    /// A `str` expression: a literal (the prefixes and extensions of each other, the empty string,
    /// a multi-byte one), the `const` string `KEY`, a `const` list's element (`KEYS` has three, the
    /// index may be out of bounds), a field and an element of a rack's list, or one of two.
    fn str_expr(&mut self, rack: Option<&str>, d: u32) -> String {
        match self.rng.below(10) {
            0..=2 => format!("\"{}\"", self.rng.pick(&STR_LITS)),
            3 if self.consts => {
                self.read_table = true;
                "KEY".to_string()
            }
            4 if self.consts => {
                self.read_table = true;
                format!("KEYS[{}]", self.const_index())
            }
            5 | 6 if rack.is_some() => format!("{}.name", rack.unwrap_or_default()),
            7 if rack.is_some() => {
                format!("{}.names[{}]", rack.unwrap_or_default(), self.index(1))
            }
            8 if d > 0 => format!(
                "(if {} {{ {} }} else {{ {} }})",
                self.boolean(2),
                self.str_expr(rack, d - 1),
                self.str_expr(rack, d - 1)
            ),
            _ => format!("\"{}\"", self.rng.pick(&STR_LITS)),
        }
    }

    /// What a branch on a string does: a scalar update, now and then a `panic` or an `assert`.
    fn str_effect(&mut self) {
        match self.rng.below(6) {
            0 => {
                let m = self.name("");
                line!(self, "panic(\"P: {}{m}\")", self.me);
            }
            1 => {
                let m = self.name("");
                line!(self, "assert({}, \"A: {}{m}\")", self.boolean(2), self.me);
            }
            2 | 3 => {
                if let Some(v) = self.pick_mut(T::Float) {
                    line!(self, "{v} += {}", self.float_leaf())
                }
            }
            _ => {
                if let Some(v) = self.pick_mut(T::Int) {
                    line!(self, "{v} = {v}.wrapping_add({})", 1 + self.rng.below(7))
                }
            }
        }
    }

    /// String statements (design 6.2: string literals and `const` strings as values passed along
    /// or compared): `==` and `!=` of two expressions, a call that takes two, a local that holds
    /// one (and is reassigned in a loop), a loop over a rack's list of strings or over `KEYS`.
    fn str_stmt(&mut self, d: u32) {
        let rack = self.refs_of(|r| r == R::Rack).first().cloned();
        let rack = rack.as_deref();
        match self.rng.below(8) {
            0..=2 => {
                let (a, b) = (self.str_expr(rack, 2), self.str_expr(rack, 2));
                let op = if self.rng.chance(30) { "!=" } else { "==" };
                line!(self, "if {a} {op} {b} {{");
                self.str_effect();
                self.line("}");
            }
            3 => {
                let (a, b) = (self.str_expr(rack, 1), self.str_expr(rack, 1));
                line!(self, "if same_str({a}, {b}) {{");
                self.str_effect();
                self.line("}");
            }
            4 => {
                let s = self.name("s");
                let (a, b) = (self.str_expr(rack, 2), self.str_expr(rack, 1));
                line!(self, "let {s}: str = {a}");
                line!(self, "if {s} == {b} {{");
                self.str_effect();
                self.line("}");
                line!(self, "if {s} != \"ab\" {{");
                self.str_effect();
                self.line("}");
            }
            5 if self.loops < 2 => {
                // A loop over a list of strings, compared with something the loop does not make.
                let w = self.name("w");
                let b = self.str_expr(rack, 1);
                let list = match (rack, self.consts && self.rng.chance(50)) {
                    (_, true) => {
                        self.read_table = true;
                        Some("KEYS".to_string())
                    }
                    (Some(r), false) => Some(format!("{r}.names")),
                    (None, false) => None,
                };
                if let Some(list) = list {
                    line!(self, "for {w} in {list} {{");
                    self.loops += 1;
                    self.scopes.push(Vec::new());
                    line!(self, "if {w} == {b} {{");
                    self.str_effect();
                    self.line("}");
                    self.scopes.pop();
                    self.loops -= 1;
                    self.line("}");
                }
            }
            6 if self.loops < 2 => {
                // A string that changes in the loop and is compared in it.
                let cur = self.name("cur");
                let (a, b, c) = (
                    self.str_expr(rack, 1),
                    self.str_expr(rack, 1),
                    self.str_expr(rack, 1),
                );
                let i = self.name("i");
                line!(self, "let mut {cur}: str = {a}");
                line!(self, "for {i} in 0..{} {{", 1 + self.rng.below(5));
                self.loops += 1;
                self.scopes.push(vec![Var {
                    name: i,
                    ty: T::Int,
                    mutable: false,
                }]);
                line!(self, "if {cur} == {b} {{");
                self.str_effect();
                self.line("}");
                line!(self, "{cur} = {c}");
                self.scopes.pop();
                self.loops -= 1;
                self.line("}");
            }
            _ => {
                let a = self.str_expr(rack, d.min(1));
                line!(self, "if {a} == \"ab\" {{");
                self.str_effect();
                self.line("}");
            }
        }
    }

    fn pick_mut(&mut self, ty: T) -> Option<String> {
        let vars: Vec<String> = self
            .scopes
            .iter()
            .flatten()
            .filter(|v| v.ty == ty && v.mutable)
            .map(|v| v.name.clone())
            .collect();
        (!vars.is_empty()).then(|| vars[self.rng.below(vars.len() as u64) as usize].clone())
    }

    /// `Option[Cell]` statements (design 6.2: `none`, `some(object)`, `match` and `if let`): a
    /// local made from a field, a `none`, a `some` or a call, then a `match` with both arms (in
    /// either order, with a guard on the `some` arm now and then), an `if let`, the same test in
    /// a counted loop (the option is not made by the loop), or a loop inside the `some` arm.
    fn option_stmt(&mut self, d: u32) {
        let cells = self.refs_of(|r| r == R::Cell);
        let rack = self.refs_of(|r| r == R::Rack).first().cloned();
        let cell = match (cells.first(), &rack) {
            (Some(c), _) => c.clone(),
            (None, Some(r)) => format!("{r}.c"),
            (None, None) => return self.write_stmt(),
        };
        let o = self.name("o");
        let e = self.option_expr(&cell, rack.as_deref(), 1);
        line!(self, "let {o}: Option[Cell] = {e}");
        let c = self.name("c");
        match self.rng.below(7) {
            0..=2 => {
                let none_first = self.rng.chance(35);
                line!(self, "match {o} {{");
                if none_first {
                    self.line("none => {");
                    self.none_arm(d);
                    self.line("}");
                }
                let guard = if self.rng.chance(25) {
                    format!(" if {c}.v > {}", self.float_leaf())
                } else {
                    String::new()
                };
                line!(self, "some({c}){guard} => {{");
                self.scopes.push(Vec::new());
                self.some_arm(&c, d);
                self.scopes.pop();
                self.line("}");
                if !guard.is_empty() {
                    line!(self, "some({c}) => {{");
                    self.some_arm(&c, d);
                    self.line("}");
                }
                if !none_first {
                    self.line("none => {");
                    self.none_arm(d);
                    self.line("}");
                }
                self.line("}");
            }
            3 | 4 => {
                line!(self, "if let some({c}) = {o} {{");
                self.scopes.push(Vec::new());
                self.some_arm(&c, d);
                self.scopes.pop();
                self.line("}");
            }
            5 if self.loops < 2 => {
                let i = self.name("i");
                line!(self, "for {i} in 0..{} {{", 1 + self.rng.below(5));
                self.loops += 1;
                self.scopes.push(vec![Var {
                    name: i,
                    ty: T::Int,
                    mutable: false,
                }]);
                // The fields the loop reads and writes through the object, which the promotion
                // pass takes only for an object that exists whenever the loop is reached (the
                // test is in the loop, the option is not made there): a loop of nothing else
                // now and then, so that it is the pass's decision that is compared.
                let plain = self.rng.chance(50);
                line!(self, "match {o} {{");
                line!(self, "some({c}) => {{");
                if plain {
                    line!(self, "{c}.v = {c}.v * 0.5 + {}", self.float_leaf());
                    line!(self, "{c}.n = {c}.n + {}", 1 + self.rng.below(3));
                } else {
                    self.some_arm(&c, 0);
                }
                self.line("}");
                self.line("none => {");
                if !plain {
                    self.none_arm(0);
                }
                self.line("}");
                self.line("}");
                self.scopes.pop();
                self.loops -= 1;
                self.line("}");
            }
            _ if self.loops < 2 => {
                line!(self, "if let some({c}) = {o} {{");
                let i = self.name("i");
                line!(self, "for {i} in 0..{} {{", 1 + self.rng.below(5));
                self.loops += 1;
                self.scopes.push(vec![Var {
                    name: i,
                    ty: T::Int,
                    mutable: false,
                }]);
                self.some_arm(&c, 0);
                self.scopes.pop();
                self.loops -= 1;
                self.line("}");
                self.line("}");
            }
            _ => {}
        }
    }

    /// A loop that reads and writes the fields of one or two cells: the shape the promotion of
    /// loop-carried fields (row 17) turns into register arithmetic. The two cells may be the
    /// same object (the aliasing variant of the harness), and the body may leave the loop early.
    /// It may call the math functions of the run-time table (pure, no barrier of the pass) on the
    /// fields. It may also call the method of a `Shape` (a dispatch whose arms are inlined: the fields of
    /// `Cell` and `Rack` reached through a receiver that may be of any of the three classes, one
    /// of them with no field at all) and write the fields of a `Rack` and of its `Cell`.
    fn field_loop(&mut self, d: u32) {
        let cells = self.refs_of(|r| r == R::Cell);
        let shape = self.refs_of(|r| r == R::Shape).first().cloned();
        let rack = self.refs_of(|r| r == R::Rack).first().cloned();
        // A cell of the parameters, or the one a rack holds (reached through a reference field).
        let c = match (cells.first(), &rack) {
            (Some(c), _) => c.clone(),
            (None, Some(r)) => format!("{r}.c"),
            (None, None) => return self.write_stmt(),
        };
        let o = match &rack {
            _ if cells.len() > 1 && self.rng.chance(60) => cells[1].clone(),
            Some(r) if self.rng.chance(30) => format!("{r}.c"),
            _ => c.clone(),
        };
        let i = self.name("i");
        line!(self, "for {i} in 0..{} {{", 1 + self.rng.below(6));
        self.scopes.push(vec![Var {
            name: i,
            ty: T::Int,
            mutable: false,
        }]);
        self.loops += 1;
        if let Some(s) = &shape
            && self.rng.chance(50)
        {
            line!(self, "{c}.v = {c}.v * 0.5 + {s}.area({o}.v)");
        }
        for _ in 0..1 + self.rng.below(3) {
            match self.rng.below(16) {
                0 => line!(self, "{c}.v = {c}.v * 0.5 + {}", self.float_leaf()),
                1 => line!(self, "{c}.n = {c}.n + {}", 1 + self.rng.below(3)),
                2 => line!(self, "{c}.on = !{c}.on"),
                3 => line!(self, "{o}.v = {o}.v + {c}.v"),
                4 => line!(self, "{c}.n = {c}.n + {o}.n"),
                5 => line!(self, "if {c}.n > {} {{ break }}", self.rng.below(6)),
                6 => line!(self, "if {c}.on {{ {o}.v = {o}.v - 1.0 }}"),
                7 if d > 0 => self.stmt(d - 1),
                9 if shape.is_some() => {
                    let s = shape.as_deref().unwrap_or_default();
                    line!(self, "{c}.v = {c}.v * 0.5 + {s}.area({o}.v)")
                }
                10 if rack.is_some() => {
                    let r = rack.as_deref().unwrap_or_default();
                    line!(self, "{r}.k = {r}.k * 0.5 + {c}.v")
                }
                11 if rack.is_some() => {
                    let r = rack.as_deref().unwrap_or_default();
                    line!(self, "{r}.c.n = {r}.c.n + {o}.n")
                }
                // The pure math calls of the run-time table (row 19): no barrier for the
                // promotion, so the fields of the loop are carried across them.
                12 => {
                    let m = *self.rng.pick(&MATH1);
                    line!(self, "{c}.v = {o}.v.{m}() * 0.5 + {c}.v")
                }
                13 => {
                    let m = *self.rng.pick(&MATH2);
                    line!(self, "{c}.v = {c}.v.{m}({o}.v) * 0.25")
                }
                14 => {
                    let m = *self.rng.pick(&["floor", "ceil", "round", "trunc"]);
                    line!(self, "{c}.v = {o}.v.{m}() + {c}.v * 0.5")
                }
                15 => line!(self, "{c}.v = {c}.v.min({o}.v).max(-8.0) % 3.5 + {o}.v"),
                _ => line!(self, "{c}.v = {c}.v + {}", self.float(1)),
            }
        }
        self.loops -= 1;
        self.scopes.pop();
        self.line("}");
    }

    /// A write at the index of the innermost loop variable (the idiom of the DSP loops).
    fn indexed_write(&mut self) {
        let Some(i) = self
            .scopes
            .iter()
            .flatten()
            .rev()
            .find(|v| v.ty == T::Int && !v.mutable && v.name.starts_with('i'))
            .map(|v| v.name.clone())
        else {
            return;
        };
        let f64s = self.refs_of(|r| matches!(r, R::F64(V::Buf | V::Mut)));
        let f32s = self.refs_of(|r| matches!(r, R::F32(V::Buf | V::Mut)));
        let e = self.float(2);
        if !f64s.is_empty() && self.rng.chance(60) {
            let b = &f64s[self.rng.below(f64s.len() as u64) as usize];
            let rhs = if self.rng.chance(50) {
                format!("{b}[{i}] * {}", self.float_leaf())
            } else {
                e
            };
            line!(self, "{b}[{i}] = {rhs}");
        } else if !f32s.is_empty() {
            let b = &f32s[self.rng.below(f32s.len() as u64) as usize];
            line!(
                self,
                "{b}[{i}] = f32(float({b}[{i}]) * {})",
                self.float_leaf()
            );
        }
    }

    fn write_stmt(&mut self) {
        match self.rng.below(14) {
            0 => {
                let cells = self.refs_of(|r| r == R::Cell);
                if let Some(c) = cells.first() {
                    match self.rng.below(3) {
                        0 => line!(self, "{c}.v = {}", self.float(2)),
                        1 => line!(self, "{c}.n = {}", self.int(2)),
                        _ => line!(self, "{c}.on = {}", self.boolean(2)),
                    }
                }
            }
            1 => {
                let racks = self.refs_of(|r| r == R::Rack);
                if let Some(r) = racks.first() {
                    match self.rng.below(7) {
                        0 => line!(self, "{r}.k = {}", self.float(2)),
                        1 => line!(self, "{r}.xs[{}] = {}", self.index(1), self.float(2)),
                        2 => line!(self, "{r}.ns[{}] = {}", self.index(1), self.int(2)),
                        3 => line!(self, "{r}.c.v = {}", self.float(2)),
                        4 => line!(self, "{r}.level.store({})", self.float(2)),
                        5 => line!(self, "{r}.hits.store({})", self.int(2)),
                        _ => {
                            line!(self, "{r}.pv.set({}, {})", self.index(1), self.float(2))
                        }
                    }
                }
            }
            2..=4 => {
                let f64s = self.refs_of(|r| matches!(r, R::F64(V::Buf | V::Mut)));
                if let Some(b) = f64s.first() {
                    line!(self, "{b}[{}] = {}", self.index(1), self.float(2));
                }
            }
            5 => {
                let f32s = self.refs_of(|r| matches!(r, R::F32(V::Buf | V::Mut)));
                if let Some(b) = f32s.first() {
                    line!(
                        self,
                        "{b}[{}] = f32({} * 1.0)",
                        self.index(1),
                        self.float(2)
                    );
                }
            }
            6 => {
                let i32s = self.refs_of(|r| r == R::I32);
                if let Some(b) = i32s.first() {
                    line!(self, "{b}[{}] = i32({} + 0)", self.index(1), self.int(2));
                }
            }
            7 => {
                let u8s = self.refs_of(|r| r == R::U8);
                if let Some(b) = u8s.first() {
                    line!(self, "{b}[{}] = u8({} + 0)", self.index(1), self.int(2));
                }
            }
            8 => {
                let i64s = self.refs_of(|r| r == R::I64);
                if let Some(b) = i64s.first() {
                    line!(self, "{b}[{}] = {}", self.index(1), self.int(2));
                }
            }
            9..=10 => self.bulk(),
            _ => {
                let v = self.name("v");
                let ty = *self.rng.pick(&[T::Int, T::Float]);
                let e = self.expr_of(ty, 3);
                line!(self, "let mut {v} = {e}");
                self.scopes.last_mut().expect("a scope").push(Var {
                    name: v,
                    ty,
                    mutable: true,
                });
            }
        }
    }

    /// A bulk operation of float views (the lengths may differ: that is a fault).
    fn bulk(&mut self) {
        let dst = self.refs_of(|r| matches!(r, R::F64(V::Buf | V::Mut)));
        let src = self.refs_of(|r| matches!(r, R::F64(_)));
        let Some(d) = dst.first().cloned() else {
            return;
        };
        let s = src[self.rng.below(src.len() as u64) as usize].clone();
        let k = self.float_leaf();
        let op = self.rng.below(5);
        self.loose |= matches!(op, 1 | 3 | 4);
        match op {
            0 => line!(self, "{d}.fill({k})"),
            1 => line!(self, "{d}.scale({k})"),
            2 => line!(self, "{d}.copy_from({s})"),
            3 => line!(self, "{d}.add_from({s}, {k})"),
            _ => line!(self, "{d}.scale_from({s}, {k})"),
        }
    }

    // ---- functions ----

    fn function(&mut self, idx: usize) {
        let name = format!("g{idx}");
        self.me = name.clone();
        let mut params = Vec::new();
        let mut text = Vec::new();
        self.scopes = vec![Vec::new()];
        self.refs.clear();
        for _ in 0..self.rng.below(4) {
            let ty = *self
                .rng
                .pick(&[T::Int, T::Float, T::Bool, T::Int, T::Float]);
            let p = self.name("p");
            text.push(format!(
                "{p}: {}",
                match ty {
                    T::Int => "int",
                    T::Float => "float",
                    T::Bool => "bool",
                }
            ));
            self.scopes[0].push(Var {
                name: p,
                ty,
                mutable: false,
            });
            params.push(Param::S(ty));
        }
        let choices = [
            R::Cell,
            R::Rack,
            R::Shape,
            R::F64(V::Buf),
            R::F64(V::Mut),
            R::F64(V::Slice),
            R::F32(V::Buf),
            R::F32(V::Mut),
            R::F32(V::Slice),
            R::I32,
            R::U8,
            R::I64,
        ];
        for _ in 0..self.rng.below(3) {
            let r = *self.rng.pick(&choices);
            let p = self.name("r");
            text.push(format!("{p}: {}", r.ty()));
            self.refs.push((p, r));
            params.push(Param::Ref(r));
        }
        let ret = match self.rng.below(4) {
            0 => None,
            1 => Some(T::Int),
            2 => Some(T::Float),
            _ => Some(T::Bool),
        };
        self.ret = ret;
        let r = match ret {
            None => String::new(),
            Some(T::Int) => " -> int".to_string(),
            Some(T::Float) => " -> float".to_string(),
            Some(T::Bool) => " -> bool".to_string(),
        };
        let _ = writeln!(self.out, "fn {name}({}){r} {{", text.join(", "));
        let n = 2 + self.rng.below(5);
        for _ in 0..n {
            self.stmt(3);
        }
        if let Some(t) = ret {
            let e = self.expr_of(t, 3);
            line!(self, "return {e}");
        }
        self.line("}");
        self.fns.push(Sig { name, params, ret });
    }
}

/// A program from `rng`, and the generator back (its recorded draws are the bytes that make the
/// same program through [`Rng::from_bytes`]).
pub fn program(rng: Rng) -> (Generated, Rng) {
    let mut g = Gen {
        rng,
        out: String::new(),
        fns: Vec::new(),
        scopes: Vec::new(),
        refs: Vec::new(),
        uid: 0,
        loops: 0,
        me: String::new(),
        ret: None,
        consts: false,
        read_table: false,
        loose: false,
    };
    // The const table needs an activated graph, which has no frozen variant (`diff::run_in`):
    // a part of the programs only.
    g.consts = g.rng.chance(30);
    let n = 2 + g.rng.below(4) as usize;
    for i in 0..n {
        g.function(i);
    }
    (
        Generated {
            src: format!("{PRELUDE}{}", g.out),
            roots: g.fns.iter().map(|f| f.name.clone()).collect(),
            makers: vec!["mk_cell", "mk_rack", "mk_shape"],
            activate: g.read_table.then_some("mk_rack"),
            loose: g.loose,
        },
        g.rng,
    )
}

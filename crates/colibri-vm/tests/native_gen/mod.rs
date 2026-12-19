//! The generator of the differential tests of the native tier, and the comparison they make.
//!
//! Shared by `tests/native_diff.rs` (programs from seeds, in the normal test suite) and by the
//! `native_diff` target of the `fuzz/` crate (programs from the bytes libFuzzer mutates, which
//! includes this file with a `#[path]`): so it uses nothing but `colibri_vm` and the standard
//! library.
//!
//! A program has scalar functions (integer and float arithmetic with edge values, comparisons,
//! branches, counted and `while` loops, early returns, calls between functions, recursion) and
//! functions of boxed values, which is where the native tier compiles object, list and string
//! access inline or by helper (PRs 237 to 240): lists (push, pop, index, assignment, iteration,
//! `map`, `fold`, `sort` and others), strings (building, `contains`, interpolation), structs
//! (copied on assignment), classes (fields, methods, a linked list of optional objects, a `Drop`
//! hook that prints), closures (capturing by value and by reference, returned from a function,
//! kept in a list, passed to the list methods), maps (index read and write, a missing key),
//! tuples, `match` on integers, float locals and fields, and `break`, `continue` and `return`
//! from inside loops. Half of the boxed functions are lean (see [`LEAN`]): native code runs
//! their loops, where the inline paths are. All of them run in the interpreter and as native
//! code, and must agree on everything a program can see: the output, the panic, its trace, the
//! bits of the floats given to `observe` (a host function) and the steps used.
//!
//! Every draw of the generator is one `u16`. [`Rng::seeded`] makes them from a seed and records
//! them, [`Rng::from_bytes`] reads them (two bytes each, little endian, zero once the bytes are
//! used up): the bytes a seeded run recorded make the same program, which is how the seed corpus
//! of the fuzz target is made.
// Each user of this file uses a part of it.
#![allow(dead_code)]

use colibri_vm::{NativeMode, Options, Outcome, run_source_native};

/// The source of every random choice of a generated program.
pub struct Rng {
    /// The bytes of a program from the fuzzer, and the position in them; `None` for a seeded one.
    bytes: Option<(Vec<u8>, usize)>,
    state: u64,
    /// What a seeded generator drew, as the bytes that make the same draws.
    recorded: Vec<u8>,
}

impl Rng {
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

    pub fn from_bytes(data: &[u8]) -> Rng {
        Rng {
            bytes: Some((data.to_vec(), 0)),
            state: 0,
            recorded: Vec::new(),
        }
    }

    /// The next 64 bits of a seeded generator (for what is not part of a program: the budgets).
    pub fn next_u64(&mut self) -> u64 {
        self.state ^= self.state << 13;
        self.state ^= self.state >> 7;
        self.state ^= self.state << 17;
        self.state
    }

    /// The bytes that make a [`Rng::from_bytes`] generator draw what this one did.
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
        let v = self.next_u64() >> 48;
        self.recorded.extend_from_slice(&(v as u16).to_le_bytes());
        v
    }

    pub fn below(&mut self, n: u64) -> u64 {
        self.draw() % n
    }

    pub fn chance(&mut self, percent: u64) -> bool {
        self.below(100) < percent
    }

    pub fn pick<'a, T>(&mut self, items: &'a [T]) -> &'a T {
        &items[self.below(items.len() as u64) as usize]
    }
}

/// A generator of one program: `n_fns` integer functions (each may call the ones before it, and
/// itself with a smaller argument), a float function, functions of boxed values, and a `main`
/// that calls them in loops.
pub struct Gen {
    rng: Rng,
    /// Functions defined so far: name, parameter count, recursive.
    fns: Vec<(String, usize, bool)>,
    out: String,
    /// Statements nest only so deep.
    depth: u32,
    /// The recursive function being defined: its name and the arguments after the first.
    me: String,
    me_tail: String,
    /// Integer expressions a function may read but not assign (`xs.len()`, `p0.x`, ...).
    extra: Vec<String>,
    /// Makes the names of locals unique within a function.
    uid: u32,
    /// How many of the scalar functions a boxed function calls (a call that panics, on a division
    /// by zero, ends the program, so most boxed functions call none).
    callable: usize,
    /// The boxed function being defined uses only what native code runs itself (no closures, no
    /// built-in methods, no `print`): see [`LEAN`].
    lean: bool,
    /// How many loops the statement being generated is in (`break` and `continue` need one).
    loops: u32,
}

/// The statements of a lean boxed function (the choices of `boxed_stmts`). Native code leaves
/// for the interpreter at an instruction it does not compile (a closure is made or called, a
/// built-in method such as `xs.pop()` or `s0.contains(..)`, `print`), and enters again only at a
/// function start or a loop head, where the compiler may also decline the entry (no entry worth
/// it): a boxed function that makes its closures first runs its loops in the interpreter. Half
/// of the boxed functions leave all that out, so that their loops run natively, inline paths
/// included.
const LEAN: &[u64] = &[
    0, 1, 2, 3, 5, 6, 7, 9, 10, 11, 12, 13, 14, 15, 16, 17, 18, 25, 26, 27, 28, 29, 31, 32, 33, 34,
    35, 36, 37, 38, 39, 40,
];

/// Float literals of boxed code (no zero: a field divided by it would only make `inf`s).
const FLOATS: &[&str] = &["0.5", "1.5", "2.0", "0.1", "3.25", "-0.75"];

const EDGES: &[&str] = &[
    "0",
    "1",
    "2",
    "-1",
    "7",
    "-7",
    "100",
    "9223372036854775807",
    "(-9223372036854775807 - 1)",
    "4611686018427387904",
    "3037000500",
];

impl Gen {
    fn int_lit(&mut self) -> String {
        if self.rng.chance(15) {
            (*self.rng.pick(EDGES)).to_string()
        } else {
            let v = self.rng.below(21) as i64 - 8;
            if v < 0 {
                format!("({v})")
            } else {
                v.to_string()
            }
        }
    }

    fn int_expr(&mut self, vars: &[String], d: u32, callable: usize) -> String {
        if d == 0 || self.rng.chance(25) {
            return if !self.extra.is_empty() && self.rng.chance(25) {
                self.rng.pick(&self.extra).clone()
            } else if !vars.is_empty() && self.rng.chance(70) {
                self.rng.pick(vars).clone()
            } else {
                self.int_lit()
            };
        }
        match self.rng.below(12) {
            0..=3 => {
                let op = *self.rng.pick(&["+", "-", "*"]);
                let (a, b) = (
                    self.int_expr(vars, d - 1, callable),
                    self.int_expr(vars, d - 1, callable),
                );
                if op == "*" && self.rng.chance(85) {
                    // Most products stay small, so that programs get past them.
                    format!("(({a} % 1000) * ({b} % 1000))")
                } else {
                    format!("({a} {op} {b})")
                }
            }
            4 | 5 => {
                let op = *self.rng.pick(&["/", "%"]);
                let a = self.int_expr(vars, d - 1, callable);
                // Mostly a divisor that is not zero, so that programs get past it.
                let b = if self.rng.chance(80) {
                    let e = self.int_expr(vars, d - 1, callable);
                    format!("(({e}) % 5 + 6)")
                } else {
                    self.int_expr(vars, d - 1, callable)
                };
                format!("({a} {op} {b})")
            }
            6 => format!("(-{})", self.int_expr(vars, d - 1, callable)),
            7 | 8 if callable > 0 => {
                let k = self.rng.below(callable as u64) as usize;
                let (name, n, rec) = self.fns[k].clone();
                let args: Vec<String> = (0..n)
                    .map(|j| {
                        // Arguments are kept small, so that the calls do not all overflow, and
                        // the depth of a recursion smaller.
                        let e = self.int_expr(vars, d - 1, callable);
                        let m = if rec && j == n - 1 { 3 } else { 50 };
                        format!("({e}) % {m}")
                    })
                    .collect();
                format!("{name}({})", args.join(", "))
            }
            _ => self.int_lit(),
        }
    }

    fn bool_expr(&mut self, vars: &[String], d: u32, callable: usize) -> String {
        match self.rng.below(8) {
            0 if d > 0 => format!("!({})", self.bool_expr(vars, d - 1, callable)),
            1 if d > 0 => {
                let op = *self.rng.pick(&["&&", "||"]);
                let (a, b) = (
                    self.bool_expr(vars, d - 1, callable),
                    self.bool_expr(vars, d - 1, callable),
                );
                format!("({a} {op} {b})")
            }
            _ => {
                let op = *self.rng.pick(&["<", "<=", ">", ">=", "==", "!="]);
                let (a, b) = (
                    self.int_expr(vars, 1.min(d), callable),
                    self.int_expr(vars, 1.min(d), callable),
                );
                format!("{a} {op} {b}")
            }
        }
    }

    fn line(&mut self, indent: usize, text: &str) {
        for _ in 0..indent {
            self.out.push_str("    ");
        }
        self.out.push_str(text);
        self.out.push('\n');
    }

    /// Statements over `vars` (all `mut` ints). `me` is the function being defined (for a
    /// recursive call), `callable` how many earlier functions may be called.
    fn stmts(&mut self, indent: usize, vars: &mut Vec<String>, callable: usize, n: u64, rec: bool) {
        for _ in 0..n {
            let target = self.rng.pick(vars).clone();
            match self.rng.below(14) {
                0..=3 => {
                    let e = self.int_expr(vars, 3, callable);
                    // Values are mostly kept in a range where sums do not overflow.
                    let e = if self.rng.chance(85) {
                        format!("({e}) % 1000003")
                    } else {
                        e
                    };
                    self.line(indent, &format!("{target} = {e}"));
                }
                4 | 5 => {
                    let op = *self.rng.pick(&["+=", "-=", "*="]);
                    let e = self.int_expr(vars, 2, callable);
                    let e = if op == "*=" && self.rng.chance(85) {
                        format!("({e}) % 9")
                    } else {
                        e
                    };
                    self.line(indent, &format!("{target} {op} {e}"));
                }
                6 => {
                    let name = format!("v{}", vars.len());
                    let e = self.int_expr(vars, 2, callable);
                    self.line(indent, &format!("let mut {name} = {e}"));
                    vars.push(name);
                }
                7 | 8 if self.depth < 3 => {
                    self.depth += 1;
                    let c = self.bool_expr(vars, 2, callable);
                    self.line(indent, &format!("if {c} {{"));
                    let mut inner = vars.clone();
                    let k = 1 + self.rng.below(3);
                    self.stmts(indent + 1, &mut inner, callable, k, rec);
                    if self.rng.chance(40) {
                        self.line(indent, "} else {");
                        let mut inner = vars.clone();
                        let k = 1 + self.rng.below(3);
                        self.stmts(indent + 1, &mut inner, callable, k, rec);
                    }
                    self.line(indent, "}");
                    self.depth -= 1;
                }
                9 | 10 if self.depth < 2 => {
                    self.depth += 1;
                    let i = format!("i{}", self.depth);
                    let range = if self.rng.chance(50) { "..=" } else { ".." };
                    let end = if self.rng.chance(50) {
                        self.rng.below(9).to_string()
                    } else {
                        format!("({}) % 9", self.int_expr(vars, 1, callable))
                    };
                    self.line(indent, &format!("for {i} in 0{range}{end} {{"));
                    let mut inner = vars.clone();
                    // The loop variable cannot be assigned to; a copy of it can.
                    let copy = format!("c{}", self.depth);
                    self.line(indent + 1, &format!("let mut {copy} = {i}"));
                    inner.push(copy);
                    let k = 1 + self.rng.below(3);
                    self.stmts(indent + 1, &mut inner, callable, k, rec);
                    self.line(indent, "}");
                    self.depth -= 1;
                }
                11 if self.depth < 2 => {
                    self.depth += 1;
                    let w = format!("w{}", self.depth);
                    self.line(indent, &format!("let mut {w} = 0"));
                    let c = self.bool_expr(vars, 1, callable);
                    self.line(indent, &format!("while {w} < 6 && {c} {{"));
                    let mut inner = vars.clone();
                    let k = 1 + self.rng.below(3);
                    self.stmts(indent + 1, &mut inner, callable, k, rec);
                    self.line(indent + 1, &format!("{w} += 1"));
                    self.line(indent, "}");
                    self.depth -= 1;
                }
                12 => {
                    let c = self.bool_expr(vars, 1, callable);
                    let e = self.int_expr(vars, 2, callable);
                    self.line(indent, &format!("if {c} {{ return {e} }}"));
                }
                13 if rec => {
                    let c = self.bool_expr(vars, 1, callable);
                    let e = self.int_expr(vars, 1, callable);
                    self.line(
                        indent,
                        &format!(
                            "if {c} && n > 0 {{ {target} += {}({e}{}, n - 1) }}",
                            self.me, self.me_tail
                        ),
                    );
                }
                _ => {
                    let e = self.int_expr(vars, 2, callable);
                    self.line(indent, &format!("{target} = {e}"));
                }
            }
        }
    }

    fn int_fn(&mut self, k: usize) {
        let nparams = 1 + self.rng.below(3) as usize;
        let name = format!("f{k}");
        let rec = self.rng.chance(25);
        let mut params: Vec<String> = (0..nparams).map(|i| format!("p{i}")).collect();
        let sig: Vec<String> = params.iter().map(|p| format!("mut {p}: int")).collect();
        // A recursive function has a depth parameter `n` that counts down.
        let sig = if rec {
            format!("{}, n: int", sig.join(", "))
        } else {
            sig.join(", ")
        };
        self.out.push_str(&format!("fn {name}({sig}) -> int {{\n"));
        self.me = name.clone();
        self.me_tail = (1..nparams).map(|i| format!(", p{i}")).collect();
        let mut vars = std::mem::take(&mut params);
        vars.push("acc".to_string());
        self.line(1, "let mut acc = 0");
        let n = 2 + self.rng.below(5);
        let callable = k;
        self.stmts(1, &mut vars, callable, n, rec);
        let ret = self.int_expr(&vars, 3, callable);
        self.line(1, &format!("return {ret}"));
        self.out.push_str("}\n");
        self.fns
            .push((name, if rec { nparams + 1 } else { nparams }, rec));
    }

    fn float_fn(&mut self, k: usize) {
        let name = format!("g{k}");
        let ops = ["+", "-", "*", "/"];
        let lit = |r: &mut Rng| {
            [
                "0.5",
                "1.5",
                "2.0",
                "0.1",
                "3.25",
                "1000000.0",
                "0.0",
                "(0.0 / 0.0)",
            ][r.below(8) as usize]
        };
        let mut body = String::new();
        body.push_str(&format!(
            "fn {name}(a: float, b: float) -> float {{\n    let mut x = a\n    let mut y = b\n"
        ));
        for _ in 0..(2 + self.rng.below(4)) {
            let target = if self.rng.chance(50) { "x" } else { "y" };
            let (l, r) = (
                if self.rng.chance(50) { "x" } else { "y" },
                if self.rng.chance(50) {
                    lit(&mut self.rng).to_string()
                } else {
                    "a".to_string()
                },
            );
            let op = ops[self.rng.below(4) as usize];
            // Either operand may be negated: `(-x) * (-y)` is the shape Cranelift rewrites to
            // `x * y`, which changes the sign of a NaN (`main` observes the results).
            let neg = |rng: &mut Rng, e: String| {
                if rng.chance(40) { format!("(-{e})") } else { e }
            };
            let (l, r) = (neg(&mut self.rng, l.to_string()), neg(&mut self.rng, r));
            if self.rng.chance(25) {
                let cmp = ["<", ">", "<=", ">="][self.rng.below(4) as usize];
                body.push_str(&format!("    if x {cmp} y {{ {target} = {l} {op} {r} }} else {{ {target} = {r} {op} {l} }}\n"));
            } else {
                body.push_str(&format!("    {target} = {l} {op} {r}\n"));
            }
        }
        // No `observe` here: the native tier has no lowering of a host call, so the code would
        // leave at it, and the rest of the function (its `return`) would never run natively.
        // `main` observes what the function returns (see `program`).
        body.push_str("    return x + y\n}\n");
        self.out.push_str(&body);
    }

    /// An index into the list `xs`, in range when it is not empty.
    fn index(&mut self, vars: &[String]) -> String {
        let e = self.int_expr(vars, 1, 0);
        format!("(({e}) % xs.len() + xs.len()) % xs.len()")
    }

    fn small(&mut self, vars: &[String]) -> String {
        let e = self.int_expr(vars, 2, self.callable);
        format!("(({e}) % 100)")
    }

    /// A key of the map `mp`: mostly one of the keys 0 to 3, which it always has.
    fn key(&mut self, vars: &[String]) -> String {
        let e = self.int_expr(vars, 1, 0);
        if self.rng.chance(80) {
            format!("((({e}) % 4 + 4) % 4)")
        } else {
            format!("(({e}) % 9)")
        }
    }

    fn id(&mut self, base: &str) -> String {
        self.uid += 1;
        format!("{base}{}", self.uid)
    }

    /// Statements over the boxed state of a boxed function (`xs`, `s0`, `p0`, `o0`, `head`, `bump`,
    /// `add`, `cl`, `dh`, `c0`) and its integer variables `vars`.
    fn boxed_stmts(&mut self, indent: usize, vars: &[String], n: u64) {
        for _ in 0..n {
            let t = self.rng.pick(vars).clone();
            let choice = if self.lean {
                *self.rng.pick(LEAN)
            } else {
                self.rng.below(41)
            };
            match choice {
                0 | 1 => {
                    let e = self.small(vars);
                    self.line(indent, &format!("xs.push({e})"));
                    self.line(indent, "if xs.len() > 40 { xs.clear() }");
                }
                2 | 3 => {
                    let ix = self.index(vars);
                    let on = self.rng.chance(50);
                    if self.rng.chance(15) {
                        // Not guarded: the index may be out of range, and the panic must agree.
                        let e = self.int_expr(vars, 1, 0);
                        self.line(indent, &format!("{t} += xs[{e}] % 100"));
                    } else if on {
                        self.line(
                            indent,
                            &format!("if xs.len() > 0 {{ {t} += xs[{ix}] % 1000 }}"),
                        );
                    } else {
                        let e = self.small(vars);
                        self.line(indent, &format!("if xs.len() > 0 {{ xs[{ix}] = {e} }}"));
                    }
                }
                4 => {
                    let v = self.id("v");
                    self.line(
                        indent,
                        &format!("if let some({v}) = xs.pop() {{ {t} += {v} }}"),
                    );
                }
                5 if self.depth < 2 => {
                    let v = self.id("v");
                    self.line(indent, &format!("for {v} in xs {{ {t} += {v} % 100 }}"));
                }
                6 | 7 => {
                    let e = self.small(vars);
                    self.line(indent, &format!("s0 = s0 + \"x{{{e}}}\""));
                    self.line(indent, "if s0.len() > 30 { s0 = \"r\" }");
                }
                8 => {
                    let k = self.rng.below(5);
                    match self.rng.below(4) {
                        0 => self.line(indent, &format!("if s0.contains(\"x{k}\") {{ {t} += 1 }}")),
                        1 => self.line(indent, &format!("{t} += s0.len()")),
                        2 => self.line(
                            indent,
                            &format!("if s0 != \"seed\" && s0 > \"s\" {{ {t} += {k} }}"),
                        ),
                        _ => self.line(indent, &format!("{t} += s0.split(\"x\").len()")),
                    }
                }
                9 | 10 => {
                    let e = self.small(vars);
                    let which = if self.rng.chance(50) { "x" } else { "y" };
                    let op = *self.rng.pick(&["=", "+=", "-="]);
                    self.line(indent, &format!("p0.{which} {op} {e}"));
                }
                11 => {
                    // A struct is copied by an assignment: the copy changes, the original does not.
                    let q = self.id("q");
                    let e = self.small(vars);
                    self.line(indent, &format!("let mut {q} = p0"));
                    self.line(indent, &format!("{q}.x = {e}"));
                    self.line(indent, &format!("{t} += p0.x + {q}.x - {q}.y"));
                }
                12 => {
                    let e = self.small(vars);
                    self.line(indent, &format!("o0.add({e})"));
                    self.line(indent, "if o0.n > 40 { o0.reset() }");
                }
                13 => self.line(indent, &format!("{t} += o0.sum() % 1000")),
                14 => {
                    self.line(indent, "o0.name = o0.name + \"y\"");
                    self.line(indent, &format!("{t} += o0.name.len()"));
                    self.line(indent, "if o0.name.len() > 20 { o0.name = \"b\" }");
                }
                15 | 16 => {
                    let e = self.small(vars);
                    self.line(
                        indent,
                        &format!("head = some(Cell {{ v: {e}, next: head }})"),
                    );
                }
                17 => {
                    let (cur, c) = (self.id("cur"), self.id("nd"));
                    self.line(indent, &format!("let mut {cur} = head"));
                    self.line(
                        indent,
                        &format!(
                            "while let some({c}) = {cur} {{ {t} += {c}.v; {cur} = {c}.next }}"
                        ),
                    );
                }
                18 if self.rng.chance(40) => self.line(indent, "head = none"),
                19 => {
                    let e = self.small(vars);
                    self.line(indent, &format!("add({e})"));
                }
                20 => {
                    let e = self.small(vars);
                    self.line(indent, &format!("{t} += c0({e}) % 1000"));
                }
                21 => {
                    let e = self.small(vars);
                    self.line(indent, &format!("if cl.len() < 12 {{ cl.push(mk({e})) }}"));
                }
                22 => {
                    let e = self.small(vars);
                    self.line(indent, &format!("for f in cl {{ {t} += f({e}) % 1000 }}"));
                }
                23 => {
                    let k = self.rng.below(9) as i64 - 3;
                    let m = self.rng.below(6) + 2;
                    let l = self.id("l");
                    match self.rng.below(9) {
                        0 => self.line(indent, "xs.reverse()"),
                        1 => self.line(indent, "xs.sort()"),
                        2 => self.line(indent, "xs.dedup()"),
                        3 => self.line(
                            indent,
                            &format!("xs.retain(fn(z: int) -> bool => z % {m} != 0)"),
                        ),
                        4 => self.line(
                            indent,
                            &format!(
                                "{t} += xs.fold(0, fn(a: int, z: int) -> int => (a + z * ({k})) % 100003)"
                            ),
                        ),
                        5 => {
                            self.line(
                                indent,
                                &format!("let {l} = xs.map(fn(z: int) -> int => z % {m} + ({k}))"),
                            );
                            self.line(indent, &format!("{t} += {l}.len() + {l}.sum()"));
                        }
                        6 => self.line(
                            indent,
                            &format!("if xs.any(fn(z: int) -> bool => z > {m}) {{ {t} += 1 }}"),
                        ),
                        7 => self.line(indent, &format!("if let some(m) = xs.max() {{ {t} += m }}")),
                        _ => {
                            self.line(
                                indent,
                                &format!("let {l} = xs.filter(fn(z: int) -> bool => z % {m} == 0)"),
                            );
                            self.line(indent, &format!("{t} += {l}.len()"));
                        }
                    }
                }
                24 => {
                    let e = self.small(vars);
                    if self.rng.chance(50) {
                        self.line(indent, &format!("xs.insert(0, {e})"));
                    } else {
                        let ix = self.index(vars);
                        self.line(
                            indent,
                            &format!("if xs.len() > 1 {{ {t} += xs.remove({ix}) }}"),
                        );
                    }
                }
                25 => {
                    let e = self.small(vars);
                    self.line(indent, &format!("dh = D {{ id: {e} }}"));
                }
                26 if self.depth < 3 => {
                    self.depth += 1;
                    let c = self.bool_expr(vars, 2, self.callable);
                    self.line(indent, &format!("if {c} {{"));
                    let inner = vars.to_vec();
                    let k = 1 + self.rng.below(3);
                    self.boxed_stmts(indent + 1, &inner, k);
                    if self.rng.chance(40) {
                        self.line(indent, "} else {");
                        let inner = vars.to_vec();
                        let k = 1 + self.rng.below(3);
                        self.boxed_stmts(indent + 1, &inner, k);
                    }
                    self.line(indent, "}");
                    self.depth -= 1;
                }
                27 | 28 if self.depth < 2 => {
                    self.depth += 1;
                    self.loops += 1;
                    let i = format!("i{}", self.depth);
                    let end = 1 + self.rng.below(6);
                    self.line(indent, &format!("for {i} in 0..{end} {{"));
                    // The copy is a local of the function (see `boxed_fn`).
                    let copy = format!("c{}", self.depth);
                    self.line(indent + 1, &format!("{copy} = {i}"));
                    let mut inner = vars.to_vec();
                    inner.push(copy);
                    let k = 1 + self.rng.below(4);
                    self.boxed_stmts(indent + 1, &inner, k);
                    self.line(indent, "}");
                    self.loops -= 1;
                    self.depth -= 1;
                }
                29 => {
                    // A scoped object with a `Drop` hook: it drops where the block ends.
                    let e = self.small(vars);
                    let d = self.id("d");
                    self.line(
                        indent,
                        &format!("if {e} % 3 == 0 {{ let {d} = D {{ id: {e} }} }}"),
                    );
                }
                30 => match self.rng.below(7) {
                    0 => self.line(indent, "print(xs)"),
                    1 => self.line(indent, "print(s0)"),
                    2 => self.line(indent, "print(p0)"),
                    3 => self.line(indent, "print(o0.name)"),
                    4 => self.line(indent, "print(mp)"),
                    5 => self.line(indent, "print(pf)"),
                    _ => self.line(indent, &format!("print({t})")),
                },
                32 => {
                    // Keys 0 to 3 are always there; others are added.
                    let key = self.key(vars);
                    let e = self.small(vars);
                    self.line(indent, &format!("mp[{key}] = {e}"));
                }
                33 => {
                    let key = self.key(vars);
                    if self.rng.chance(15) {
                        // A key that may be missing: the panic must agree.
                        let e = self.int_expr(vars, 1, 0);
                        self.line(indent, &format!("{t} += mp[({e}) % 9] % 1000"));
                    } else if !self.lean && self.rng.chance(30) {
                        let v = self.id("v");
                        self.line(
                            indent,
                            &format!("if let some({v}) = mp.get({key} + 2) {{ {t} += {v} }}"),
                        );
                    } else {
                        self.line(indent, &format!("{t} += mp[{key}] % 1000"));
                    }
                }
                34 => {
                    let (tp, u, w) = (self.id("tp"), self.id("u"), self.id("w"));
                    let e = self.small(vars);
                    self.line(indent, &format!("let {tp} = ({t}, {e}, s0.len())"));
                    self.line(indent, &format!("let ({u}, {w}, _) = {tp}"));
                    self.line(indent, &format!("{t} = ({u} - {w} + {tp}.2) % 1000003"));
                }
                35 => {
                    let e = self.int_expr(vars, 2, self.callable);
                    let (k, f) = (self.rng.below(5), self.small(vars));
                    self.line(indent, &format!("match ({e}) % 6 {{"));
                    self.line(indent + 1, &format!("0 => {t} += 1"));
                    self.line(indent + 1, &format!("1 | -1 => {t} -= {k}"));
                    self.line(indent + 1, &format!("2..=4 => {t} += {f}"));
                    self.line(indent + 1, "_ => {}");
                    self.line(indent, "}");
                }
                36 => {
                    let (a, b) = (*self.rng.pick(FLOATS), *self.rng.pick(FLOATS));
                    match self.rng.below(3) {
                        0 => {
                            self.line(indent, &format!("fx = fx * {a} + {b}"));
                            self.line(indent, &format!("if fx > {a} {{ {t} += 1 }}"));
                        }
                        1 => {
                            let op = *self.rng.pick(&["+=", "-=", "*=", "/="]);
                            self.line(indent, &format!("pf.f {op} {a}"));
                            self.line(
                                indent,
                                "if pf.f > 1000000.0 || pf.f < -1000000.0 { pf.f = 0.5 }",
                            );
                        }
                        _ => {
                            let e = self.small(vars);
                            self.line(indent, &format!("pf.k += {e}"));
                            self.line(indent, &format!("if pf.f < fx {{ {t} += pf.k % 100 }}"));
                        }
                    }
                }
                37 => {
                    let e = self.small(vars);
                    self.line(indent, &format!("p0 = Pt {{ x: {e}, y: p0.x }}"));
                }
                38 => {
                    // An early exit, from inside the loops when there are any: what is live is
                    // dropped on the way out (a `D` prints).
                    let c = self.bool_expr(vars, 1, self.callable);
                    let ret = format!("return ({t} + xs.len() + dh.id) % 1000003");
                    let exit = match self.rng.below(3) {
                        0 if self.loops > 0 => "break",
                        1 if self.loops > 0 => "continue",
                        _ => ret.as_str(),
                    };
                    self.line(indent, &format!("if {c} && {t} % 3 == 0 {{ {exit} }}"));
                }
                39 => {
                    let e = self.small(vars);
                    if self.rng.chance(50) {
                        let op = *self.rng.pick(&["=", "+=", "-="]);
                        self.line(indent, &format!("dh.id {op} {e}"));
                    } else {
                        self.line(indent, &format!("{t} += dh.id + o0.n"));
                    }
                }
                40 if self.depth < 2 => {
                    self.depth += 1;
                    self.loops += 1;
                    let w = format!("w{}", self.depth);
                    let end = 1 + self.rng.below(5);
                    self.line(indent, &format!("{w} = 0"));
                    self.line(indent, &format!("while {w} < {end} {{"));
                    self.line(indent + 1, &format!("{w} += 1"));
                    let k = 1 + self.rng.below(3);
                    self.boxed_stmts(indent + 1, vars, k);
                    self.line(indent, "}");
                    self.loops -= 1;
                    self.depth -= 1;
                }
                _ => {
                    let e = self.int_expr(vars, 2, self.callable);
                    self.line(indent, &format!("{t} = ({e}) % 1000003"));
                }
            }
        }
    }

    fn boxed_fn(&mut self, k: usize) {
        let name = format!("h{k}");
        self.out
            .push_str(&format!("fn {name}(mut a: int, mut b: int) -> int {{\n"));
        self.uid = 0;
        self.depth = 0;
        self.callable = if self.rng.chance(30) {
            self.fns.len()
        } else {
            0
        };
        self.lean = self.rng.chance(50);
        self.line(1, "let mut acc = 0");
        self.line(1, "let mut xs: List[int] = []");
        self.line(1, "let mut s0 = \"seed\"");
        self.line(1, "let mut p0 = Pt { x: a % 7, y: 3 }");
        self.line(1, "let o0 = Bag { items: [], name: \"b\", n: 0 }");
        self.line(1, "let mut head: Cell? = none");
        self.line(1, "let mut dh = D { id: 0 }");
        self.line(1, "let mut mp = {0: 1, 1: 2, 2: 3, 3: 4}");
        self.line(1, "let mut pf = Pf { f: 0.5, k: 1 }");
        self.line(1, "let mut fx = 0.25");
        // The copies of loop variables (which cannot be assigned) and the counters of `while`
        // loops are the function's: the native tier declines a function where an integer local of
        // a loop body is still in a machine register where the loop ends (a join of a register
        // and memory, `analysis.rs`), and most of these would be.
        self.line(1, "let mut ci = 0");
        self.line(1, "let mut c1 = 0");
        self.line(1, "let mut c2 = 0");
        self.line(1, "let mut w1 = 0");
        self.line(1, "let mut w2 = 0");
        self.extra = [
            "xs.len()", "s0.len()", "p0.x", "p0.y", "o0.n", "pf.k", "dh.id",
        ]
        .map(String::from)
        .to_vec();
        if !self.lean {
            let m = self.rng.below(7) + 1;
            let k0 = self.rng.below(9) as i64 - 4;
            self.line(1, "let mut bump = 0");
            self.line(1, "let add = fn(q: int) { bump += q }");
            self.line(1, "let mut cl: List[fn(int) -> int] = []");
            self.line(
                1,
                &format!("let c0 = fn(q: int) -> int => q * {m} + a + ({k0})"),
            );
            self.extra.push("bump".to_string());
        }
        let mut vars: Vec<String> = ["a", "b", "acc"].map(String::from).to_vec();
        let n = 3 + self.rng.below(6);
        // Mostly in a loop: the compiler gives the inline paths of list, string and object access
        // (and of reference counting) to code in a loop only, and the helpers to the rest.
        if self.rng.chance(85) {
            let trips = 2 + self.rng.below(5);
            self.line(1, &format!("for it in 0..{trips} {{"));
            self.line(2, "ci = it");
            vars.push("ci".to_string());
            self.depth = 1;
            self.loops = 1;
            self.boxed_stmts(2, &vars, n);
            self.loops = 0;
            self.depth = 0;
            self.line(1, "}");
        } else {
            self.boxed_stmts(1, &vars, n);
        }
        // What the boxed values hold at the end is part of the result, so that a wrong element or
        // entry written in the loop shows even when nothing read it there.
        self.line(1, "for z in xs { acc = (acc + z) % 1000003 }");
        self.line(1, "acc += mp[0] + mp[1] + mp[2] + mp[3]");
        self.line(1, "if pf.f > fx { acc += 1 }");
        let bump = if self.lean { "" } else { " + bump" };
        self.line(
            1,
            &format!(
                "return (acc + xs.len() + s0.len() + p0.x - p0.y + o0.n + o0.sum() + mp.len() + pf.k + dh.id{bump}) % 1000003"
            ),
        );
        self.out.push_str("}\n");
        self.extra.clear();
    }

    /// The program that `rng` makes.
    pub fn program(rng: Rng) -> (String, Vec<u8>) {
        let mut g = Gen {
            rng,
            fns: Vec::new(),
            out: String::new(),
            depth: 0,
            me: String::new(),
            me_tail: String::new(),
            extra: Vec::new(),
            uid: 0,
            callable: 0,
            lean: false,
            loops: 0,
        };
        g.out.push_str(PRELUDE);
        let n_fns = 1 + g.rng.below(3) as usize;
        for k in 0..n_fns {
            g.int_fn(k);
        }
        g.float_fn(0);
        let n_boxed = 1 + g.rng.below(2) as usize;
        for k in 0..n_boxed {
            g.boxed_fn(k);
        }
        g.out
            .push_str("fn main() {\n    let mut t = 0\n    let mut ft = 0.0\n");
        // The boxed functions run fewer times: each does a lot more per call.
        let trips = 2 + g.rng.below(5);
        g.out.push_str(&format!("    for i in 0..{trips} {{\n"));
        for k in 0..n_boxed {
            let (x, y) = (g.rng.below(12), g.rng.below(12));
            g.out.push_str(&format!(
                "        let r = h{k}(i + {x}, (i * 5 + {y}) % 11)\n        t = (t + r % 1000) % 100000\n"
            ));
        }
        g.out.push_str("    }\n");
        let trips = 3 + g.rng.below(20);
        g.out.push_str(&format!("    for i in 0..{trips} {{\n"));
        for (name, n, rec) in g.fns.clone() {
            let args: Vec<String> = (0..n)
                .map(|j| match g.rng.below(4) {
                    _ if rec && j == n - 1 => "i % 3".to_string(),
                    0 => format!("i + {j}"),
                    1 => format!("(i * 7 + {j}) % 13"),
                    2 => format!("{}", g.rng.below(9)),
                    _ => format!("i - {j}"),
                })
                .collect();
            // The depth argument of a recursive function is the last one: keep it small.
            let call = format!("{name}({})", args.join(", "));
            g.out.push_str(&format!(
                "        let r = {call}\n        t = (t + r % 1000) % 100000\n"
            ));
        }
        g.out
            .push_str("        ft = ft + g0(float(i), float(i % 5) + 0.5) % 100.0\n");
        // The host sees the bits of a float (a NaN's sign and payload included), which `print`
        // does not show: `observe` logs them, and `same` compares the logs. The calls are here,
        // not in `g0`, so that `g0` runs as native code to its `return` (native code leaves at
        // a host call) and hands its result back natively.
        g.out
            .push_str("        observe(g0(0.0 / 0.0, float(i % 5) - 2.0))\n");
        g.out
            .push_str("        observe(g0(float(i), 0.0 / 0.0))\n    }\n");
        g.out.push_str("    print(t)\n    print(ft)\n}\n");
        (g.out, g.rng.recorded().to_vec())
    }
}

const PRELUDE: &str = "\
struct Pt { x: int, y: int }
class Cell { v: int, next: Cell? }
class Bag { items: List[int], name: str, n: int }
impl Bag {
    fn add(self, v: int) {
        self.items.push(v)
        self.n += 1
    }
    fn sum(self) -> int {
        let mut t = 0
        for v in self.items { t += v }
        return t
    }
    fn reset(self) {
        self.items.clear()
        self.n = 0
    }
}
struct Pf { f: float, k: int }
class D { id: int }
impl Drop for D {
    fn drop(self) { print(\"drop {self.id}\") }
}
fn mk(k: int) -> fn(int) -> int { return fn(q: int) -> int => q + k }
";

/// The budget of a run that is not cut: a program that runs away stops at the same step in both
/// tiers.
pub const BUDGET: u64 = 400_000;

pub fn opts(budget: Option<u64>, stress: u32) -> Options {
    opts_with(budget, stress, BUDGET)
}

fn opts_with(budget: Option<u64>, stress: u32, base: u64) -> Options {
    Options {
        max_call_depth: 200,
        instruction_budget: budget.or(Some(base)),
        native_stress: stress,
        observe_floats: true,
        ..Options::default()
    }
}

/// Whether two runs agree on everything a program can see.
pub fn same(a: &Outcome, b: &Outcome) -> Result<(), String> {
    if a.stdout != b.stdout {
        return Err(format!("stdout: {:?} against {:?}", a.stdout, b.stdout));
    }
    if a.panic != b.panic {
        return Err(format!("panic: {:?} against {:?}", a.panic, b.panic));
    }
    if a.floats != b.floats {
        let at = a
            .floats
            .iter()
            .zip(&b.floats)
            .position(|(x, y)| x != y)
            .unwrap_or(a.floats.len().min(b.floats.len()));
        return Err(format!(
            "float bits: {} against {} observed, the first difference at #{at}: {:?} against {:?}",
            a.floats.len(),
            b.floats.len(),
            a.floats.get(at).map(|x| format!("{x:#018x}")),
            b.floats.get(at).map(|x| format!("{x:#018x}")),
        ));
    }
    if a.trace != b.trace {
        return Err(format!("trace: {:?} against {:?}", a.trace, b.trace));
    }
    if a.steps != b.steps {
        return Err(format!("steps: {} against {}", a.steps, b.steps));
    }
    Ok(())
}

/// What one comparison saw.
pub struct Seen {
    /// Steps of the interpreter's run.
    pub steps: u64,
    /// Native instructions started in the run to the end.
    pub insns: u64,
    /// Whether the program ended in a panic.
    pub panicked: bool,
}

/// Runs one generated program every way and compares: the interpreter with no budget and with
/// two that cut it (taken from `budget_seed`), each against native code (`always`) with no exit
/// stress and with exits every instruction and every seventh. `Err` says how they differed.
pub fn check(src: &str, budget_seed: u64) -> Result<Seen, String> {
    check_with(src, budget_seed, &[0, 1, 7], 2, BUDGET)
}

/// [`check`] with the exit stresses to try, the number of budgets that cut the program, and the
/// budget of a run that is not cut (the fuzz target makes fewer and shorter runs: each compiles
/// the program again, and it is slow under the sanitizer).
pub fn check_with(
    src: &str,
    budget_seed: u64,
    stresses: &[u32],
    cuts: usize,
    base: u64,
) -> Result<Seen, String> {
    let off = run_source_native(src, &opts_with(None, 0, base), Some(NativeMode::Off));
    if off.compile_error {
        return Err(format!(
            "the generator made a program that does not compile: {:?}",
            off.panic
        ));
    }
    let mut rng = Rng::seeded(budget_seed ^ 0xABCD);
    let mut budgets = vec![None];
    for _ in 0..cuts {
        budgets.push(Some(rng.next_u64() % (off.steps + 2)));
    }
    let mut insns = 0;
    for budget in budgets {
        let reference = if budget.is_none() {
            None
        } else {
            Some(run_source_native(
                src,
                &opts_with(budget, 0, base),
                Some(NativeMode::Off),
            ))
        };
        let reference = reference.as_ref().unwrap_or(&off);
        for &stress in stresses {
            let native = run_source_native(
                src,
                &opts_with(budget, stress, base),
                Some(NativeMode::Always),
            );
            same(reference, &native)
                .map_err(|e| format!("budget {budget:?}, stress {stress}: {e}"))?;
            if native.native.panicked != 0 {
                return Err(format!(
                    "budget {budget:?}, stress {stress}: the compiler panicked ({:?})",
                    native.native
                ));
            }
            if budget.is_none() && stress == 0 {
                insns += native.native.insns;
            }
        }
    }
    Ok(Seen {
        steps: off.steps,
        insns,
        panicked: off.panic.is_some(),
    })
}

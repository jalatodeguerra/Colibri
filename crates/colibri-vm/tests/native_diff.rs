//! A differential fuzzer for the native tier: generated programs of scalar code (integer and
//! float arithmetic with edge values, comparisons, branches, counted and `while` loops, early
//! returns, calls between functions, recursion) run in the interpreter and as native code, and
//! must agree on everything a program can see: the output, the panic, its trace and the steps
//! used. Each program also runs under a few exit stresses and with budgets that cut it.
//!
//! The run is short by default (it is part of the test suite). For a longer one:
//! `COLIBRI_NATIVE_FUZZ_ITERS=5000 COLIBRI_NATIVE_FUZZ_SEED=7 cargo test -p colibri-vm
//! --features native-test-env --release --test native_diff -- --nocapture`. A failure writes the
//! seed of its program and the program to stderr; `COLIBRI_NATIVE_FUZZ_ONLY=<seed>` runs that one.
#![cfg(feature = "native-test-env")]

use std::io::Write;

use colibri_vm::{NativeMode, Options, Outcome, run_source_native};

struct Rng(u64);

impl Rng {
    fn new(seed: u64) -> Rng {
        // Splitmix, so that neighbouring seeds are unrelated.
        let mut z = seed.wrapping_add(0x9E37_79B9_7F4A_7C15);
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        Rng((z ^ (z >> 31)) | 1)
    }

    fn next(&mut self) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0
    }

    fn below(&mut self, n: u64) -> u64 {
        self.next() % n
    }

    fn chance(&mut self, percent: u64) -> bool {
        self.below(100) < percent
    }

    fn pick<'a, T>(&mut self, items: &'a [T]) -> &'a T {
        &items[self.below(items.len() as u64) as usize]
    }
}

/// A generator of one program: `n_fns` integer functions (each may call the ones before it, and
/// itself with a smaller argument), two float functions, and a `main` that calls them in a loop.
struct Gen {
    rng: Rng,
    /// Functions defined so far: name and parameter count.
    fns: Vec<(String, usize, bool)>,
    out: String,
    /// Statements nest only so deep.
    depth: u32,
    /// The recursive function being defined: its name and the arguments after the first.
    me: String,
    me_tail: String,
}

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
            return if !vars.is_empty() && self.rng.chance(70) {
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
            ["0.5", "1.5", "2.0", "0.1", "3.25", "1000000.0", "0.0"][r.below(7) as usize]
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
            if self.rng.chance(25) {
                let cmp = ["<", ">", "<=", ">="][self.rng.below(4) as usize];
                body.push_str(&format!("    if x {cmp} y {{ {target} = {l} {op} {r} }} else {{ {target} = {r} {op} {l} }}\n"));
            } else {
                body.push_str(&format!("    {target} = {l} {op} {r}\n"));
            }
        }
        body.push_str("    return x + y\n}\n");
        self.out.push_str(&body);
    }

    fn program(seed: u64) -> String {
        let mut g = Gen {
            rng: Rng::new(seed),
            fns: Vec::new(),
            out: String::new(),
            depth: 0,
            me: String::new(),
            me_tail: String::new(),
        };
        let n_fns = 1 + g.rng.below(4) as usize;
        for k in 0..n_fns {
            g.int_fn(k);
        }
        g.float_fn(0);
        g.out
            .push_str("fn main() {\n    let mut t = 0\n    let mut ft = 0.0\n");
        let trips = 3 + g.rng.below(30);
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
            .push_str("        ft = ft + g0(float(i), float(i % 5) + 0.5) % 100.0\n    }\n");
        g.out.push_str("    print(t)\n    print(ft)\n}\n");
        g.out
    }
}

fn opts(budget: Option<u64>, stress: u32) -> Options {
    Options {
        max_call_depth: 200,
        // A program that runs away stops at the same step in both tiers.
        instruction_budget: budget.or(Some(400_000)),
        native_stress: stress,
        ..Options::default()
    }
}

fn same(a: &Outcome, b: &Outcome) -> Result<(), String> {
    if a.stdout != b.stdout {
        return Err(format!("stdout: {:?} against {:?}", a.stdout, b.stdout));
    }
    if a.panic != b.panic {
        return Err(format!("panic: {:?} against {:?}", a.panic, b.panic));
    }
    if a.trace != b.trace {
        return Err(format!("trace: {:?} against {:?}", a.trace, b.trace));
    }
    if a.steps != b.steps {
        return Err(format!("steps: {} against {}", a.steps, b.steps));
    }
    Ok(())
}

/// Runs one generated program every way and compares. `Err` says how it differed.
fn check(src: &str, seed: u64) -> Result<(u64, u64), String> {
    let off = run_source_native(src, &opts(None, 0), Some(NativeMode::Off));
    if off.compile_error {
        return Err(format!(
            "the generator made a program that does not compile: {:?}",
            off.panic
        ));
    }
    let mut rng = Rng::new(seed ^ 0xABCD);
    let mut budgets = vec![None];
    for _ in 0..2 {
        budgets.push(Some(rng.below(off.steps + 2)));
    }
    let mut insns = 0;
    for budget in budgets {
        let reference = if budget.is_none() {
            None
        } else {
            Some(run_source_native(
                src,
                &opts(budget, 0),
                Some(NativeMode::Off),
            ))
        };
        let reference = reference.as_ref().unwrap_or(&off);
        for stress in [0, 1, 7] {
            let native = run_source_native(src, &opts(budget, stress), Some(NativeMode::Always));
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
    Ok((off.steps, insns))
}

#[test]
fn generated_programs_run_the_same_natively() {
    let iters: u64 = std::env::var("COLIBRI_NATIVE_FUZZ_ITERS")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(40);
    let start: u64 = std::env::var("COLIBRI_NATIVE_FUZZ_SEED")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(1);
    let only: Option<u64> = std::env::var("COLIBRI_NATIVE_FUZZ_ONLY")
        .ok()
        .and_then(|v| v.parse().ok());
    let seeds: Vec<u64> = match only {
        Some(s) => vec![s],
        None => (start..start + iters).collect(),
    };
    let (mut steps, mut insns, mut panics) = (0, 0, 0);
    for seed in seeds {
        let src = Gen::program(seed);
        match check(&src, seed) {
            Ok((s, i)) => {
                steps += s;
                insns += i;
                panics += u64::from(
                    run_source_native(&src, &opts(None, 0), Some(NativeMode::Off))
                        .panic
                        .is_some(),
                );
            }
            Err(why) => {
                let mut err = std::io::stderr();
                let _ = writeln!(err, "seed {seed}: {why}\n--- program\n{src}");
                panic!("native code and the interpreter differ for seed {seed}: {why}");
            }
        }
    }
    let _ = writeln!(
        std::io::stderr(),
        "native_diff: {steps} steps in the interpreter, {insns} instructions started natively, {panics} programs ended in a panic"
    );
    // The programs have to be ones the tier really runs.
    assert!(insns > 0, "no program ran natively");
}

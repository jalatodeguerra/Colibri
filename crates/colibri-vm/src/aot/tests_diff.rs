//! Row 13, the differential corpus (real-time design 7.6): every row of the allocation table
//! (`tests/realtime/alloc_rows.toml`, design 6.2) that the compiler lowers, run through the
//! differential runner of `diff.rs` over the edge inputs, with the result, the fault and the state
//! of the whole reachable graph compared after every call; the rows that wait are listed, and the
//! test that lists them fails when one starts to compile.
//!
//! Each program of [`corpus`] names the rows it stands for. The sources are the ones of the unit
//! tests of the same forms (they already are the forms of the rows with their state passed in:
//! compiled code reads no module-level `let mut`), and a few written here; what is new is the
//! runner, which gives every function every combination of the edge values, on a graph that
//! accumulates the calls.

use colibri_check::hir::MathFn;

use super::Options;
use super::diff::{Miss, Report, Spec, run_generated, run_generated_with, run_program};
use super::lower::Mutation;
use super::tests::{FLOATS, OBJECTS, Setup};
use super::{
    tests, tests_activate, tests_buf, tests_const, tests_defer, tests_dyn, tests_forlist,
    tests_narrow, tests_num, tests_option, tests_str, tests_sync, tests_vec,
};

/// A program of the corpus.
struct Prog {
    /// A name for the failure message.
    name: &'static str,
    /// The rows of the table (by `id`) whose form this program runs.
    rows: Vec<&'static str>,
    src: String,
    roots: Vec<String>,
    makers: Vec<&'static str>,
    activate: Option<&'static str>,
    /// Compiled against the host of `tests::shims` (functions with C-ABI shims).
    host: bool,
    /// NaN against NaN is equal: the program runs a bulk kernel that combines two floats (see
    /// `diff.rs`).
    loose: bool,
}

impl Prog {
    fn new(name: &'static str, rows: &[&'static str], src: &str, roots: &[&str]) -> Prog {
        Prog {
            name,
            rows: rows.to_vec(),
            src: src.to_string(),
            roots: roots.iter().map(|s| s.to_string()).collect(),
            makers: Vec::new(),
            activate: None,
            host: false,
            loose: false,
        }
    }

    fn makers(mut self, makers: &[&'static str]) -> Prog {
        self.makers = makers.to_vec();
        self
    }

    fn hosted(mut self) -> Prog {
        self.host = true;
        self
    }

    fn loose(mut self) -> Prog {
        self.loose = true;
        self
    }

    fn activated(mut self, maker: &'static str) -> Prog {
        self.activate = Some(maker);
        self
    }

    fn run(&self, seed: u64) -> Report {
        self.run_with(seed, Options::default())
    }

    fn run_with(&self, seed: u64, options: Options) -> Report {
        let roots: Vec<&str> = self.roots.iter().map(String::as_str).collect();
        let mut spec = Spec::new(&roots, &self.makers);
        spec.loose = self.loose;
        spec.activate = self.activate;
        spec.seed = seed;
        spec.cap = 600;
        spec.options = options;
        let setup = if self.host {
            tests::shims::setup()
        } else {
            Setup::default()
        };
        run_program(&self.src, &spec, setup)
    }
}

/// Scalars, control flow and calls: the forms of the first rows of the table with the inputs in
/// parameters (`trips...` is a loop bound).
const SCALARS: &str = r#"
const LIMIT = 100
fn scalar_control_flow(trips: int, x: float) -> float {
    let mut a = 0
    let mut f = 0.0
    let mut good = true
    let mut i = 0
    while i < trips {
        i += 1
        if i % 2 == 0 { continue }
        if i > 95 { break }
        match i % 3 {
            0 => { a += 1 }
            1 => { a += 2 }
            _ => {}
        }
        good = good && i > 3
        f += if good { x } else { -0.5 }
    }
    return f + float(a)
}
fn match_bool(trips: int, k: int) -> int {
    let mut a = 0
    for i in 0..trips {
        match i > k {
            true => { a += 1 }
            false => { a += 2 }
        }
    }
    return a
}
fn match_int(n: int) -> int {
    match n {
        0 => { return 10 }
        1 => { return 20 }
        -1 => { return 30 }
        _ => { return n }
    }
}
fn match_range(n: int) -> int {
    match n {
        ..-10 => { return 1 }
        -10..=-1 => { return 2 }
        0..5 => { return 3 }
        5..=9 as k => { return k * 100 }
        10..40 => { return 4 }
        _ => { return 5 }
    }
}
fn pick(i: int) -> int {
    if i > 50 { return 1 }
    return 2
}
fn return_early(trips: int) -> int {
    let mut a = 0
    for i in 0..trips { a += pick(i) }
    return a
}
fn for_range(trips_lo: int, trips_hi: int) -> int {
    let mut a = 0
    for i in trips_lo..trips_hi { a += i }
    for i in 10..LIMIT { a += i }
    return a
}
fn logic(trips: int, x: float) -> float {
    let mut a = 0.0
    for i in 0..trips {
        let good = i > 3 && !(i == 50) || i == 2
        let v = if good {
            let w = x
            -w
        } else { 1.0 }
        a += v
    }
    return a
}
fn flags(a: int, b: int) -> int {
    let mut n = 0
    if a < b { n += 1 }
    if a <= b { n += 2 }
    if a == b { n += 4 }
    if a != b { n += 8 }
    if a > b { n += 16 }
    if a >= b { n += 32 }
    return n
}
fn fflags(a: float, b: float) -> int {
    let mut n = 0
    if a < b { n += 1 }
    if a <= b { n += 2 }
    if a == b { n += 4 }
    if a != b { n += 8 }
    if a > b { n += 16 }
    if a >= b { n += 32 }
    return n
}
fn bits(a: bool, b: bool) -> int {
    let mut n = 0
    if a && b { n += 1 }
    if a || b { n += 2 }
    if !a { n += 4 }
    if a == b { n += 8 }
    return n
}
fn arith(a: int, b: int) -> int { return (a + b) * 3 - a / b + a % b - (-a) }
fn farith(a: float, b: float) -> float { return (a * b - a) / (b + 1.0) * 0.1 + 2.0 - (-a) }
fn step(x: float) -> float { return x * 0.5 + 1.0 }
fn chain(x: float) -> float { return step(x) + step(x * 2.0) }
fn calls(trips: int, x: float) -> float {
    let mut a = 0.0
    for i in 0..trips { a += chain(x + float(i)) }
    return a
}
fn deep(n: int) -> int { return mid(n) + 1 }
fn mid(n: int) -> int { return low(n) * 2 }
fn low(n: int) -> int { return 100 / n }
"#;

const SCALAR_ROOTS: [&str; 16] = [
    "scalar_control_flow",
    "match_bool",
    "match_int",
    "match_range",
    "return_early",
    "for_range",
    "logic",
    "flags",
    "fflags",
    "bits",
    "arith",
    "farith",
    "calls",
    "chain",
    "deep",
    "pick",
];

const FLOAT_METHODS: &str = r#"
fn f_abs(x: float) -> float { return x.abs() }
fn f_sqrt(x: float) -> float { return x.sqrt() }
fn f_floor(x: float) -> float { return x.floor() }
fn f_ceil(x: float) -> float { return x.ceil() }
fn f_round(x: float) -> float { return x.round() }
fn f_is_nan(x: float) -> bool { return x.is_nan() }
fn f_min(x: float, y: float) -> float { return x.min(y) }
fn f_max(x: float, y: float) -> float { return x.max(y) }
fn f_clamp(x: float, lo: float, hi: float) -> float { return x.clamp(lo, hi) }
fn i_abs(a: int) -> int { return a.abs() }
fn i_min(a: int, b: int) -> int { return a.min(b) }
fn i_max(a: int, b: int) -> int { return a.max(b) }
fn i_clamp(a: int, b: int, c: int) -> int { return a.clamp(b, c) }
fn i_wadd(a: int, b: int) -> int { return a.wrapping_add(b) }
fn i_wsub(a: int, b: int) -> int { return a.wrapping_sub(b) }
fn i_wmul(a: int, b: int) -> int { return a.wrapping_mul(b) }
"#;

const FLOAT_METHOD_ROOTS: [&str; 16] = [
    "f_abs", "f_sqrt", "f_floor", "f_ceil", "f_round", "f_is_nan", "f_min", "f_max", "f_clamp",
    "i_abs", "i_min", "i_max", "i_clamp", "i_wadd", "i_wsub", "i_wmul",
];

/// A program with every `MathFn` as a method of `float`.
fn math_src() -> (String, Vec<String>) {
    let mut src = String::new();
    let mut roots = Vec::new();
    for f in MathFn::ALL {
        let n = f.name();
        if f.arity() == 2 {
            src += &format!("fn f_{n}(x: float, y: float) -> float {{ return x.{n}(y) }}\n");
        } else {
            src += &format!("fn f_{n}(x: float) -> float {{ return x.{n}() }}\n");
        }
        roots.push(format!("f_{n}"));
    }
    (src, roots)
}

/// Lists in fields and by themselves: the forms of the list rows and of the `let` of a reference
/// type, with the graph passed in.
const LIST_FIELDS: &str = r#"
class Inner { a: float, b: int }
class Holder { xs: List[float], v: float, inner: Inner }
class Pair { xs: List[float], inner: Inner }
fn holder() -> Holder {
    return Holder { xs: [1.0, 2.0, 3.0], v: 0.0, inner: Inner { a: 0.5, b: 2 } }
}
fn pair() -> Pair { return Pair { xs: [1.0, 2.0, 3.0], inner: Inner { a: 0.5, b: 2 } } }
fn row_list(h: Holder, trips: int) -> float {
    let xs = h.xs
    let mut a = 0.0
    let mut b = 0.5
    for i in 0..trips {
        xs[1] = b
        a += xs[0] + xs[2]
        b += 0.25
    }
    h.v = a
    return a
}
fn let_ref(h: Holder, trips: int) -> float {
    let mut a = 0.0
    let mut xs = h.xs
    for i in 0..trips {
        let ys = h.xs
        xs = ys
        a += xs[0]
    }
    h.v = a
    return a
}
fn at(p: Pair, i: int) -> float { return p.xs[i] + p.inner.a }
fn put_at(p: Pair, i: int, v: float) {
    p.xs[i] = v
    p.inner.a = v
    p.inner.b = p.inner.b + 1
}
fn inner_b(p: Pair) -> int { return p.inner.b }
"#;

const LIST_FIELD_ROOTS: [&str; 5] = ["row_list", "let_ref", "at", "put_at", "inner_b"];

fn sync_src() -> String {
    format!(
        "{}\nfn mk_af() -> Atomic[float] {{ return Atomic[float](0.25) }}\n\
         fn mk_ai() -> Atomic[int] {{ return Atomic[int](5) }}\n\
         fn mk_ab() -> Atomic[bool] {{ return Atomic[bool](true) }}\n\
         fn mk_pv() -> ParamValues {{ return ParamValues(4) }}\n",
        tests_sync::SRC
    )
}

const SYNC_ROOTS: [&str; 18] = [
    "ld_f", "st_f", "sw_f", "ld_i", "st_i", "sw_i", "ld_b", "st_b", "sw_b", "add_i", "cx_i",
    "cx_b", "get", "put", "size", "row_als", "row_cx", "row_pv",
];

fn fields_src() -> String {
    format!(
        "{}\nfn mk_ai() -> Atomic[int] {{ return Atomic[int](3) }}\n",
        tests_sync::FIELDS
    )
}

fn const_src() -> String {
    format!(
        "{}\nfn mk_floats() -> List[float] {{ return [1.0, 2.0] }}\n",
        tests_const::SRC
    )
}

/// The programs of the differential tests, with the rows each stands for.
fn corpus() -> Vec<Prog> {
    let (conv_src, conv_roots) = tests_num::conversions();
    let (math_src, math_roots) = math_src();
    let conv_roots: Vec<&str> = conv_roots.iter().map(String::as_str).collect();
    let math_roots: Vec<&str> = math_roots.iter().map(String::as_str).collect();
    let const_roots: Vec<&str> = tests_const::ROOTS.to_vec();
    vec![
        Prog::new(
            "scalars",
            &[
                "scalar_control_flow",
                "match_bool",
                "match_int_ranges",
                "return_early",
                "for_range",
                "if_and_block_as_values_logic",
                "call_of_a_function",
            ],
            SCALARS,
            &SCALAR_ROOTS,
        ),
        Prog::new(
            "numeric methods",
            &[
                "num_method_wrapping",
                "num_method_int_abs_min_max",
                "num_method_float_clamp",
                "num_method_float_sqrt_floor",
            ],
            FLOAT_METHODS,
            &FLOAT_METHOD_ROOTS,
        ),
        Prog::new(
            "saturating and pow",
            &["num_method_saturating_and_pow"],
            tests_num::METHODS,
            &["sat_add", "sat_sub", "sat_mul", "power"],
        ),
        Prog::new(
            "math ops",
            &["math_ops_unary", "math_ops_binary"],
            &math_src,
            &math_roots,
        ),
        Prog::new(
            "conversions",
            &["convert_int_to_float", "convert_float_to_int"],
            &conv_src,
            &conv_roots,
        ),
        Prog::new(
            "panic and assert",
            &[
                "panic_with_a_literal_not_taken",
                "assert_with_a_literal_message",
            ],
            tests_num::FAULTS,
            // Not `same_text`: an `assert` with the text of a `panic`, which the interpreter's
            // message cannot tell apart (the unit test of the table of literals does).
            &tests_num::FAULT_FNS[..8],
        ),
        Prog::new(
            "class fields and methods",
            &[
                "class_field_read_and_scalar_write",
                "call_of_a_class_method",
            ],
            OBJECTS,
            &[
                "row",
                "read",
                "narrow_step",
                "put_int",
                "put_float",
                "row_method",
            ],
        )
        .makers(&["wide", "narrow"]),
        Prog::new(
            "lists",
            &["list_index_read_and_scalar_write"],
            tests::LISTS,
            &["sum", "put", "bump", "flip", "len_of"],
        )
        .makers(&["floats", "ints", "flags"]),
        Prog::new(
            "lists in fields",
            &[
                "list_index_read_and_scalar_write",
                "let_of_a_reference_type",
            ],
            LIST_FIELDS,
            &LIST_FIELD_ROOTS,
        )
        .makers(&["holder", "pair"]),
        Prog::new(
            "buffers",
            &["buffer_index_read_write_len"],
            tests_buf::BUFFERS,
            &[
                "rw", "get", "put", "len_of", "len_i", "put_i", "get_i", "swap01",
            ],
        ),
        Prog::new(
            "narrow buffers",
            &["buffer_narrow_element_types"],
            tests_buf::NARROW,
            &tests_buf::NARROW_FNS[..12],
        ),
        Prog::new(
            "bulk operations",
            &["buffer_bulk_operations", "slice_bulk_operations"],
            tests_buf::BULK,
            &tests_buf::BULK_FNS,
        )
        .loose(),
        Prog::new(
            "slices",
            &["slice_index_read_write_len", "slice_narrow_element_types"],
            tests_buf::SLICES,
            &tests_buf::SLICE_FNS,
        ),
        // The loops of the idiom vectorizer (design 7.5, lever 2: "the differential tests include
        // it"), vectorized: with views of 8 elements, of none, and aliased (the overlap check).
        Prog::new("vector loops", &[], tests_vec::LOOPS, &tests_vec::NAMES),
        Prog::new(
            "buffers in a field and a list",
            &["buffer_in_a_field_and_a_list"],
            tests_buf::HOLDER,
            &tests_buf::HOLDER_FNS,
        )
        .makers(&["holder"])
        .loose(),
        Prog::new(
            "atomics and parameters",
            &[
                "atomic_load_store_swap",
                "atomic_fetch_add_compare_exchange",
                "param_values_get_set_len",
            ],
            &sync_src(),
            &SYNC_ROOTS,
        )
        .makers(&["mk_af", "mk_ai", "mk_ab", "mk_pv"]),
        Prog::new(
            "handles in a field and a list",
            &["sync_handles_in_a_field"],
            &fields_src(),
            &tests_sync::FIELD_ROOTS,
        )
        .makers(&["shared", "duo", "counters", "mk_ai"]),
        Prog::new(
            "realtime host functions through shims",
            &["call_host_function_scalar"],
            tests::SHIM_SRC,
            &["f_scale", "f_bools", "f_halve", "f_div", "f_mid", "f_top"],
        )
        .hosted(),
        Prog::new(
            "module values through the const table",
            &[],
            &const_src(),
            &const_roots,
        )
        .makers(&["make", "mk_floats"])
        .activated("make"),
        Prog::new(
            "f32 and the narrow integers",
            &[
                "f32_and_i32_arithmetic",
                "f32_widens_to_float",
                "class_field_read_and_scalar_write",
                "list_index_read_and_scalar_write",
                "for_in_list_of_scalars",
            ],
            tests_narrow::SHAPES,
            &tests_narrow::SHAPE_ROOTS,
        )
        .makers(&tests_narrow::SHAPE_MAKERS),
        Prog::new(
            "f32 and the narrow integers through the const table",
            &[],
            tests_narrow::CONSTS,
            &tests_narrow::CONST_ROOTS,
        )
        .makers(&["make"])
        .activated("make"),
        Prog::new(
            "calls through interface values",
            &[
                "call_dyn_interface_method",
                "call_dyn_second_impl_at_one_site",
            ],
            tests_dyn::SRC,
            &tests_dyn::ROOTS,
        )
        .makers(&tests_dyn::MAKERS),
        Prog::new(
            "calls through interface values of an activated graph",
            &[],
            tests_dyn::SRC,
            &tests_dyn::ROOTS,
        )
        .makers(&["seeded_chain", "seeded_tick", "make_many", "make_nest"])
        .activated("seeded_chain"),
        Prog::new("defer", &["defer"], tests_defer::SRC, &tests_defer::ROOTS).makers(&["make_log"]),
        Prog::new(
            "Option of a class",
            &["none_and_some_of_an_object"],
            tests_option::SRC,
            &tests_option::ROOTS,
        )
        .makers(&tests_option::MAKERS),
        Prog::new(
            "Option of a class in an activated graph",
            &[],
            tests_option::SRC,
            &tests_option::HOLDER_ROOTS,
        )
        .makers(&tests_option::MAKERS)
        .activated("mk_holder"),
        Prog::new(
            "strings",
            &[
                "string_literal_and_const_compared",
                "for_in_list_of_strings",
            ],
            tests_str::SRC,
            &tests_str::ROOTS,
        )
        .makers(&tests_str::MAKERS)
        .activated("mk_hold"),
        Prog::new(
            "for over a list",
            &["for_in_list_of_scalars"],
            tests_forlist::SRC,
            &tests_forlist::ROOTS,
        )
        .makers(&[
            "ints", "floats", "flags", "cells", "weighs", "make_bag", "nothing",
        ]),
        Prog::new(
            "an activated processor",
            &[],
            tests_activate::PROC,
            &["process", "put_table", "put_xs", "boom"],
        )
        .makers(&["make"])
        .activated("make"),
    ]
}

#[test]
fn every_program_of_the_corpus_runs_the_same_compiled() {
    let mut calls = 0;
    for p in corpus() {
        let r = p.run(1);
        r.assert_clean(p.name);
        // Every root is called, but for the ones that give a reference (compiled as the callees
        // of others, not compared by themselves).
        for root in &p.roots {
            assert!(
                r.per_fn.iter().any(|(f, fa, ok)| f == root && fa + ok > 0)
                    || r.not_called.contains(root),
                "{}: {root} was not called",
                p.name
            );
        }
        assert!(
            r.not_called.len() < p.roots.len(),
            "{}: no root was called",
            p.name
        );
        calls += r.calls;
        eprintln!(
            "{:<40} {:>6} calls {:>6} faulted {:>6} states",
            p.name, r.calls, r.faults, r.states
        );
    }
    eprintln!("{calls} calls");
    let _ = FLOATS;
}

/// Inlining (row 16) changes no result: every program of the corpus runs as the interpreter does
/// with no call inlined and with every call inlined that the growth limit allows, and the default
/// (the run above) does inline calls in the corpus.
#[test]
fn the_corpus_runs_the_same_with_and_without_inlining() {
    let mut sites = 0;
    for p in corpus() {
        sites += p.run(1).inlined.len();
    }
    assert!(
        sites > 40,
        "the default inlined {sites} calls of the corpus"
    );
    for (what, inline) in [("no inlining", 0), ("inlining everything", u16::MAX)] {
        let options = Options {
            inline,
            ..Options::default()
        };
        let mut sites = 0;
        for p in corpus() {
            let r = p.run_with(1, options.clone());
            r.assert_clean(&format!("{} ({what})", p.name));
            sites += r.inlined.len();
        }
        assert_eq!(sites == 0, inline == 0, "{what}: {sites} calls inlined");
    }
}

/// Promotion of loop-carried fields (row 17) changes no result: every program of the corpus runs
/// as the interpreter does with the pass off, and with it on and every call inlined (the default
/// is the run above), and the pass does promote fields in the corpus.
#[test]
fn the_corpus_runs_the_same_with_and_without_promotion() {
    let mut fields = 0;
    let mut functions = 0;
    for p in corpus() {
        let r = p.run(1);
        fields += r.promoted.iter().map(|(_, s)| s.fields).sum::<u32>();
        functions += r.promoted.len();
    }
    assert!(
        functions >= 10 && fields >= 20,
        "the default promoted {fields} fields in {functions} functions of the corpus"
    );
    for (what, promote, inline) in [
        ("no promotion", false, super::INLINE_MAX),
        ("no promotion, everything inlined", false, u16::MAX),
        ("promotion, everything inlined", true, u16::MAX),
        ("promotion, no inlining", true, 0),
    ] {
        let options = Options {
            promote,
            inline,
            ..Options::default()
        };
        for p in corpus() {
            let r = p.run_with(1, options.clone());
            r.assert_clean(&format!("{} ({what})", p.name));
            if !promote {
                assert!(r.promoted.is_empty(), "{} ({what})", p.name);
            }
        }
    }
}

/// Hook mode (row 14) changes no result: every program of the corpus, compiled with the TSan
/// hooks (which do nothing here), runs the same as the interpreter, and so do generated ones.
#[test]
fn the_corpus_in_hook_mode_runs_the_same_compiled() {
    let hook = Options {
        tsan: true,
        ..Options::default()
    };
    let mut calls = 0;
    for p in corpus() {
        let r = p.run_with(1, hook.clone());
        r.assert_clean(p.name);
        // Hook mode never promotes (the module documentation of `promote`).
        assert!(r.promoted.is_empty(), "{}: {:?}", p.name, r.promoted);
        calls += r.calls;
    }
    assert!(calls > 1000, "{calls}");
    for seed in 0..6 {
        let (g, _) = super::diff_gen::program(super::diff_gen::Rng::seeded(seed));
        run_generated_with(&g, seed, hook.clone()).assert_clean(&format!("generated {seed}"));
    }
}

/// The positive controls (design 7.6: "with the operands of `SubF` swapped in the lowering it
/// reports 125 mismatches, so the method works"): the lowering is given a defect, through the
/// test-only `Options::mutation`, and the runner must see it, in the result, in the state or in
/// the fault; with none, the same programs are clean.
#[test]
fn the_runner_reports_a_defect_of_the_lowering() {
    let programs = corpus();
    let find = |name: &str| programs.iter().find(|p| p.name == name).expect("a program");
    let control = |name: &str, mutation: Mutation| -> Report {
        let options = Options {
            mutation,
            ..Options::default()
        };
        find(name).run_with(1, options)
    };
    // Each with the comparison that must see it.
    for (name, m, kind) in [
        ("scalars", Mutation::SwapSubF, Miss::Result),
        ("scalars", Mutation::LtAsLe, Miss::Result),
        (
            "class fields and methods",
            Mutation::SkipFieldStore,
            Miss::State,
        ),
        // The frozen variant: the interpreter faults, compiled code returns.
        (
            "class fields and methods",
            Mutation::NoFrozenCheck,
            Miss::Result,
        ),
        (
            "an activated processor",
            Mutation::SkipFieldStore,
            Miss::State,
        ),
        // The fault record beyond its code: the `aux` (the index of a literal, the index and
        // length of a bounds fault) and the line.
        ("panic and assert", Mutation::WrongAux, Miss::Aux),
        ("buffers", Mutation::WrongAux, Miss::Aux),
        ("scalars", Mutation::WrongLine, Miss::Fault),
        ("vector loops", Mutation::SwapSubF, Miss::State),
    ] {
        assert_eq!(
            control(name, Mutation::None).mismatch_count,
            0,
            "{name}: clean without it"
        );
        let r = control(name, m);
        eprintln!(
            "{m:?} in {name}: {} disagreements, {} of them {kind:?}",
            r.mismatch_count,
            r.count(kind)
        );
        assert!(r.count(kind) > 0, "{name}: the runner did not see {m:?}");
    }
}

// ---- the rows of the table ----

/// The rows of `tests/realtime/alloc_rows.toml` as `(id, since)`, read with a line scan (no TOML
/// parser in this crate).
fn table_rows() -> Vec<(String, String)> {
    let path = concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../../tests/realtime/alloc_rows.toml"
    );
    let text = std::fs::read_to_string(path).expect("the table of rows is in the repository");
    let mut rows: Vec<(String, String)> = Vec::new();
    let mut in_source = false;
    for line in text.lines() {
        if in_source {
            in_source = line != "'''";
        } else if line.ends_with("= '''") {
            in_source = true;
        } else if line == "[[row]]" {
            rows.push((String::new(), String::new()));
        } else if let Some(v) = line.strip_prefix("id = ") {
            rows.last_mut().expect("a row").0 = v.trim_matches('"').to_string();
        } else if let Some(v) = line.strip_prefix("since = ") {
            rows.last_mut().expect("a row").1 = v.trim_matches('"').to_string();
        }
    }
    rows
}

/// The rows the compiler does not lower yet, each with the form of the row (the function of its
/// source with the state passed in), the function to compile, and the text of the refusal. The
/// test fails when one compiles, and says to move it to a program of [`corpus`]: a waiting row
/// and a covered row are never the same row.
const WAITING: [(&str, &str, &str, &str); 0] = [];

/// The rows that run through `colibri-std`'s program, because their functions are `math` module
/// functions that the compiler lowers by name, which only the runtime's program has: their
/// differential tests are in `crates/colibri-std/tests/math_compiled.rs`; and the `Ring` and
/// `BufferSlot` rows, whose handles the `Prog` below cannot make: their differential tests are in
/// `tests_ring.rs` and `tests_slot.rs` (`tests::every_m1_row_is_covered_or_waits_for_a_named_row`
/// names the test of each).
const ELSEWHERE: [&str; 5] = [
    "math_module_functions",
    "math_module_functions_that_check_their_arguments",
    "ring_scalars_push_pop",
    "ring_class_push_pop",
    "buffer_slot_read",
];

/// Every row of the table that the design lets compiled code run (`since` is not `never`) is run
/// by a program of the corpus, or waits for a form the compiler does not have yet, or is run in
/// another crate: nothing is in two of them, nothing is in none, and a waiting row that starts
/// to compile, or a covered row that stops, fails here.
#[test]
fn every_row_of_the_table_is_covered_or_waits_for_a_form() {
    let rows = table_rows();
    assert!(rows.len() > 80, "{} rows read", rows.len());
    for (i, (id, since)) in rows.iter().enumerate() {
        assert!(
            !id.is_empty() && !since.is_empty(),
            "row {i} of the table has no id or no since (the line scan of `table_rows` lost it)"
        );
        assert!(
            rows[..i].iter().all(|(r, _)| r != id),
            "row {id} is in the table twice"
        );
    }
    let programs = corpus();
    let covered: Vec<&str> = programs
        .iter()
        .flat_map(|p| p.rows.iter().copied())
        .collect();
    for (id, since) in &rows {
        let (is_covered, waits, elsewhere) = (
            covered.contains(&id.as_str()),
            WAITING.iter().any(|w| w.0 == id),
            ELSEWHERE.contains(&id.as_str()),
        );
        let places = usize::from(is_covered) + usize::from(waits) + usize::from(elsewhere);
        if since == "never" {
            // The `@realtime` pass refuses these: there is no compiled form to compare, and a
            // row that is compiled is a row that moved (`since`).
            assert_eq!(
                places, 0,
                "row {id}: since = never, and it has a compiled form"
            );
        } else {
            assert_eq!(
                places, 1,
                "row {id} (since {since}) must be covered by a program of the corpus, wait for a \
                 form, or run elsewhere: covered {is_covered}, waiting {waits}, elsewhere {elsewhere}"
            );
        }
    }
    for id in covered
        .iter()
        .copied()
        .chain(WAITING.iter().map(|w| w.0))
        .chain(ELSEWHERE)
    {
        assert!(
            rows.iter().any(|(r, _)| r == id),
            "the ledger names a row `{id}` that the table does not have"
        );
    }
    for (id, src, root, refusal) in WAITING {
        match super::tests::Harness::try_new(src, &[root]) {
            Ok(_) => panic!("row {id} compiles now: move it to a program of the corpus"),
            Err(e) => assert!(
                e.to_string().contains(refusal),
                "row {id}: refused for another reason than `{refusal}`: {e}"
            ),
        }
    }
    let std_tests = concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../colibri-std/tests/math_compiled.rs"
    );
    assert!(
        std::path::Path::new(std_tests).exists(),
        "the tests of the `math` rows are not where the ledger says"
    );
}

// ---- the DSP shapes ----

/// The four biquad shapes of `benchmarks/dsp/shapes.colibri` (design 7.3 and 7.5: state in
/// locals, class fields in the loop, a per-sample method call, a call chain), the very text of the
/// file with the one change compiled code needs: it reads no module-level `let`, so the state
/// `s` is a parameter `st` of each shape, and a constructor builds it from a seed (the input, the
/// coefficients and the oscillator's step vary with it; a spike of infinity every so often drives
/// the filter to infinity and NaN, which both tiers must carry through the same bits).
fn dsp_src() -> String {
    let path = concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../../benchmarks/dsp/shapes.colibri"
    );
    let text = std::fs::read_to_string(path).expect("the DSP shapes are in the repository");
    let (head, shapes) = text
        .split_once("// (a) state hoisted")
        .expect("the shapes start at (a)");
    let mut shapes = format!("// (a) state hoisted{shapes}");
    for f in ["bq_locals", "bq_fields", "bq_tick", "bq_chain"] {
        let from = format!("fn {f}() {{");
        assert!(
            shapes.contains(&from),
            "{f} is not as the transform expects"
        );
        shapes = shapes.replace(&from, &format!("fn {f}(st: St) {{"));
    }
    let shapes = shapes.replace("s.", "st.");
    format!(
        r#"{head}{shapes}
fn make_st(seed: int) -> St {{
    let mut xs: List[float] = []
    for i in 0..48000 {{
        let k = (i + seed) % 100
        xs.push(if (i + seed) % 9973 == 0 {{ 1e300 * 1e300 }} else {{ 0.001 * float(k) - 0.02 * float(seed % 5) }})
    }}
    let g = 0.1 * float(seed % 7)
    return St {{
        f: Biquad {{ b0: 0.2 + g, a1: -0.5 + g }},
        voice: Voice {{
            osc: Osc {{ inc: 0.01 + 0.001 * float(seed % 5) }},
            f: Biquad {{ b1: 0.4 - g, a2: 0.1 + g }},
            gain: 0.5 + g,
        }},
        buf: xs,
    }}
}}
"#
    )
}

/// The shapes over 48,000 samples, compiled and interpreted, with three seeds: the filtered
/// buffer, the filter's state and the oscillator's phase are compared as bits after every call (the
/// calls repeat on the same graph), and again when the activated graph is handed back.
#[test]
fn the_dsp_shapes_run_the_same_over_48000_samples() {
    let src = dsp_src();
    let roots = ["bq_locals", "bq_fields", "bq_tick", "bq_chain"];
    let mut calls = 0;
    for seed in [1u64, 2, 5] {
        let mut spec = Spec::new(&roots, &["make_st"]);
        spec.activate = Some("make_st");
        spec.repeat = 2;
        spec.seed = seed;
        let r = run_program(&src, &spec, Setup::default());
        r.assert_clean("the DSP shapes");
        assert_eq!(r.faults, 0, "a shape faulted");
        assert_eq!(r.calls, 4 * 2, "{r:?}");
        calls += r.calls;
    }
    eprintln!("{calls} calls of 48000 samples");
}

/// The positive control of the DSP run: with the operands of `SubF` swapped the filters are not
/// the interpreter's, and the runner says so on the first call.
#[test]
fn the_dsp_run_reports_swapped_operands() {
    let src = dsp_src();
    let roots = ["bq_locals", "bq_fields"];
    let mut spec = Spec::new(&roots, &["make_st"]);
    spec.activate = Some("make_st");
    spec.options.mutation = Mutation::SwapSubF;
    let r = run_program(&src, &spec, Setup::default());
    assert!(r.mismatch_count >= 2, "{r:?}");
}

// ---- Ring[T] in an activated graph ----

/// A processor that keeps three rings in its fields (row 10): it pushes into a ring of ints and a
/// ring of a class and pops from both and from a ring of floats that `make_proc` filled. It returns
/// nothing, so what the rings hold is the only trace of a push or a pop that went wrong.
const RING_GRAPH: &str = r#"
class Ev { id: int, gain: float, on: bool }
class Proc { out: Ring[int], evs: Ring[Ev], inbox: Ring[float], scratch: Ev, total: float }
fn make_proc() -> Proc {
    let p = Proc {
        out: Ring[int](capacity: 4),
        evs: Ring[Ev](capacity: 2),
        inbox: Ring[float](capacity: 8),
        scratch: Ev { id: 0, gain: 0.0, on: false },
        total: 0.0,
    }
    for i in 0..5 { p.inbox.try_push_from(float(i) * 0.5) }
    return p
}
fn tick(p: Proc, x: int) {
    p.out.try_push_from(x)
    p.scratch.id = x
    p.scratch.gain = float(x % 1000) * 0.25
    p.scratch.on = x % 2 == 0
    p.evs.try_push_from(p.scratch)
    p.evs.try_push_from(p.scratch)
    if p.evs.try_pop_into(p.scratch) { p.total += p.scratch.gain }
    p.total += p.inbox.try_pop_or(-1.0)
}
fn drain(p: Proc) -> int {
    return p.out.try_pop_or(-1)
}
fn put(p: Proc, x: int) {
    p.out.try_push_from(x)
}
"#;

/// The rings of an activated graph run the same compiled and interpreted: after every call the
/// runner compares the indices and the queued words of each ring (the calls repeat, so the rings
/// fill, refuse and wrap), and again after `deactivate`.
#[test]
fn rings_in_an_activated_graph_hold_the_same_words_in_both_tiers() {
    let roots = ["tick", "drain", "put"];
    let mut spec = Spec::new(&roots, &["make_proc"]);
    spec.activate = Some("make_proc");
    spec.repeat = 3;
    spec.cap = 40;
    let r = run_program(RING_GRAPH, &spec, Setup::default());
    r.assert_clean("rings in a graph");
    assert_eq!(r.faults, 0, "{r:?}");
    assert!(r.calls >= 40, "{r:?}");
}

/// The positive control: a compiled push that ignores a full ring overwrites the oldest slot.
/// `put` returns nothing and changes nothing but the ring, so only the indices and the words the
/// ring holds can show it.
#[test]
fn a_push_that_ignores_a_full_ring_is_seen_in_the_state_of_the_graph() {
    let roots = ["put"];
    let mut spec = Spec::new(&roots, &["make_proc"]);
    spec.activate = Some("make_proc");
    spec.repeat = 3;
    spec.cap = 20;
    spec.options.mutation = Mutation::RingIgnoreFull;
    let r = run_program(RING_GRAPH, &spec, Setup::default());
    assert!(r.mismatch_count >= 1, "{r:?}");
}

// ---- BufferSlot[T] in an activated graph ----

/// A processor that keeps two slots in its fields (row 10 part 2): `make_proc` publishes a buffer
/// to each and latches it (the host's latch, at activation), and publishes a second one to
/// `wave` that waits for the next latch. A compiled `tick` reads both, as an audio block does:
/// `total` and `n` are what the reads gave, and what each slot holds (the current buffer's
/// bytes, `swapped`, what waits, what was given back) is the rest of the state the runner
/// compares.
const SLOT_GRAPH: &str = r#"
class Proc { wave: BufferSlot[float], ids: BufferSlot[int], total: float, n: int }
fn make_proc() -> Proc {
    let p = Proc { wave: BufferSlot[float](), ids: BufferSlot[int](), total: 0.0, n: 0 }
    let a = Buffer[float](3)
    a[0] = 0.5
    a[1] = 1.5
    a[2] = 2.5
    p.wave.publish(a)
    p.wave.latch()
    let b = Buffer[float](2)
    b[0] = 10.0
    b[1] = 20.0
    p.wave.publish(b)
    let i = Buffer[int](2)
    i[0] = 7
    i[1] = 9
    p.ids.publish(i)
    p.ids.latch()
    return p
}
fn tick(p: Proc, x: int) {
    let w = p.wave.current()
    if w.len() > 0 { p.total += w[(x % w.len() + w.len()) % w.len()] }
    if p.ids.swapped() { p.n += 100 }
    let k = p.ids.current()
    if k.len() > 0 { p.n += k[(x % k.len() + k.len()) % k.len()] }
    if p.wave.swapped() { p.n += 1 }
}
"#;

fn slot_spec(mutation: Mutation) -> Spec<'static> {
    let mut spec = Spec::new(&["tick"], &["make_proc"]);
    spec.activate = Some("make_proc");
    spec.repeat = 3;
    spec.cap = 40;
    spec.options.mutation = mutation;
    spec
}

/// The slots of an activated graph read the same buffers compiled and interpreted: after every
/// call the runner compares each slot's pending flag, what was given back, `swapped` and the
/// current buffer's bytes, and again after `deactivate`.
#[test]
fn slots_in_an_activated_graph_hold_the_same_buffers_in_both_tiers() {
    let spec = slot_spec(Mutation::None);
    let r = run_program(SLOT_GRAPH, &spec, Setup::default());
    r.assert_clean("slots in a graph");
    assert_eq!(r.faults, 0, "{r:?}");
    assert!(r.calls >= 20, "{r:?}");
}

/// The positive controls: a compiled `current()` of the wrong length and a compiled `swapped()`
/// that answers the opposite leave the reads (`total`, `n`) wrong, which the state of the graph
/// shows.
#[test]
fn wrong_reads_of_a_slot_are_seen_in_the_state_of_the_graph() {
    for m in [Mutation::SlotShortView, Mutation::SlotSwappedInverted] {
        let spec = slot_spec(m);
        let r = run_program(SLOT_GRAPH, &spec, Setup::default());
        assert!(r.mismatch_count >= 1, "{m:?}: {r:?}");
    }
}

// ---- the examples ----

/// The `.colibri` files of the repository that use `@realtime`, under `dir` (relative to the
/// repository root).
fn realtime_files(dir: &std::path::Path, out: &mut Vec<String>) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for e in entries.flatten() {
        let path = e.path();
        if path.is_dir() {
            realtime_files(&path, out);
        } else if path.extension().is_some_and(|x| x == "colibri")
            && std::fs::read_to_string(&path).is_ok_and(|t| t.contains("@realtime"))
        {
            out.push(path.display().to_string());
        }
    }
}

/// The examples that are `@realtime`: none of `examples/` and `packages/` is today (the gain and
/// the synthesizer of the design are plug-ins, which need a plug-in host package). A
/// file that becomes one fails here until it is a program of the corpus, with its roots and
/// constructors, run like the DSP shapes.
#[test]
fn the_realtime_examples_are_the_ones_the_corpus_runs() {
    let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
    let mut found = Vec::new();
    for d in ["examples", "packages"] {
        realtime_files(&root.join(d), &mut found);
    }
    let run: [&str; 0] = [];
    assert_eq!(
        found, run,
        "an example uses @realtime: add it to the corpus (tests_diff.rs)"
    );
}

// ---- generated programs ----

/// Runs the program of `seed`: its roots over a few edge inputs each. Nothing is written to
/// stderr here; a failure carries the seed and the program.
fn run_seed(seed: u64) -> (Report, String, Vec<u8>, bool, bool) {
    let (g, rng) = super::diff_gen::program(super::diff_gen::Rng::seeded(seed));
    let r = run_generated(&g, seed);
    (
        r,
        g.src,
        rng.recorded().to_vec(),
        g.activate.is_some(),
        g.loose,
    )
}

fn env_u64(name: &str, default: u64) -> u64 {
    std::env::var(name)
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(default)
}

/// Programs from seeds, compiled and interpreted: a bounded number in every test run, more with
/// `COLIBRI_AOT_FUZZ_ITERS=2000 COLIBRI_AOT_FUZZ_SEED=7` (the first seed), `COLIBRI_AOT_FUZZ_ONLY=<seed>`
/// to run one, `COLIBRI_AOT_FUZZ_DUMP=1` to write every program to stderr, and
/// `COLIBRI_AOT_FUZZ_SEEDS=<dir>` to write the bytes that make each program (the seeds of the
/// `aot_diff` fuzz target, in `fuzz/seeds-aot_diff`). A failure names its seed and its program.
#[test]
fn generated_programs_run_the_same_compiled() {
    let (iters, first) = match std::env::var("COLIBRI_AOT_FUZZ_ONLY") {
        Ok(v) => (1, v.parse().expect("a seed")),
        Err(_) => (
            env_u64("COLIBRI_AOT_FUZZ_ITERS", 120),
            env_u64("COLIBRI_AOT_FUZZ_SEED", 0),
        ),
    };
    let dump = std::env::var("COLIBRI_AOT_FUZZ_DUMP").is_ok();
    let seeds_dir = std::env::var("COLIBRI_AOT_FUZZ_SEEDS").ok();
    let (mut calls, mut faults, mut states, mut bad) = (0, 0, 0, 0);
    let (mut activated, mut loose) = (0, 0);
    let (mut promoted_fns, mut promoted_fields) = (0, 0);
    let mut codes = [0usize; colibri_rt_abi::FAULT_CODES as usize];
    for seed in first..first + iters {
        let (r, src, bytes, g_activated, g_loose) = run_seed(seed);
        promoted_fns += r.promoted.len();
        promoted_fields += r.promoted.iter().map(|(_, s)| s.fields).sum::<u32>();
        for (c, n) in codes.iter_mut().zip(r.fault_codes) {
            *c += n;
        }
        activated += usize::from(g_activated);
        loose += usize::from(g_loose);
        if dump {
            eprintln!("--- seed {seed}\n{src}");
        }
        if let Some(dir) = &seeds_dir {
            let path = std::path::Path::new(dir).join(format!("gen-{seed:04}"));
            std::fs::write(path, bytes).expect("the seed directory is writable");
        }
        calls += r.calls;
        faults += r.faults;
        states += r.states;
        if r.mismatch_count > 0 {
            bad += 1;
            eprintln!(
                "seed {seed}: {} disagreements\n{}\n--- program\n{src}",
                r.mismatch_count,
                r.mismatches.join("\n")
            );
        }
    }
    eprintln!(
        "{iters} programs ({activated} activated, {loose} with NaNs compared by class), {calls} \
         calls, {faults} faulted, {states} states compared; faults by code {codes:?}; \
         {promoted_fields} fields promoted in {promoted_fns} functions"
    );
    assert_eq!(bad, 0, "{bad} programs disagree (the seeds are above)");
    if iters >= 100 {
        // Programs on an activated graph (the const table), and most compared bit for bit.
        assert!(activated > 0, "no generated program read the const table");
        // Each program also ran with the promotion off (`run_generated`), and the pass found
        // loops to work on in the generated programs.
        assert!(
            promoted_fns > 0 && promoted_fields > 0,
            "no generated program had a field promoted"
        );
        assert!(
            loose * 2 < iters as usize,
            "{loose} of {iters} compared NaNs by class"
        );
        // Every fault the generator is written to reach is reached, in both tiers alike.
        for code in [
            colibri_rt_abi::FAULT_OVERFLOW,
            colibri_rt_abi::FAULT_DIV_ZERO,
            colibri_rt_abi::FAULT_BOUNDS,
            colibri_rt_abi::FAULT_FROZEN_WRITE,
            colibri_rt_abi::FAULT_PANIC,
            colibri_rt_abi::FAULT_ASSERT,
            colibri_rt_abi::FAULT_CONVERT,
            colibri_rt_abi::FAULT_INTRINSIC,
        ] {
            assert!(
                codes[code as usize] > 0,
                "no generated call faulted {}",
                colibri_rt_abi::fault_name(code)
            );
        }
    }
    // Not a run that faults everywhere or nowhere: both sides of the comparisons are reached.
    assert!(faults * 10 > calls, "{faults} of {calls} calls faulted");
    assert!(
        states * 10 > calls,
        "{states} of {calls} calls compared state"
    );
}

/// The generator keeps writing what its documentation lists (`diff_gen.rs`): across a fixed
/// range of seeds the sources have every form below (a generator that drifted to trivial
/// programs would still pass the comparisons; the faults it reaches are checked by
/// [`generated_programs_run_the_same_compiled`]).
#[test]
fn the_generated_programs_cover_the_allow_list() {
    let wanted: [(&str, usize); 91] = [
        ("for i", 228),
        (".xs {", 3),
        (".ns {", 3),
        ("while w", 136),
        ("{ break }", 24),
        ("{ continue }", 8),
        ("defer ", 26),
        ("match ", 300),
        ("{ return ", 300),
        ("} else {", 300),
        ("Buffer[float]", 83),
        ("SliceMut[float]", 80),
        ("Slice[float]", 68),
        ("Buffer[f32]", 77),
        ("SliceMut[f32]", 79),
        ("Slice[f32]", 75),
        ("Buffer[i32]", 77),
        ("Buffer[u8]", 81),
        ("Buffer[int]", 84),
        (".len()", 207),
        ("[-1]", 45),
        (".fill(", 19),
        (".scale(", 17),
        (".copy_from(", 15),
        (".add_from(", 18),
        (".scale_from(", 20),
        (".v = ", 71),
        (".n = ", 53),
        (".on = ", 36),
        (".k = ", 300),
        (".c.v = ", 24),
        (".xs[", 11),
        (".ns[", 18),
        (".level.load()", 2),
        (".level.swap(", 5),
        (".level.store(", 4),
        (".hits.load()", 4),
        (".hits.fetch_add(", 7),
        (".hits.compare_exchange(", 16),
        (".hits.store(", 2),
        (".pv.get(", 5),
        (".pv.set(", 2),
        (".pv.len()", 4),
        (".area(", 12),
        ("GAIN", 300),
        ("STEPS", 300),
        ("TABLE[", 45),
        ("IDS[", 45),
        ("SCALE", 300),
        ("COUNT", 300),
        ("int(", 263),
        ("float(", 300),
        ("f32(", 264),
        ("i32(", 107),
        ("u8(", 107),
        ("u64(", 73),
        ("u16(", 97),
        (".wrapping_add(", 76),
        (" << (", 22),
        ("f32(float(", 118),
        (".sqrt()", 37),
        (".sin()", 11),
        (".tanh()", 10),
        (".floor()", 33),
        (".ceil()", 34),
        (".max(-8.0) % 3.5", 6),
        (".pow(", 149),
        (".atan2(", 37),
        (".wrapping_", 132),
        (".saturating_", 132),
        (".clamp(", 193),
        (".min(", 186),
        (".is_nan()", 54),
        ("assert(", 142),
        ("panic(", 153),
        ("= g0(", 48),
        // `Option[Cell]`: the forms of a generated option (design 6.2).
        (": Option[Cell] = ", 300),
        ("if let some(", 35),
        ("none => {", 300),
        ("} else { none })", 46),
        ("first_of(", 300),
        (".link", 12),
        (".alt", 8),
        // Strings: a local, a call that takes two, the fields and the `const`s.
        (": str = ", 110),
        ("if same_str(", 69),
        (".names", 13),
        (" == KEY", 17),
        ("KEY ==", 6),
        ("KEYS[", 26),
        ("for w", 12),
        (".name ==", 2),
    ];
    // How many of the programs have each form. The seeds are fixed and so is the generator, so the
    // counts are the same every run: a minimum is a floor under the measured count (half of it, and
    // never under 2), and a generator that drifted so that a form got rarer fails here, where
    // "seen once" would have passed. The rarest are the writes of the rack's sync handles
    // (`pv.set` is one of the 98 outcomes of a write statement).
    const SEEDS: u64 = 600;
    let mut seen = vec![0usize; wanted.len()];
    for seed in 0..SEEDS {
        let (g, _) = super::diff_gen::program(super::diff_gen::Rng::seeded(seed));
        for (n, (form, _)) in seen.iter_mut().zip(&wanted) {
            *n += usize::from(g.src.contains(form));
        }
    }
    let short: Vec<String> = wanted
        .iter()
        .zip(&seen)
        .filter(|((_, min), n)| n < &min)
        .map(|((form, min), n)| format!("{form:?}: {n} of {SEEDS} programs, wanted {min}"))
        .collect();
    assert!(short.is_empty(), "too few programs have {short:#?}");
}

/// The `Rack` that `mk_shape` and `mk_rack` make has `some` and `none` in each of `link` and
/// `alt`, by seed, so that a generated read of either field reaches both arms.
#[test]
fn the_generated_rack_has_both_arms_in_each_option_field() {
    use super::tests::{Arg, Harness, Outcome};
    let src = format!(
        "{}\nfn link_some(r: Rack) -> int {{ if let some(c) = r.link {{ return 1 }} return 0 }}\n\
         fn alt_some(r: Rack) -> int {{ if let some(c) = r.alt {{ return 1 }} return 0 }}\nfn main() {{}}\n",
        super::diff_gen::PRELUDE
    );
    let mut h = Harness::new(&src, &["link_some", "alt_some"]);
    let mut seen = [[false; 2]; 2];
    for seed in 0..6 {
        let id = h.fn_id("mk_rack");
        let r = h
            .machine
            .call(
                &mut h.fiber,
                id,
                vec![colibri_core::value::Value::Int(seed)],
            )
            .unwrap();
        h.keep(&r);
        for (i, name) in ["link_some", "alt_some"].into_iter().enumerate() {
            let Outcome::Int(v) = h.interpret(name, &[Arg::Ref(r.clone())]) else {
                panic!("{name}")
            };
            seen[i][v as usize] = true;
        }
    }
    assert_eq!(seen, [[true; 2]; 2], "[link, alt] x [none, some] by seed");
}

/// The generated field loops call the pure math functions of the run-time table (row 19), and
/// the pass promotes their fields across those calls: with the calls tagged as barriers
/// ([`Mutation::MathNotPure`], the same machine results) fewer fields are promoted, over the
/// programs of a test run.
///
/// The default is 300 programs, not the 120 of the other controls: the statements of strings
/// took a share of the draws (3 of 39), so a field loop with a math call is rarer per program, and
/// the gap the control measures grew with the number of programs (4 fields at 120, 13 at 200, 14 at
/// 240, 25 at 300 with the generator of this file). The threshold below is the same 10 as before.
#[test]
fn generated_field_loops_with_math_calls_are_promoted_across_them() {
    let n = env_u64("COLIBRI_AOT_FUZZ_CONTROLS", 300);
    let fields = |mutation: Mutation| {
        let mut total = 0;
        for seed in 0..n {
            let (g, _) = super::diff_gen::program(super::diff_gen::Rng::seeded(seed));
            let options = Options {
                mutation,
                ..Options::default()
            };
            let r = run_generated_with(&g, seed, options);
            assert_eq!(r.mismatch_count, 0, "seed {seed}: {:?}", r.mismatches);
            total += r.promoted.iter().map(|(_, s)| s.fields).sum::<u32>();
        }
        total
    };
    let (with, without) = (fields(Mutation::None), fields(Mutation::MathNotPure));
    eprintln!("{with} fields promoted with the math calls pure, {without} without");
    assert!(
        with >= without + 10,
        "{with} fields promoted, {without} when the math calls are barriers"
    );
}

/// The positive control of the generator: a defect of the lowering is seen by the generated
/// programs too, within the programs of a test run (the seeds of
/// [`generated_programs_run_the_same_compiled`]), so a generator that stopped reaching the
/// operation (or the comparison) would fail here and not pass silently.
#[test]
fn generated_programs_report_a_defect_of_the_lowering() {
    let n = env_u64("COLIBRI_AOT_FUZZ_CONTROLS", 120);
    for (mutation, kind) in [
        (Mutation::SwapSubF, Miss::Result),
        (Mutation::LtAsLe, Miss::Result),
        // The state after a call, the frozen variant, the fault record's `aux` and line.
        (Mutation::SkipFieldStore, Miss::State),
        (Mutation::NoFrozenCheck, Miss::Result),
        (Mutation::WrongAux, Miss::Aux),
        (Mutation::WrongLine, Miss::Fault),
        // `Option[Cell]` statements: a `some` that takes the `none` arm, and a field read as
        // `none`.
        (Mutation::OptionNeverSome, Miss::Result),
        (Mutation::OptionAlwaysNone, Miss::Result),
        // String statements: a comparison that answers the other way, one that ignores the second
        // length, and a field or element read one byte long.
        (Mutation::StrEqInverted, Miss::Result),
        (Mutation::StrIgnoresLength, Miss::Result),
        (Mutation::StrReadShort, Miss::Result),
    ] {
        let mut seen = Vec::new();
        for seed in 0..n {
            let (g, _) = super::diff_gen::program(super::diff_gen::Rng::seeded(seed));
            let options = Options {
                mutation,
                ..Options::default()
            };
            if run_generated_with(&g, seed, options).count(kind) > 0 {
                seen.push(seed);
                // One is the control; `COLIBRI_AOT_FUZZ_CONTROLS` counts them all.
                if n == 120 {
                    break;
                }
            }
        }
        assert!(
            !seen.is_empty(),
            "{mutation:?}: no generated program of {n} saw it ({kind:?})"
        );
        eprintln!(
            "{mutation:?}: seen by {} programs, first seed {}",
            seen.len(),
            seen[0]
        );
    }
}

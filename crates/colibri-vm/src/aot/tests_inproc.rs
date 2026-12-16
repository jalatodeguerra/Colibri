//! The in-process comparison of `colibri test --realtime` ([`super::inproc`]): the interpreter
//! runs a call, the compiled function runs a copy of it, and [`Native::judge`] says whether the
//! two did the same. The positive controls switch a defect on with `Options::mutation` (a test
//! configuration the CLI cannot reach) and the comparison must see each one.

use std::rc::Rc;

use colibri_check::hir::Program;
use colibri_core::buf::{BufObj, ElemKind};
use colibri_core::value::Value;

use super::inproc::{Built, Interp, Native};
use super::lower::Mutation;
use super::{BudgetPolicy, Options};
use crate::fiber::VmFiber;
use crate::machine::{Machine, NativeMode};

/// What running `name` on `args` came to: `Err` is a build error (what `build-rt` would say),
/// `Ok(None)` a function compared as interpreter only (with the reason in the second field),
/// `Ok(Some(r))` the verdict of the comparison.
struct Run {
    built: Result<Option<Result<(), String>>, String>,
    only: Option<String>,
}

fn load(src: &str) -> (Program, colibri_syntax::SourceMap) {
    crate::source::check_source(src).unwrap_or_else(|e| panic!("the program does not check:\n{e}"))
}

fn line_in(sources: &colibri_syntax::SourceMap, span: colibri_syntax::Span) -> u32 {
    if sources.contains(span.file) {
        sources.line_col(span.file, span.start).0
    } else {
        0
    }
}

fn run(src: &str, name: &str, args: &[Value], options: &Options) -> Run {
    let (program, sources) = load(src);
    let id = program.fn_by_name(name).expect("the function exists");
    let built = match Native::build_with(&program, id, &|s| line_in(&sources, s), options) {
        Ok(b) => b,
        Err(e) => {
            return Run {
                built: Err(e),
                only: None,
            };
        }
    };
    let native = match built {
        Built::Ready(n) => n,
        Built::InterpreterOnly(why) => {
            return Run {
                built: Ok(None),
                only: Some(why),
            };
        }
    };
    let case = match native.prepare(args) {
        Ok(c) => c,
        Err(why) => {
            return Run {
                built: Ok(None),
                only: Some(why),
            };
        }
    };
    let mut machine = Machine::new(Box::new(std::io::sink()), 1000);
    machine.set_native(NativeMode::Off);
    machine.load(&program);
    let mut fiber = VmFiber::new();
    machine.run_module(&mut fiber).expect("the module runs");
    let verdict = match machine.call(&mut fiber, id, args.to_vec()) {
        Ok(v) => native.judge(&case, &Interp::Returned(&v)),
        Err(p) => {
            let top = p.stack.first().expect("a panic has a stack");
            native.judge(
                &case,
                &Interp::Panicked {
                    message: &p.message,
                    function: &top.function,
                    line: line_in(&sources, top.span),
                },
            )
        }
    };
    Run {
        built: Ok(Some(verdict)),
        only: None,
    }
}

fn mutated(mutation: Mutation) -> Options {
    Options {
        mutation,
        ..Options::default()
    }
}

fn agrees(src: &str, name: &str, args: &[Value]) {
    let r = run(src, name, args, &Options::default());
    match r.built {
        Ok(Some(Ok(()))) => {}
        other => panic!("expected agreement, got {other:?} (only: {:?})", r.only),
    }
}

fn differs(src: &str, name: &str, args: &[Value], options: &Options) -> String {
    match run(src, name, args, options).built {
        Ok(Some(Err(e))) => e,
        other => panic!("expected a difference, got {other:?}"),
    }
}

fn floats(n: usize, f: impl Fn(usize) -> f64) -> Rc<BufObj> {
    let b = BufObj::zeroed(ElemKind::F64, n).expect("a small buffer");
    for i in 0..n {
        b.set(i as i64, &Value::Float(f(i))).expect("a float");
    }
    b
}

const ARITH: &str = "
fn add(a: int, b: int) -> int { return a + b }
fn sub(a: float, b: float) -> float { return a - b }
fn lt(a: int, b: int) -> bool { return a < b }
fn div(a: int, b: int) -> int { return a / b }
";

const BUFS: &str = "
fn scale(b: Buffer[float], k: float) -> float {
    let mut s = 0.0
    for i in 0..b.len() {
        b[i] = b[i] * k
        s += b[i]
    }
    return s
}
fn lower(b: Buffer[float]) {
    for i in 0..b.len() { b[i] = b[i] - 1.0 }
}
fn gain(inp: Slice[float], out: SliceMut[float], g: float) {
    for i in 0..inp.len() { out[i] = inp[i] * g }
}
";

#[test]
fn a_scalar_call_agrees() {
    agrees(ARITH, "add", &[Value::Int(2), Value::Int(40)]);
    agrees(ARITH, "sub", &[Value::Float(5.0), Value::Float(2.0)]);
    agrees(ARITH, "lt", &[Value::Int(3), Value::Int(3)]);
}

#[test]
fn a_buffer_call_agrees_in_result_and_contents() {
    agrees(
        BUFS,
        "scale",
        &[Value::Buf(floats(8, |i| i as f64)), Value::Float(2.5)],
    );
}

#[test]
fn the_same_fault_agrees() {
    // Both tiers divide by zero in the same function on the same line.
    agrees(ARITH, "div", &[Value::Int(1), Value::Int(0)]);
}

#[test]
fn a_swapped_float_subtraction_is_a_mismatch() {
    let msg = differs(
        ARITH,
        "sub",
        &[Value::Float(5.0), Value::Float(2.0)],
        &mutated(Mutation::SwapSubF),
    );
    assert!(msg.contains("result"), "{msg}");
}

#[test]
fn a_comparison_that_is_not_strict_is_a_mismatch() {
    differs(
        ARITH,
        "lt",
        &[Value::Int(3), Value::Int(3)],
        &mutated(Mutation::LtAsLe),
    );
}

#[test]
fn a_wrong_line_in_a_fault_is_a_mismatch() {
    let msg = differs(
        ARITH,
        "div",
        &[Value::Int(1), Value::Int(0)],
        &mutated(Mutation::WrongLine),
    );
    assert!(msg.contains("line"), "{msg}");
}

#[test]
fn a_wrong_aux_in_a_fault_is_a_mismatch() {
    differs(
        ARITH,
        "div",
        &[Value::Int(1), Value::Int(0)],
        &mutated(Mutation::WrongAux),
    );
}

#[test]
fn a_buffer_that_differs_after_the_call_is_named() {
    let b = floats(4, |i| i as f64);
    let msg = differs(
        BUFS,
        "lower",
        &[Value::Buf(b)],
        &mutated(Mutation::SwapSubF),
    );
    assert!(msg.contains("buffer argument 1 differs"), "{msg}");
    // And the same call without the defect agrees.
    agrees(BUFS, "lower", &[Value::Buf(floats(4, |i| i as f64))]);
}

#[test]
fn the_budget_of_the_entry_is_used_and_its_fault_is_reported() {
    // The interpreter returns; the compiled loop runs out of a budget of 7 steps.
    let src = "
fn spin(n: int) -> int {
    let mut s = 0
    for i in 0..n { s += i }
    return s
}";
    let options = Options {
        budget_policy: BudgetPolicy {
            overrides: [Some(7), None, None],
            ..BudgetPolicy::default()
        },
        ..Options::default()
    };
    let msg = differs(src, "spin", &[Value::Int(1000)], &options);
    assert!(msg.contains("BUDGET"), "{msg}");
    // With the default hint the same call agrees.
    agrees(src, "spin", &[Value::Int(1000)]);
}

#[test]
fn an_object_argument_is_interpreter_only_not_a_failure() {
    let src = "
class Box { v: int }
fn get(b: Box) -> int { return b.v }
";
    let (program, sources) = load(src);
    let id = program.fn_by_name("get").unwrap();
    match Native::build(&program, id, &|s| line_in(&sources, s)).unwrap() {
        Built::InterpreterOnly(why) => assert!(why.contains("object"), "{why}"),
        Built::Ready(_) => panic!("an object parameter must not be compared"),
    }
}

#[test]
fn a_form_the_compiler_refuses_is_a_build_error_in_the_words_of_build_rt() {
    // `print` has no compiled form.
    let src = "
fn loud(x: int) -> int {
    print(x)
    return x
}";
    let (program, sources) = load(src);
    let id = program.fn_by_name("loud").unwrap();
    let msg = match Native::build(&program, id, &|s| line_in(&sources, s)) {
        Err(e) => e,
        Ok(_) => panic!("print must be refused"),
    };
    assert!(
        msg.starts_with("not compilable: loud: line 3: pc "),
        "{msg}"
    );
    // The text `build-rt` prints for the same refusal is this `describe` of the same error.
    let mut module = super::harness::jit_module();
    let err = super::compile_with(
        &mut module,
        &program,
        &[id],
        &|s| line_in(&sources, s),
        &Options::default(),
    )
    .expect_err("refused");
    assert_eq!(msg, super::inproc::describe(&err));
}

const PANICS: &str = "
fn pick(a: int) -> int {
    if a > 0 {
        panic(\"first\")
    }
    if a < 0 {
        panic(\"second\")
    }
    return 0
}
";

#[test]
fn a_panic_is_compared_by_the_message_its_aux_names() {
    agrees(PANICS, "pick", &[Value::Int(1)]);
    agrees(PANICS, "pick", &[Value::Int(-1)]);
    // `aux` one too far names the other literal: the same code, function and line, another
    // message.
    let msg = differs(
        PANICS,
        "pick",
        &[Value::Int(1)],
        &mutated(Mutation::WrongAux),
    );
    assert!(msg.contains("the message `second`"), "{msg}");
    // And past the end of the table it names none.
    let msg = differs(
        PANICS,
        "pick",
        &[Value::Int(-1)],
        &mutated(Mutation::WrongAux),
    );
    assert!(msg.contains("names no message"), "{msg}");
}

#[test]
fn a_buffer_given_twice_is_one_buffer_in_the_compiled_run_too() {
    // In place, as the guide shows it: the interpreter reads what it wrote, and so must the
    // compiled run (two copies would read the old values and leave the first copy as it was).
    let b = floats(4, |i| i as f64 + 1.0);
    agrees(
        BUFS,
        "gain",
        &[Value::Buf(Rc::clone(&b)), Value::Buf(b), Value::Float(2.0)],
    );
    // Two buffers stay two.
    agrees(
        BUFS,
        "gain",
        &[
            Value::Buf(floats(4, |i| i as f64)),
            Value::Buf(floats(4, |_| 0.0)),
            Value::Float(2.0),
        ],
    );
}

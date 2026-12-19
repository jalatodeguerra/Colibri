//! Tests that need the machine's internals: calls from Rust into Colibri while the dispatch
//! loop is running (`NativeEntry` frames), and the frame and window model.

use std::cell::{Cell, RefCell};
use std::rc::Rc;
use std::sync::Arc;

use colibri_check::hir::FnId;
use colibri_core::chan::Sent;
use colibri_core::engine::Engine;
use colibri_core::portable::Portable;
use colibri_core::value::Value;

use crate::bytecode::Op;
use crate::fiber::VmFiber;
use crate::machine::Machine;
use crate::source::check_source;

#[derive(Clone, Default)]
struct Out(Rc<RefCell<Vec<u8>>>);

impl std::io::Write for Out {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        self.0.borrow_mut().extend_from_slice(buf);
        Ok(buf.len())
    }
    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

fn load(src: &str) -> (Machine, colibri_check::hir::Program, Out) {
    let (program, _) = check_source(src).expect("the program checks");
    let out = Out::default();
    let mut m = Machine::new(Box::new(out.clone()), 1000);
    m.load(&program);
    (m, program, out)
}

fn fn_id(p: &colibri_check::hir::Program, name: &str) -> FnId {
    p.fn_by_name(name).expect("the function exists")
}

#[test]
fn native_entries_nest_inside_the_dispatch_loop() {
    let src = "
fn inner(n: int) -> int => n * 2
fn boom(n: int) -> int => 10 / n
fn echo(s: str) -> str => s + \"!\"
fn work(a: int) -> int {
    let b = a + 1
    let tag = \"t\" + \"ag\"
    print(b)
    print(tag)
    return a + b
}
fn main() { print(work(5)) }
";
    let (mut m, program, out) = load(src);
    let (inner, boom, echo) = (
        fn_id(&program, "inner"),
        fn_id(&program, "boom"),
        fn_id(&program, "echo"),
    );
    let fired = Rc::new(Cell::new(0));
    let seen = Rc::new(RefCell::new(Vec::new()));
    {
        let (fired, seen) = (Rc::clone(&fired), Rc::clone(&seen));
        m.print_hook = Some(Rc::new(move |m: &mut Machine, fiber: &mut VmFiber| {
            fired.set(fired.get() + 1);
            // `main -> work` are running for the two prints in `work`, `main` for the last:
            // the nested entries sit above every live window.
            let depth = fiber.depth();
            assert!(depth == 1 || depth == 2);
            let top = fiber.top();
            let r = m.call_fn(fiber, inner, vec![Value::Int(21)]);
            assert!(matches!(r, Ok(Value::Int(42))), "{r:?}");
            assert_eq!(fiber.depth(), depth, "the nested frame popped");
            // A string argument is owned by the entry and released by it.
            let r = m.call_fn(fiber, echo, vec![Value::Str(Rc::from("hi"))]);
            assert!(matches!(&r, Ok(Value::Str(s)) if &**s == "hi!"), "{r:?}");
            // A panic in the nested call unwinds only the nested frames.
            let Err(colibri_core::ctl::Ctl::Panic(info)) =
                m.call_fn(fiber, boom, vec![Value::Int(0)])
            else {
                panic!("expected a panic")
            };
            seen.borrow_mut().push((
                info.message.clone(),
                info.stack
                    .iter()
                    .map(|t| t.function.clone())
                    .collect::<Vec<_>>(),
            ));
            assert_eq!(fiber.depth(), depth);
            assert_eq!(fiber.top(), top, "no window was left behind");
            // Re-entering twice deep: a nested call that is itself running while we call again
            // is covered by `inner` being entered on top of `work`'s window, not main's.
        }));
    }
    let mut fiber = VmFiber::new();
    m.run_module(&mut fiber).expect("the module runs");
    let main = fn_id(&program, "main");
    m.call(&mut fiber, main, Vec::new()).expect("main runs");
    assert_eq!(fired.get(), 3, "print ran in work twice and in main once");
    assert_eq!(String::from_utf8_lossy(&out.0.borrow()), "6\ntag\n11\n");
    let seen = seen.borrow();
    assert_eq!(seen[0].0, "division by zero");
    assert_eq!(seen[0].1, ["boom", "work", "main"]);
    assert_eq!(seen[2].1, ["boom", "main"]);
}

#[test]
fn a_nested_entry_starts_above_the_live_window_and_leaves_it_untouched() {
    // `work` keeps a string alive in a register while the hook enters Colibri from Rust: the
    // string must survive and still be dropped by `work` itself (the debug check of the
    // Unit invariant fails the test otherwise).
    let src = "
fn echo(s: str) -> str => s + \"?\"
fn work(a: str) -> str {
    let b = a + \"1\"
    print(b)
    let c = b + \"2\"
    return c + a
}
print(work(\"x\"))
";
    let (mut m, program, out) = load(src);
    let echo = fn_id(&program, "echo");
    let bases = Rc::new(RefCell::new(Vec::new()));
    {
        let bases = Rc::clone(&bases);
        m.print_hook = Some(Rc::new(move |m: &mut Machine, fiber: &mut VmFiber| {
            bases.borrow_mut().push(fiber.top());
            for _ in 0..3 {
                let r = m.call_fn(fiber, echo, vec![Value::Str(Rc::from("p"))]);
                assert!(matches!(&r, Ok(Value::Str(s)) if &**s == "p?"), "{r:?}");
            }
        }));
    }
    let mut fiber = VmFiber::new();
    m.run_module(&mut fiber).expect("the module runs");
    assert_eq!(String::from_utf8_lossy(&out.0.borrow()), "x1\nx12x\n");
    // The registers above every frame hold nothing that owns a value.
    assert!(fiber.regs.iter().all(crate::fiber::is_scalar_value));
    assert!(!bases.borrow().is_empty());
}

#[test]
fn the_call_depth_limit_counts_nested_entries_too() {
    let src = "fn f(n: int) -> int => n\nfn main() { print(1) }\n";
    let (mut m, program, _out) = load(src);
    // `main` is one frame; a call from Rust on top of it would be the second.
    m.max_depth = 1;
    let f = fn_id(&program, "f");
    let refused = Rc::new(Cell::new(false));
    {
        let refused = Rc::clone(&refused);
        m.print_hook = Some(Rc::new(move |m: &mut Machine, fiber: &mut VmFiber| {
            let Err(colibri_core::ctl::Ctl::Panic(info)) = m.call_fn(fiber, f, vec![Value::Int(1)])
            else {
                panic!("the nested call should be refused")
            };
            assert_eq!(info.message, "stack overflow: more than 1 nested calls");
            assert_eq!(fiber.depth(), 1);
            refused.set(true);
        }));
    }
    let mut fiber = VmFiber::new();
    m.run_module(&mut fiber).expect("the module runs");
    let main = fn_id(&program, "main");
    m.call(&mut fiber, main, Vec::new()).expect("main runs");
    assert!(refused.get());
}

#[test]
fn a_panic_inside_a_native_entry_leaves_no_value_in_any_register() {
    let src = "
fn bad(s: str, z: int) -> int {
    let t = s + \"x\"
    let u = t + \"y\"
    return 10 / z
}
fn main() { print(1) }
";
    let (mut m, program, _out) = load(src);
    let bad = fn_id(&program, "bad");
    let ran = Rc::new(Cell::new(false));
    {
        let ran = Rc::clone(&ran);
        m.print_hook = Some(Rc::new(move |m: &mut Machine, fiber: &mut VmFiber| {
            let r = m.call_fn(fiber, bad, vec![Value::Str(Rc::from("s")), Value::Int(0)]);
            assert!(matches!(r, Err(colibri_core::ctl::Ctl::Panic(_))));
            assert!(
                fiber.regs.iter().all(crate::fiber::is_scalar_value),
                "a register still owns a value after the unwind: {:?}",
                fiber.regs
            );
            ran.set(true);
        }));
    }
    let mut fiber = VmFiber::new();
    m.run_module(&mut fiber).expect("the module runs");
    let main = fn_id(&program, "main");
    m.call(&mut fiber, main, Vec::new()).expect("main runs");
    assert!(ran.get());
}

#[test]
fn a_script_value_used_through_a_function_before_its_line_panics_at_run_time() {
    // The checker rejects a direct use, so the use is made from outside the program's text:
    // the print hook calls `get` while the script is still before the line of `late`.
    let src = "fn get() -> int => late
print(1)
let late = 5
print(late)
";
    let (mut m, program, out) = load(src);
    let get = fn_id(&program, "get");
    let msgs = Rc::new(RefCell::new(Vec::new()));
    {
        let msgs = Rc::clone(&msgs);
        m.print_hook = Some(Rc::new(
            move |m: &mut Machine, fiber: &mut VmFiber| match m.call_fn(fiber, get, Vec::new()) {
                Err(colibri_core::ctl::Ctl::Panic(info)) => {
                    msgs.borrow_mut().push(info.message.clone());
                }
                Ok(v) => msgs.borrow_mut().push(format!("returned {v:?}")),
                Err(_) => msgs.borrow_mut().push("other".to_string()),
            },
        ));
    }
    let mut fiber = VmFiber::new();
    m.run_module(&mut fiber).expect("the module runs");
    let msgs = msgs.borrow();
    // The first print runs before `late` has its value, the second after.
    assert_eq!(msgs.len(), 2, "{msgs:?}");
    assert!(
        msgs[0].contains("`late` is used before it is initialised")
            && msgs[0].contains("the script has not reached its line"),
        "{msgs:?}"
    );
    assert!(msgs[1].starts_with("returned"), "{msgs:?}");
    assert_eq!(String::from_utf8_lossy(&out.0.borrow()), "1\n5\n");
}

const SHAPES: &str = "
interface Speak { fn say(self) -> str }
struct A { n: int }
impl Speak for A { fn say(self) -> str => \"A{VERSION}\" }
fn run() -> str {
    let s: Speak = A { n: 1 }
    return s.say()
}
fn main() { print(run()) }
";

fn shapes(version: &str) -> String {
    SHAPES.replace("{VERSION}", version)
}

fn cache_of(chunk: &crate::bytecode::Chunk) -> Option<crate::bytecode::IcEntry> {
    use crate::bytecode::Site;
    chunk.sites.iter().find_map(|s| match s {
        Site::Iface(i) => Some(i.cache.iter().find_map(std::cell::Cell::get)),
        _ => None,
    })?
}

/// The cache of an interface call site lives in its chunk and names the load it was made for:
/// a chunk that a running frame keeps across a patch refreshes its entry (and runs the new
/// body of the method) instead of trusting the old one, and a new chunk starts empty.
#[test]
fn an_inline_cache_does_not_outlive_a_patch() {
    let (mut m, program, _out) = load(&shapes("1"));
    let mut fiber = VmFiber::new();
    let run = fn_id(&program, "run");
    let r = m.call(&mut fiber, run, vec![]).expect("runs");
    assert!(matches!(&r, Value::Str(s) if &**s == "A1"), "{r:?}");
    let old = m.chunk_of(run).expect("exists").expect("compiles");
    let first = cache_of(&old).expect("a filled cache");
    assert_eq!(first.epoch, m.epoch);

    let (patched, _) = check_source(&shapes("2")).expect("checks");
    m.patch(&patched).expect("same declarations");
    assert_ne!(first.epoch, m.epoch, "a patch starts a new epoch");
    let fresh = m.chunk_of(run).expect("exists").expect("compiles");
    assert!(cache_of(&fresh).is_none(), "a new chunk has no cache");
    let again = m.enter(&mut fiber, Rc::clone(&old), vec![]).0;
    assert!(
        matches!(&again, Ok(Value::Str(s)) if &**s == "A2"),
        "{again:?}"
    );
    let refreshed = cache_of(&old).expect("a filled cache");
    assert_eq!(refreshed.epoch, m.epoch, "the old chunk's entry was remade");
}

/// A closure called from Rust gets its captures installed and releases them with the frame.
#[test]
fn a_closure_called_from_rust_runs_with_its_captures() {
    let src = "
fn make(n: int) -> fn(int) -> int {
    let label = \"x\" + \"y\"
    return fn(k) => if label == \"xy\" { n + k + 2 } else { 0 }
}
fn main() {}
";
    let (mut m, program, _out) = load(src);
    let mut fiber = VmFiber::new();
    let f = m
        .call(&mut fiber, fn_id(&program, "make"), vec![Value::Int(10)])
        .expect("makes");
    assert!(matches!(f, Value::Closure(_)));
    let r = m.call_value(
        &mut fiber,
        &f,
        vec![Value::Int(5)],
        colibri_syntax::Span::new(colibri_syntax::FileId(0), 0, 0),
    );
    assert!(matches!(r, Ok(Value::Int(17))), "{r:?}");
}

#[test]
fn native_code_that_calls_user_code_counts_as_native_depth_and_the_closure_built_ins_do_not() {
    // `print` and `sort` call the user's `show` and `cmp` from Rust: no coroutine may pause there
    // (`native_depth`). A call the program makes itself, and a closure of `map` (Colibri code
    // here), are ordinary calls.
    let src = "
struct X { n: int }
impl Show for X { fn show(self) -> str {
    print(\"in show\")
    return \"x\"
} }
impl Ord for X { fn cmp(self, other: X) -> int {
    print(\"in cmp\")
    return self.n - other.n
} }
fn main() {
    let x = X { n: 1 }
    print(x)
    let t = x.show()
    print(t)
    let mut xs = [X { n: 2 }, x]
    xs.sort()
    let ys = [1].map(fn(v) {
        print(\"in map\")
        return v
    })
}
";
    let (mut m, program, out) = load(src);
    let depths = Rc::new(RefCell::new(Vec::new()));
    {
        let depths = Rc::clone(&depths);
        m.print_hook = Some(Rc::new(move |_: &mut Machine, fiber: &mut VmFiber| {
            depths.borrow_mut().push(fiber.state.native_depth);
        }));
    }
    let mut fiber = VmFiber::new();
    m.run_module(&mut fiber).expect("the module runs");
    let main = fn_id(&program, "main");
    m.call(&mut fiber, main, Vec::new()).expect("main runs");
    assert_eq!(
        String::from_utf8_lossy(&out.0.borrow()),
        "in show\nx\nin show\nx\nin cmp\nin map\n"
    );
    // 1 only for the prints inside `show` (run by `print`) and `cmp` (run by `sort`).
    assert_eq!(*depths.borrow(), [0, 1, 0, 0, 1, 0], "one entry per print");
    assert_eq!(fiber.state.native_depth, 0);
}

/// A program whose function `big` has more locals than a frame has registers: the checker accepts
/// such a program (it is made here by adding locals to a checked one), the compiler cannot. That
/// is the program's doing, so the VM says so plainly.
fn program_with_an_uncompilable_function() -> colibri_check::hir::Program {
    let (mut program, _) =
        check_source("fn big() -> int => 1\nfn main() { print(big()) }\n").expect("checks");
    let big = fn_id(&program, "big");
    let body = Rc::get_mut(&mut program.fns[big.0 as usize].body).expect("the only holder");
    let local = colibri_check::hir::LocalInfo {
        name: "x".to_string(),
        ty: colibri_check::types::Ty::Int(colibri_check::types::IntTy::I64),
        mutable: false,
        storage: colibri_check::hir::Storage::Slot,
        span: colibri_syntax::Span::new(colibri_syntax::FileId(0), 0, 0),
    };
    body.locals.extend(std::iter::repeat_n(local, 70_000));
    program
}

/// A program whose function `big` breaks out of a loop that is not there: the checker would not
/// accept it, and the compiler fails on it, which is an internal error.
fn program_with_a_function_the_compiler_fails_on() -> colibri_check::hir::Program {
    let (mut program, _) =
        check_source("fn big() -> int => 1\nfn main() { print(big()) }\n").expect("checks");
    let big = fn_id(&program, "big");
    let body = Rc::get_mut(&mut program.fns[big.0 as usize].body).expect("the only holder");
    let span = body.span;
    body.block.stmts.push(colibri_check::hir::Stmt {
        span,
        kind: colibri_check::hir::StmtKind::Break(colibri_check::hir::LoopId(99)),
    });
    program
}

fn panic_text(f: impl FnOnce()) -> Option<String> {
    let payload = std::panic::catch_unwind(std::panic::AssertUnwindSafe(f)).err()?;
    Some(
        payload
            .downcast_ref::<String>()
            .cloned()
            .or_else(|| payload.downcast_ref::<&str>().map(|s| s.to_string()))
            .unwrap_or_default(),
    )
}

/// Chunks are compiled on first use, so a function that cannot be compiled is found by the run
/// that calls it; with `set_compile_all` the load finds it, whether or not anything calls it.
#[test]
fn compile_all_finds_an_uncompilable_function_at_load() {
    let program = program_with_a_function_the_compiler_fails_on();
    let mut lazy = Machine::new(Box::new(Out::default()), 100);
    lazy.load(&program);
    let mut fiber = VmFiber::new();
    let main = fn_id(&program, "main");
    let _ = lazy.call(&mut fiber, main, vec![]);
    let err = lazy.chunk_of(fn_id(&program, "big")).expect("exists");
    assert!(err.is_err(), "the function cannot be compiled");

    let mut eager = Machine::new(Box::new(Out::default()), 100);
    eager.set_compile_all(true);
    let text = panic_text(|| eager.load(&program)).expect("the load fails");
    assert!(
        text.contains("internal error: cannot compile `big`: a `break` or `continue` outside"),
        "{text}"
    );
}

/// The same for a patch: the new bodies are compiled when they are swapped in.
#[test]
fn compile_all_covers_a_patch_and_compiles_what_the_program_has() {
    let (program, _) = check_source("fn big() -> int => 1\nfn main() { print(big()) }\n").unwrap();
    let mut m = Machine::new(Box::new(Out::default()), 100);
    m.set_compile_all(true);
    m.load(&program);
    let big = fn_id(&program, "big");
    assert!(
        m.fns[big.0 as usize].chunk.get().is_some(),
        "compiled at the load, not at a call"
    );
    let bad = program_with_a_function_the_compiler_fails_on();
    let text = panic_text(|| {
        let _ = m.patch(&bad);
    })
    .expect("the patch fails");
    assert!(
        text.contains("internal error: cannot compile `big`"),
        "{text}"
    );
}

#[test]
fn a_chunk_that_names_a_register_beyond_its_window_is_refused() {
    use crate::bytecode::Op;
    let (m, program, _) = load("fn f(a: int) -> int => a + 1\nfn main() { print(f(1)) }\n");
    let f = fn_id(&program, "f");
    let chunk =
        crate::compile::compile_body(&m.fns[f.0 as usize].body, Some(f), &m.env).expect("compiles");
    assert!(chunk.verify_registers().is_ok());
    // An instruction that the dispatch loop runs unchecked, aimed past `nregs`.
    let past = chunk.nregs;
    chunk.code[0].set(Op::LoadInt { d: past, i: 1 });
    let why = chunk
        .verify_registers()
        .expect_err("a register past the window");
    assert!(why.contains("beyond"), "{why}");
    // A boundary: the last register of the window is fine, a range that ends past it is not.
    chunk.code[0].set(Op::LoadInt { d: past - 1, i: 1 });
    assert!(chunk.verify_registers().is_ok());
    chunk.code[0].set(Op::DropN { r: past - 1, n: 2 });
    assert!(chunk.verify_registers().is_err());
}

#[test]
fn integers_in_strings_print_as_show_does() {
    let src = "fn main() {
    let a = 0
    let b = -7
    let c = 9223372036854775807
    let d = -9223372036854775807 - 1
    let e = 1234567890
    print(\"{a}|{b}|{c}|{d}|{e}\")
    print(\"{d}\")
    print(\"{b}\")
}
";
    let (mut m, program, out) = load(src);
    let mut fiber = VmFiber::new();
    m.run_module(&mut fiber).expect("the module runs");
    m.call(&mut fiber, fn_id(&program, "main"), Vec::new())
        .expect("main runs");
    assert_eq!(
        String::from_utf8_lossy(&out.0.borrow()),
        "0|-7|9223372036854775807|-9223372036854775808|1234567890\n-9223372036854775808\n-7\n"
    );
}

/// Runs `main` of `src` with the probe of safepoints hung on it; the kinds that ran, in order.
fn safepoint_run(
    src: &str,
    wants: &[(colibri_core::safepoint::SafepointKind, u32)],
) -> (Vec<colibri_core::safepoint::SafepointKind>, u64) {
    let (mut m, program, _out) = load(src);
    for (kind, every) in wants {
        m.core
            .want_safepoints(*kind, std::num::NonZeroU32::new(*every).unwrap());
    }
    let seen = Rc::new(RefCell::new(Vec::new()));
    let sink = Rc::clone(&seen);
    m.set_safepoint_probe(Some(Box::new(move |due, _| {
        sink.borrow_mut().push(due.kind)
    })));
    let mut fiber = VmFiber::new();
    m.call(&mut fiber, fn_id(&program, "main"), Vec::new())
        .expect("main runs");
    let steps = m.core().steps_used();
    let seen = seen.borrow().clone();
    (seen, steps)
}

const SPIN: &str =
    "fn main() {\n    let mut t = 0\n    for i in 0..200 {\n        t += i\n    }\n}";

#[test]
fn the_consumers_of_a_safepoint_run_memory_then_debugger_then_profiler() {
    use colibri_core::safepoint::SafepointKind::{Debugger, Memory, Profiler};
    // Asked for in the reverse order, with the same interval: they come out in the fixed one.
    let (seen, _) = safepoint_run(SPIN, &[(Profiler, 10), (Debugger, 10), (Memory, 10)]);
    assert!(seen.len() >= 3 * 10, "{}", seen.len());
    for group in seen.chunks(3) {
        assert_eq!(group, [Memory, Debugger, Profiler]);
    }
}

#[test]
fn each_consumer_runs_about_every_interval_it_asked_for() {
    use colibri_core::safepoint::SafepointKind::{Debugger, Memory, Profiler};
    let (seen, steps) = safepoint_run(SPIN, &[(Memory, 100), (Debugger, 10), (Profiler, 50)]);
    let count = |k| seen.iter().filter(|s| **s == k).count() as u64;
    // The slice is the smallest interval, so nobody runs more often than asked, and every
    // consumer runs about as often as asked (a window ends at an instruction boundary).
    for (kind, every) in [(Memory, 100), (Debugger, 10), (Profiler, 50)] {
        let n = count(kind);
        assert!(
            n <= steps / every,
            "{kind:?} ran {n} times in {steps} steps"
        );
        assert!(
            n + 2 >= steps / every,
            "{kind:?} ran {n} times in {steps} steps"
        );
    }
}

#[test]
fn nothing_runs_without_a_consumer_or_after_it_is_dropped() {
    use colibri_core::safepoint::SafepointKind::Profiler;
    let (seen, _) = safepoint_run(SPIN, &[]);
    assert!(seen.is_empty());
    let (mut m, program, _out) = load(SPIN);
    let every = std::num::NonZeroU32::new(5).unwrap();
    m.core.want_safepoints(Profiler, every);
    m.core.drop_safepoints(Profiler);
    let mut fiber = VmFiber::new();
    m.call(&mut fiber, fn_id(&program, "main"), Vec::new())
        .unwrap();
    assert_eq!(m.core().safepoint_hits(Profiler), 0);
}

/// What a probe saw of one safepoint: the consumer, the depth of the stack, and the top frame's
/// function and pc.
#[derive(Clone, Debug)]
struct Seen {
    due: colibri_core::safepoint::Due,
    depth: usize,
    top: Option<(Option<FnId>, u32)>,
}

/// Runs `main` of `src` with a profiler safepoint every `every` steps; what each one saw, the
/// steps of the run, and the function ids by name.
fn probe_run(src: &str, every: u32, names: &[&str]) -> (Vec<Seen>, u64, Vec<FnId>) {
    use colibri_core::safepoint::SafepointKind::Profiler;
    let (mut m, program, _out) = load(src);
    m.core
        .want_safepoints(Profiler, std::num::NonZeroU32::new(every).unwrap());
    let seen = Rc::new(RefCell::new(Vec::new()));
    let sink = Rc::clone(&seen);
    m.set_safepoint_probe(Some(Box::new(move |due, fiber| {
        sink.borrow_mut().push(Seen {
            due,
            depth: fiber.frames.len(),
            top: fiber.frames.last().map(|f| (f.chunk.fn_id, f.pc)),
        });
    })));
    let mut fiber = VmFiber::new();
    m.call(&mut fiber, fn_id(&program, "main"), Vec::new())
        .expect("main runs");
    let steps = m.core().steps_used();
    let seen = seen.borrow().clone();
    let ids = names.iter().map(|n| fn_id(&program, n)).collect();
    (seen, steps, ids)
}

/// A `for` over a list takes its trips on an inline path: with nothing in the body to charge, that
/// path must still hand the end of every window to the safepoint, not skip them to the end of the
/// list.
#[test]
fn a_for_over_a_list_with_an_empty_body_meets_every_slice_end() {
    let src = "fn main() {
    let xs = (0..3000).to_list()
    for x in xs {
    }
}";
    for slice in [7u32, 100] {
        let (seen, steps, _) = probe_run(src, slice, &[]);
        let hits: u64 = seen.iter().map(|s| s.due.intervals).sum();
        assert_eq!(hits, steps / u64::from(slice), "slice {slice}");
    }
}

/// The call that ends a slice is charged to the caller, but the safepoint runs in the callee: a
/// debugger that stops at every step stops at its first statement, not its second.
#[test]
fn the_safepoint_of_a_call_sees_the_callee_s_first_statement() {
    let src = "fn f() {
    let a = 1
    let b = 2
    let c = a + b
    print(c)
}
fn main() {
    f()
}";
    let (seen, _, ids) = probe_run(src, 1, &["f"]);
    let f = ids[0];
    let first = seen
        .iter()
        .find(|s| s.top.is_some_and(|(id, _)| id == Some(f)))
        .expect("a safepoint inside f");
    // The callee's frame is on top, at its opening: nothing of its body has run.
    assert!(first.top.unwrap().1 <= 1, "{first:?}");
    assert!(first.depth >= 2, "{first:?}");
}

/// A native loop that charges many steps at once is many intervals, and says so.
#[test]
fn a_big_charge_reports_how_many_intervals_it_was() {
    let src = "fn main() {
    let xs = (0..1000).to_list()
    let ys = xs.map(fn(x) => x + 1)
    print(ys.len())
    let mut t = 0
    while t < 40 {
        t += 1
    }
}";
    let (seen, steps, _) = probe_run(src, 7, &[]);
    let total: u64 = seen.iter().map(|s| s.due.intervals).sum();
    let biggest = seen.iter().map(|s| s.due.intervals).max().unwrap();
    // The map walked 1000 elements in one charge: about 1000 / 7 intervals in one sample.
    assert!(
        biggest >= 100,
        "the biggest sample stood for {biggest} intervals"
    );
    assert_eq!(total, steps / 7, "{steps} steps");
    assert!(seen.iter().all(|s| s.due.every == 7));
}

#[test]
fn a_consumer_that_fails_after_a_native_loop_unwinds_the_call_cleanly() {
    use colibri_core::safepoint::SafepointKind::Memory;
    // `xs.map` over 60 elements runs as one native loop that charges its steps at once; the
    // slice ends there, and the consumer fails. The call ends like a panic: the `defer` runs,
    // the result is released, and no register holds a value the unwinder does not expect.
    let items: Vec<String> = (0..60).map(|i| i.to_string()).collect();
    let src = format!(
        "fn main() {{\n    defer {{ print(\"d\") }}\n    let xs = [{}]\n    let ys = xs.map(fn(x) => x + 1)\n    print(ys.len())\n}}",
        items.join(", ")
    );
    let (mut m, program, out) = load(&src);
    m.core
        .want_safepoints(Memory, std::num::NonZeroU32::new(120).unwrap());
    m.set_safepoint_failure(Some(Box::new(|due| due.kind == Memory)));
    let mut fiber = VmFiber::new();
    let err = m
        .call(&mut fiber, fn_id(&program, "main"), Vec::new())
        .expect_err("the consumer's failure ends main");
    assert!(
        err.message.contains("safepoint consumer failed"),
        "{}",
        err.message
    );
    assert_eq!(m.leaf_runs, 1, "the map ran natively");
    assert_eq!(
        out.0.borrow().as_slice(),
        b"d\n",
        "the defer ran, `print(ys.len())` did not"
    );
    assert_eq!(err.stack[0].function, "main");
}

/// Every function body of `src` (and the script) compiled with `count_rc` as given: the
/// disassembly of each, and whether it is a leaf.
fn compiled_with_count_rc(src: &str, count_rc: bool) -> Vec<(String, String, bool)> {
    let (program, _) = check_source(src).expect("the program checks");
    let mut env = crate::CompileEnv::for_program(&program);
    env.count_rc = count_rc;
    let mut out = Vec::new();
    for (i, f) in program.fns.iter().enumerate() {
        let id = FnId(i as u32);
        let chunk = crate::compile_body(&f.body, Some(id), &env).expect("compiles");
        out.push((f.name.clone(), chunk.disassemble(), chunk.leaf.is_some()));
    }
    out
}

#[test]
fn count_rc_is_the_only_thing_that_puts_a_count_in_the_code() {
    let src = include_str!("../../../benchmarks/strings.colibri");
    let plain = compiled_with_count_rc(src, false);
    let counting = compiled_with_count_rc(src, true);
    assert!(
        plain.iter().all(|(_, text, _)| !text.contains("Count")),
        "no Count without the mode"
    );
    // The mode adds instructions to `main` and to the prelude's code that has copies or drops.
    let main_of = |all: &[(String, String, bool)]| {
        all.iter()
            .find(|(n, ..)| n == "main")
            .expect("main")
            .1
            .clone()
    };
    assert!(main_of(&counting).contains("Count r"));
    // Dropping every `Count` line from the counting code gives the plain code back, apart from
    // the jump offsets the extra instructions shift: same instructions in the same order.
    let ops = |text: &str, keep_counts: bool| -> Vec<String> {
        text.lines()
            .filter(|l| keep_counts || !l.contains("Count r"))
            .filter(|l| !l.starts_with("unwind"))
            .map(|l| {
                let mut words = l.split_whitespace().skip(1).collect::<Vec<_>>();
                words.retain(|w| *w != "->" && !w.chars().all(|c| c.is_ascii_digit()));
                words.join(" ")
            })
            .collect()
    };
    assert_eq!(
        ops(&main_of(&counting), false),
        ops(&main_of(&plain), false),
        "the counting code is the plain code plus Count instructions"
    );
}

#[test]
fn a_function_of_scalars_stays_a_leaf_under_count_rc() {
    let src = "
fn mix(a: int, b: int) -> int {
    let c = a + b
    if c < 2 { return b }
    return c * a
}
fn main() { print(mix(3, 4)) }
";
    for count_rc in [false, true] {
        let all = compiled_with_count_rc(src, count_rc);
        let (_, text, leaf) = all.iter().find(|(n, ..)| n == "mix").expect("mix");
        assert!(*leaf, "mix is a leaf (count_rc {count_rc})");
        assert!(!text.contains("Count"), "{text}");
    }
}

/// The disassembly of the function `name` in `src`.
fn disassembly_of(src: &str, name: &str) -> String {
    crate::source::compile_source(src)
        .expect("compiles")
        .into_iter()
        .find(|(n, _)| n == name)
        .map(|(_, text)| text)
        .expect("the function exists")
}

const FIELD_MATH: &str = "
struct P { x: float, y: float, vx: float, vy: float, n: int }
impl P {
    fn step(mut self, dt: float) {
        self.x += self.vx * dt
        self.y -= self.vy * dt
    }
    fn scaled(mut self, k: float) -> float {
        let a = self.x * k
        let b = self.x + k
        let c = self.x - k
        let d = self.x / k
        self.n += 1
        return a + b + c + d
    }
    fn pick(mut self, flag: bool, k: float) -> float {
        let v = (if flag { self.x } else { self.y }) * k
        self.n += 1
        return v
    }
    fn local_field(mut self, k: float) -> float {
        let a = self.x
        let b = a * k
        self.n += 1
        return a + b
    }
}
fn cross(mut a: P, b: P, k: float) -> float {
    a.x += b.y * k
    return a.x
}
fn main() {
    let mut p = P { x: 1.0, y: 10.0, vx: 2.0, vy: 3.0, n: 0 }
    let q = p
    p.step(0.5)
    print(\"{p.x} {p.y} {q.x} {q.y}\")
    print(p.scaled(2.0))
    print(\"{p.pick(true, 3.0)} {p.pick(false, 3.0)} {p.n}\")
    let mut r = P { x: 0.0, y: 0.0, vx: 1.0 / 0.0, vy: 0.0 / 0.0, n: 0 }
    r.step(0.0)
    print(\"{r.x} {r.y}\")
    print(p.local_field(4.0))
    print(cross(P { x: 1.0, y: 0.0, vx: 0.0, vy: 0.0, n: 0 }, P { x: 0.0, y: 7.0, vx: 0.0, vy: 0.0, n: 0 }, 3.0))
}
";

#[test]
fn field_reads_and_updates_fuse_into_one_instruction() {
    let step = disassembly_of(FIELD_MATH, "P.step");
    assert!(step.contains("FieldAddMulF r0.0 r0.2 r1"), "{step}");
    assert!(step.contains("FieldSubMulF r0.1 r0.3 r1"), "{step}");
    let scaled = disassembly_of(FIELD_MATH, "P.scaled");
    for op in ["MulFieldF", "AddFieldF", "SubFieldF", "DivFieldF"] {
        assert!(scaled.contains(op), "{op} in {scaled}");
    }
}

#[test]
fn a_field_read_into_a_local_or_into_another_struct_is_not_fused() {
    // `a` is a local that is read again: the read must really write it.
    let local = disassembly_of(FIELD_MATH, "P.local_field");
    assert!(!local.contains("FieldF"), "{local}");
    // The update of `a` reads the field of another struct, `b`: it must not write into `b`.
    let cross = disassembly_of(FIELD_MATH, "cross");
    assert!(!cross.contains("FieldAddMulF"), "{cross}");
}

#[test]
fn fused_field_instructions_keep_the_meaning_of_the_code_they_replace() {
    let out = crate::source::run_source(FIELD_MATH);
    assert_eq!(out.panic, None);
    // `q` shares the struct with `p` when `step` runs: the update copies it, and `q` keeps
    // its values. NaN and infinity pass through as they do unfused (`0 * inf` is NaN).
    assert_eq!(
        out.stdout,
        "2.0 8.5 1.0 10.0\n9.0\n6.0 25.5 3\nnan nan\n10.0\n22.0\n"
    );
}

const RETURNS: &str = "
fn fib(n: int) -> int {
    if n < 2 {
        return n
    }
    return fib(n - 1) + fib(n - 2)
}
fn same(n: int) -> int {
    return n
}
fn other(a: int) -> int {
    let x = a + 1
    let y = a
    return x
}
fn sel(a: int, c: bool) -> int => if c { a + 1 } else { a }
fn pick(a: int, b: int, first: bool) -> int {
    let mut r = b
    if first {
        r = a
    }
    return r
}
fn main() {
    print(fib(12))
    print(same(5))
    print(\"{pick(1, 2, true)} {pick(1, 2, false)}\")
    print(\"{other(20)} {sel(5, true)} {sel(5, false)}\")
}
";

#[test]
fn returning_a_copy_of_a_register_is_one_instruction() {
    let fib = disassembly_of(RETURNS, "fib");
    assert!(fib.contains("ReturnCopy r0"), "{fib}");
    // A copy into a register that something else returns is not a return of the copy.
    let other = disassembly_of(RETURNS, "other");
    assert!(!other.contains("ReturnCopy"), "{other}");
    let out = crate::source::run_source(RETURNS);
    assert_eq!(out.panic, None);
    assert_eq!(out.stdout, "144\n5\n1 2\n21 6 5\n");
}

const UNPACK_DROP: &str = r#"
class Res {
    id: int
}
impl Drop for Res {
    fn drop(self) {
        print("drop res {self.id}")
    }
}
class Node {
    res: Res
    next: Node?
}

fn build(n: int) -> Node? {
    let mut head: Node? = none
    for i in 0..n {
        head = some(Node { res: Res { id: i }, next: head })
    }
    return head
}

fn main() {
    let mut cur = build(3)
    while let some(n) = cur {
        print("visit {n.res.id}")
        cur = n.next
        print("after reassign {n.res.id}")
    }
    print("done")
}
"#;

/// `while let some(n) = cur` binds `n` with one reference of its own (`UnpackMove`), and the body
/// reassigns `cur`: the node dies, and so does the `Drop` field it holds, at the end of the
/// iteration, when `n` goes, and not in the middle of `cur = n.next`.
#[test]
fn a_pattern_binding_keeps_its_own_reference_while_the_scrutinee_is_reassigned() {
    let disassembly = disassembly_of(UNPACK_DROP, "main");
    assert!(disassembly.contains("UnpackMove"), "{disassembly}");
    let out = crate::source::run_source(UNPACK_DROP);
    assert_eq!(out.panic, None);
    assert_eq!(
        out.stdout,
        "visit 2\nafter reassign 2\ndrop res 2\nvisit 1\nafter reassign 1\ndrop res 1\nvisit 0\nafter reassign 0\ndrop res 0\ndone\n"
    );
}

const BINDINGS: &str = r#"
class Node {
    id: int
}
impl Drop for Node {
    fn drop(self) {
        print("drop {self.id}")
    }
}
enum Pair {
    Two(Node, Node),
    One(Node),
}
fn sum(p: Pair) -> int {
    match p {
        Two(a, b) => {
            print("two")
            return a.id + b.id
        }
        One(a) => return a.id
    }
}
fn tuple() -> int {
    let t = (Node { id: 1 }, 10, Node { id: 2 })
    let (x, n, y) = t
    return x.id + n + y.id
}
fn main() {
    print(sum(Pair.Two(Node { id: 3 }, Node { id: 4 })))
    print(sum(Pair.One(Node { id: 5 })))
    print(tuple())
}
"#;

/// A pattern that binds several parts (two objects of a variant, the parts of a tuple) takes
/// each from its own register: `UnpackMove` is made only for an `Unpack` whose `Move` takes its
/// temporary, and every other binding keeps its own instructions.
#[test]
fn patterns_that_bind_several_parts_take_each_from_its_own_register() {
    let out = crate::source::run_source(BINDINGS);
    assert_eq!(out.panic, None);
    assert_eq!(
        out.stdout,
        "two\n7\ndrop 4\ndrop 3\n5\ndrop 5\ndrop 1\ndrop 2\n13\n"
    );
}

#[test]
fn a_fused_update_in_a_loop_never_writes_through_an_alias() {
    // `q` holds the struct the loop starts with. The first `step` copies it (the struct is
    // shared); the later ones run on the copy, in place. `q` must not move, and `r`, taken
    // from `p` in the middle, must keep what `p` had then.
    let src = "
struct P { x: float, y: float, vx: float, vy: float }
impl P {
    fn step(mut self, dt: float) {
        self.x += self.vx * dt
        self.y -= self.vy * dt
    }
}
fn main() {
    let mut p = P { x: 1.0, y: 10.0, vx: 2.0, vy: 3.0 }
    let q = p
    let mut r = q
    for i in 0..4 {
        p.step(0.5)
        if i == 1 {
            r = p
        }
    }
    print(\"{p.x} {p.y} {q.x} {q.y} {r.x} {r.y}\")
}
";
    let out = crate::source::run_source(src);
    assert_eq!(out.panic, None);
    assert_eq!(out.stdout, "5.0 4.0 1.0 10.0 3.0 7.0\n");
}

/// A select that is over leaves no waiter in the channels it lost or ran out of time on: the
/// output of a program cannot show a stale arm (it is skipped when it is offered something), but
/// a worker loop that selects on a `quit` channel would grow its list of receivers without end.
#[test]
fn a_select_that_is_over_leaves_no_waiter_in_any_channel() {
    let src = "
fn pick(a: Channel[int], b: Channel[int], seconds: float) -> int {
    match task.select([a, b], timeout: seconds) {
        some((i, _)) => return i
        none => return -1
    }
}
fn main() {}
";
    let (mut m, program, _out) = load(src);
    let pick = fn_id(&program, "pick");
    let mut fiber = VmFiber::new();
    m.run_module(&mut fiber).expect("the module runs");
    let a = m.core.new_channel(None).unwrap();
    let b = m.core.new_channel(None).unwrap();
    let (ia, ib) = (m.core.chan_of(&a).unwrap(), m.core.chan_of(&b).unwrap());

    // Time runs out: the two arms are taken out.
    let r = m.call(
        &mut fiber,
        pick,
        vec![a.clone(), b.clone(), Value::Float(0.02)],
    );
    assert!(matches!(r, Ok(Value::Int(-1))), "{r:?}");
    assert_eq!(ia.counts(), (0, 0, 0), "the arm on `a` stayed behind");
    assert_eq!(ib.counts(), (0, 0, 0), "the arm on `b` stayed behind");

    // `a` wins, and `b`, which lost, is clean: a thread sends once the select waits on both.
    let sender = {
        let (ia, ib) = (Arc::clone(&ia), Arc::clone(&ib));
        std::thread::spawn(move || {
            while ia.counts().1 == 0 || ib.counts().1 == 0 {
                std::thread::yield_now();
            }
            // An unbounded channel never makes a sender wait.
            let sent = ia.send(Portable::Int(1), &mut || unreachable!());
            assert!(matches!(sent, Sent::Done));
        })
    };
    let r = m.call(&mut fiber, pick, vec![a, b, Value::Float(60.0)]);
    sender.join().unwrap();
    assert!(matches!(r, Ok(Value::Int(0))), "{r:?}");
    assert_eq!(ia.counts(), (0, 0, 0));
    assert_eq!(ib.counts(), (0, 0, 0), "the losing arm stayed behind");
}

/// The back-edge ops (`Loop`, `ForRangeNext`, `ForRangeNextIncl`) of `main` in `src`, with their
/// resolved step count and the op their jump lands on.
fn back_edges_of_main(src: &str) -> Vec<(u8, bool)> {
    let (program, _) = check_source(src).expect("the program checks");
    let env = crate::CompileEnv::for_program(&program);
    let (i, f) = program
        .fns
        .iter()
        .enumerate()
        .find(|(_, f)| f.name == "main")
        .expect("main");
    let chunk = crate::compile_body(&f.body, Some(FnId(i as u32)), &env).expect("compiles");
    let mut out = Vec::new();
    for (pc, cell) in chunk.code.iter().enumerate() {
        let (off, steps) = match cell.get() {
            Op::Loop { off, steps } => (i64::from(off), steps),
            Op::ForRangeNext { off, steps, .. } | Op::ForRangeNextIncl { off, steps, .. } => {
                (i64::from(off), steps)
            }
            _ => continue,
        };
        // The step the edge charges is the one before where it lands, when it charged one.
        let after_step = steps > 1
            && matches!(
                chunk.code[(pc as i64 + off) as usize].get(),
                Op::Step { n } if u64::from(n) + 1 == u64::from(steps)
            );
        out.push((steps, after_step));
    }
    out
}

#[test]
fn back_edges_are_resolved_when_the_code_is_complete() {
    let simple = "fn main() {\n    let mut s = 0\n    for i in 0..10 {\n        s += i\n        s += 1\n    }\n    print(s)\n}\n";
    // One statement run of two statements: the edge's step plus the `Step { n: 2 }`.
    assert_eq!(back_edges_of_main(simple), vec![(3, true)]);
    let empty = "fn main() {\n    for i in 0..10 {\n    }\n}\n";
    assert_eq!(back_edges_of_main(empty), vec![(1, false)]);
    // A run too long for the operand stays unresolved: the dispatch loop looks at the target.
    let long = include_str!("../tests/back_edge_long.colibri");
    assert_eq!(back_edges_of_main(long), vec![(0, false)]);
}

/// The compiled chunk of `main` in `src`.
fn main_chunk(src: &str) -> crate::bytecode::Chunk {
    let (program, _) = check_source(src).expect("the program checks");
    let env = crate::CompileEnv::for_program(&program);
    let (i, f) = program
        .fns
        .iter()
        .enumerate()
        .find(|(_, f)| f.name == "main")
        .expect("main");
    crate::compile_body(&f.body, Some(FnId(i as u32)), &env).expect("compiles")
}

const LOOPY: &str =
    "fn main() {\n    let mut s = 0\n    for i in 0..3 {\n        s += i\n    }\n    print(s)\n}\n";

#[test]
fn a_compiled_chunk_is_verified_and_padded() {
    let chunk = main_chunk(LOOPY);
    assert!(chunk.verified_len as usize == chunk.code.len());
    let tail = &chunk.code[chunk.code.len() - crate::bytecode::PAD..];
    assert!(tail.iter().all(|c| matches!(c.get(), Op::Trap)));
    assert_eq!(
        chunk.spans.len(),
        chunk.code.len(),
        "spans stay parallel to code"
    );
    assert!(
        !chunk.disassemble().contains("Trap"),
        "the padding is not listed"
    );
}

#[test]
fn verify_control_rejects_every_bad_shape() {
    use crate::bytecode::{PAD, UnwindEntry};
    let fresh = || main_chunk(LOOPY);
    let jump_at = |chunk: &crate::bytecode::Chunk| {
        chunk
            .code
            .iter()
            .position(|c| c.get().jump_offset().is_some())
            .expect("the loop has a jump")
    };
    // A jump that lands in the padding (past the first trap), one before the code, one far away.
    for what in ["into the padding", "before the code", "far away"] {
        let mut chunk = fresh();
        let at = jump_at(&chunk);
        let len = chunk.code.len() as i64;
        let target = match what {
            "into the padding" => len - 1,
            "before the code" => -1,
            _ => len + 100,
        };
        chunk.code[at].set(Op::Jmp {
            off: (target - (at as i64 + 1)) as i32,
        });
        assert!(chunk.verify_control().is_err(), "a jump {what}");
    }
    // The first trap is a legal landing place (it raises an error), the real end of the code.
    let mut chunk = fresh();
    let at = jump_at(&chunk);
    let real = (chunk.code.len() - PAD) as i64;
    chunk.code[at].set(Op::Jmp {
        off: (real - (at as i64 + 1)) as i32,
    });
    assert!(chunk.verify_control().is_ok());
    // Missing padding: the last trap replaced, and a chunk with no padding at all.
    let mut chunk = fresh();
    let last = chunk.code.len() - 1;
    chunk.code[last].set(Op::ReturnUnit);
    assert!(
        chunk.verify_control().is_err(),
        "a real instruction at the end"
    );
    let mut chunk = fresh();
    chunk.code = chunk.code[..chunk.code.len() - PAD]
        .iter()
        .map(|c| std::cell::Cell::new(c.get()))
        .collect();
    let old = chunk.code.len() + PAD;
    assert!(chunk.verify_control().is_err(), "no padding");
    // A failed verification takes the proof away: the old length is not a licence any more.
    assert_eq!(chunk.verified_len, 0);
    assert!(crate::unchecked::Running::new(Rc::new(chunk), old - 1).is_none());
    // Landing pads: the pad, and the range, must be inside the real code.
    for entry in [
        UnwindEntry {
            start: 0,
            end: 1,
            pad: 10_000,
        },
        UnwindEntry {
            start: 0,
            end: 10_000,
            pad: 0,
        },
        UnwindEntry {
            start: 2,
            end: 1,
            pad: 0,
        },
    ] {
        let mut chunk = fresh();
        chunk.unwind = Box::new([entry]);
        assert!(chunk.verify_control().is_err(), "{entry:?}");
    }
    let mut chunk = fresh();
    let real = (chunk.code.len() - PAD) as u32;
    chunk.unwind = Box::new([UnwindEntry {
        start: 0,
        end: 1,
        pad: real,
    }]);
    assert!(chunk.verify_control().is_err(), "a pad in the padding");
}

#[test]
fn a_chunk_runs_only_if_it_is_verified_and_the_pc_is_an_instruction() {
    use crate::unchecked::Running;
    let chunk = Rc::new(main_chunk(LOOPY));
    let len = chunk.code.len();
    assert!(Running::new(Rc::clone(&chunk), 0).is_some());
    assert!(
        Running::new(Rc::clone(&chunk), len - 1).is_some(),
        "a trap is an instruction"
    );
    assert!(Running::new(Rc::clone(&chunk), len).is_none());
    assert!(Running::new(Rc::clone(&chunk), usize::MAX).is_none());
    // The chunk of a host call has no code and no proof.
    let mut shim = main_chunk(LOOPY);
    shim.code = Box::new([]);
    shim.spans = Box::new([]);
    shim.verified_len = 0;
    assert!(Running::new(Rc::new(shim), 0).is_none());
    // Code that was never verified, whatever it holds.
    let mut raw = main_chunk(LOOPY);
    raw.verified_len = 0;
    assert!(Running::new(Rc::new(raw), 0).is_none());
}

#[test]
fn verify_control_rejects_a_statement_outside_the_code() {
    use crate::bytecode::{DebugInfo, PAD};
    let mut chunk = main_chunk(LOOPY);
    let real = (chunk.code.len() - PAD) as u32;
    let span = chunk.spans[0];
    let with = |pc: u32| {
        Some(Box::new(DebugInfo {
            stmts: Box::new([(pc, span)]),
            scopes: Box::new([]),
            patches: Default::default(),
        }))
    };
    chunk.debug = with(real - 1);
    assert!(chunk.verify_control().is_ok());
    chunk.debug = with(real);
    assert!(chunk.verify_control().is_err());
    assert_eq!(chunk.verified_len, 0);
}

const CALLER: &str = "class Res { n: int }\nimpl Drop for Res {\n    fn drop(self) {\n        print(\"drop\")\n    }\n}\nfn f() -> int => 1\nfn main() {\n    let r = Res { n: 1 }\n    print(f() + r.n)\n}\n";

/// Runs `main` of `src` with the compiled chunk of `f` edited by `edit` and put in the place of the
/// code the machine would compile for it.
fn call_with_chunk(
    src: &str,
    entry: &str,
    edit: impl FnOnce(&mut crate::bytecode::Chunk),
) -> (
    Result<Value, Box<colibri_core::ctl::PanicInfo>>,
    VmFiber,
    String,
) {
    let (mut m, program, out) = load(src);
    let f = fn_id(&program, "f");
    let mut chunk =
        crate::compile::compile_body(&m.fns[f.0 as usize].body, Some(f), &m.env).expect("compiles");
    edit(&mut chunk);
    assert!(m.fns[f.0 as usize].chunk.set(Rc::new(chunk)).is_ok());
    let mut fiber = VmFiber::new();
    // `main` calls `f`, so the failure has a frame with a landing pad to unwind through.
    let result = m.call(&mut fiber, fn_id(&program, entry), Vec::new());
    (
        result,
        fiber,
        String::from_utf8(out.0.borrow().clone()).expect("utf8"),
    )
}

#[test]
fn code_that_falls_off_its_end_is_an_internal_error_and_the_frames_are_popped() {
    use crate::bytecode::PAD;
    let (result, fiber, text) = call_with_chunk(CALLER, "main", |c| {
        // The last real instruction no longer returns: execution runs into the padding.
        let last = c.code.len() - PAD - 1;
        c.code[last].set(Op::LoadUnit { d: 0 });
    });
    let err = result.expect_err("the trap raises an error");
    assert!(
        err.message.contains("the code ran past its end"),
        "{}",
        err.message
    );
    assert!(fiber.frames.is_empty(), "the frames were popped");
    assert_eq!(text, "drop\n", "main's pad ran: its local was released");
}

/// The unchecked register accesses of the dispatch loop (`unchecked.rs`) are sound because the
/// verifier refused any register at or beyond `nregs`. A debug build checks each access against
/// `nregs` too, so code that got past the verifier (here: edited after it) fails there with a
/// panic and not by reading outside the window. (A release build has no such check, which is why
/// the test is for debug builds.)
#[cfg(debug_assertions)]
#[test]
fn a_register_beyond_the_window_fails_the_check_of_a_debug_build() {
    let caught = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        call_with_chunk(CALLER, "f", |c| {
            let n = c.nregs;
            assert!(c.verify_registers().is_ok());
            c.code[0].set(Op::LoadInt { d: n, i: 1 });
            assert!(c.verify_registers().is_err(), "the verifier sees it");
        })
    }));
    let err = caught.expect_err("the access panics");
    let msg = err
        .downcast_ref::<String>()
        .cloned()
        .or_else(|| err.downcast_ref::<&str>().map(|s| (*s).to_string()))
        .unwrap_or_default();
    assert!(msg.contains("registers"), "{msg}");
}

/// `VmFiber::reset` clears the register file, which the dispatch loop's unchecked accesses rely on
/// staying as long as any frame exists, so it refuses a fiber that still has one.
#[test]
#[should_panic(expected = "a fiber is reset with frames left")]
fn a_fiber_with_a_frame_left_is_not_reset() {
    use crate::fiber::{Frame, FrameKind};
    let mut fiber = VmFiber::new();
    fiber.frames.push(Frame {
        chunk: Rc::new(main_chunk(LOOPY)),
        pc: 0,
        base: 0,
        ret: u32::MAX,
        kind: FrameKind::NativeEntry,
        noted: None,
        temps_mark: 0,
    });
    fiber.reset();
}

#[test]
fn a_fiber_without_frames_is_reset() {
    let mut fiber = VmFiber::new();
    fiber.regs.resize(8, Value::Unit);
    fiber.reset();
    assert!(fiber.regs.is_empty());
}

/// An error whose span is in the prelude is reported as one, not as a panic of
/// `SourceMap::line_col`, which indexes the map's files and has no file for the prelude. A stack
/// budget too small for the checker gives one. Under Miri the default budget did (its stack
/// addresses are not a stack), so every test that compiles a program failed there with that
/// panic; `check_source` now lifts the budget under Miri.
#[test]
fn an_error_in_the_prelude_is_reported_and_not_a_panic() {
    let Err(errors) = crate::source::check_source_with_stack_budget("fn main() {}\n", 0) else {
        panic!("no budget for the checker, and the program checked");
    };
    assert!(errors.contains("in the prelude: "), "{errors}");
}

#[test]
fn a_frame_that_may_not_be_run_is_an_internal_error_and_the_frames_are_popped() {
    let (result, fiber, text) = call_with_chunk(CALLER, "main", |c| {
        // Like the chunk of a host call's shim: no proof that the code may be fetched unchecked.
        c.verified_len = 0;
    });
    let err = result.expect_err("a frame that cannot be run");
    assert!(
        err.message.contains("a frame that cannot be run"),
        "{}",
        err.message
    );
    assert!(fiber.frames.is_empty(), "the frames were popped");
    assert_eq!(text, "drop\n", "main's pad ran: its local was released");
}

#[test]
fn an_entry_frame_that_may_not_be_run_is_an_internal_error() {
    let (result, fiber, _) = call_with_chunk(CALLER, "f", |c| c.verified_len = 0);
    let err = result.expect_err("a frame that cannot be run");
    assert!(
        err.message.contains("a frame that cannot be run"),
        "{}",
        err.message
    );
    assert!(fiber.frames.is_empty());
}

/// A coroutine suspended in `f`, called from `g`, which holds a `Drop` local. The suspended top
/// frame is corrupted, so resuming it meets an unrunnable frame at the start of `exec`: an
/// internal error that unwinds through `g`'s landing pad (the local's hook runs).
#[test]
fn a_suspended_coroutine_with_a_frame_that_cannot_be_run_unwinds_through_its_callers() {
    let src = "class Res { n: int }\nimpl Drop for Res {\n    fn drop(self) {\n        print(\"drop\")\n    }\n}\nfn f() {\n    wait(1.0)\n    print(\"after\")\n}\nfn g() {\n    let r = Res { n: 1 }\n    f()\n    print(r.n)\n}\nfn starter() {\n    let _c = go g()\n}\n";
    let (mut m, program, out) = load(src);
    let mut fiber = VmFiber::new();
    m.call(&mut fiber, fn_id(&program, "starter"), Vec::new())
        .expect("the coroutine starts");
    assert_eq!(m.coroutine_slots_live(), 1);
    let mut suspended = m.fibers.take(0).expect("the coroutine is in slot 0");
    assert_eq!(suspended.frames.len(), 2, "g and f");
    suspended.frames.last_mut().expect("f").pc = u32::MAX;
    m.fibers.put_back(0, suspended);
    let result = m.tick(2.0);
    let text = String::from_utf8(out.0.borrow().clone()).expect("utf8");
    assert_eq!(
        text, "drop\n",
        "g's pad ran: its local was released; `f` did not go on"
    );
    let err = result.expect_err("the internal error ends the coroutine");
    assert!(
        err.message.contains("a frame that cannot be run"),
        "{}",
        err.message
    );
}

const GLOBAL_BUMP: &str = "struct P { x: int }
impl P { fn bump(mut self) { {BODY} } }
let mut g = P { x: 1 }
fn run() -> int {
    g.bump()
    return g.x
}
fn main() {}
";

/// `run` takes `g` out of its slot for `bump` because the `bump` it was compiled against cannot
/// look at `g`. A frame that keeps `run`'s chunk across a patch must not take it for a new `bump`
/// that can: the decision is made for the bodies of one load.
#[test]
fn a_chunk_kept_across_a_patch_does_not_take_a_global_for_a_new_callee() {
    let (mut m, program, _out) = load(&GLOBAL_BUMP.replace("{BODY}", "self.x += 1"));
    let mut fiber = VmFiber::new();
    m.run_module_inits(&mut fiber).expect("inits");
    let run = fn_id(&program, "run");
    let r = m.call(&mut fiber, run, vec![]).expect("runs");
    assert!(matches!(r, Value::Int(2)), "{r:?}");
    let old = m.chunk_of(run).expect("exists").expect("compiles");
    assert!(
        old.disassemble().contains("PlaceTake"),
        "{}",
        old.disassemble()
    );

    let (patched, _) =
        check_source(&GLOBAL_BUMP.replace("{BODY}", "self.x += g.x * 10")).expect("checks");
    m.patch(&patched).expect("same declarations");
    let fresh = m.chunk_of(run).expect("exists").expect("compiles");
    assert!(!fresh.disassemble().contains("PlaceTake"));
    // The old chunk, as a frame that was running across the patch would go on with it.
    let again = m.enter(&mut fiber, Rc::clone(&old), vec![]).0;
    assert!(matches!(again, Ok(Value::Int(22))), "{again:?}");
}

/// The largest function the checker lets through still fits the bytecode VM's registers: the
/// bound in the checker (`MAX_REGISTERS`) is below what the compiler can number.
#[test]
fn the_largest_function_the_checker_accepts_compiles() {
    use colibri_check::types::MAX_REGISTERS;
    let many_locals = (0..MAX_REGISTERS).fold(String::from("fn main() {\n"), |s, i| {
        s + &format!("    let a{i} = {i}\n")
    }) + &format!("    print(a0 + a{})\n}}\n", MAX_REGISTERS - 1);
    crate::source::compile_source(&many_locals).expect("the most variables compile");
    let items = (0..MAX_REGISTERS)
        .map(|i| i.to_string())
        .collect::<Vec<_>>()
        .join(",");
    let long_list = format!("fn main() {{\n    let x = [{items}]\n    print(x.len())\n}}\n");
    crate::source::compile_source(&long_list).expect("a list of the most elements compiles");
    let holes = (0..MAX_REGISTERS)
        .map(|i| format!("{{{i}}}"))
        .collect::<String>();
    let long_string = format!("fn main() {{\n    print(\"{holes}\".len())\n}}\n");
    crate::source::compile_source(&long_string).expect("a string of the most parts compiles");
}

/// Each bound of the checker is met alone by the programs below, and together they need more
/// registers than a frame has: the checker cannot see that (the temporaries of the expressions
/// count too), so the VM reports it, when the function is called, as a plain panic that names the
/// function and not as an internal error.
#[test]
fn a_function_that_needs_too_many_registers_panics_plainly() {
    let locals = |n: usize| {
        (0..n)
            .map(|i| format!("    let a{i} = {i}\n"))
            .collect::<String>()
    };
    let cases = [
        // Variables and a list literal that each fit.
        {
            let items = (0..10_000)
                .map(|i| i.to_string())
                .collect::<Vec<_>>()
                .join(",");
            format!(
                "fn big() -> int {{\n{}    let x = [{items}]\n    return a0 + x.len()\n}}\nfn main() {{\n    print(big())\n}}\n",
                locals(59_000)
            )
        },
        // A list whose every element needs a temporary of its own.
        {
            let items = (0..59_000)
                .map(|i| format!("[{i}][0]"))
                .collect::<Vec<_>>()
                .join(",");
            format!(
                "fn big() -> int {{\n    let x = [{items}]\n    return x.len()\n}}\nfn main() {{\n    print(big())\n}}\n"
            )
        },
        // Variables and the parts of a string.
        {
            let holes = (0..6_000)
                .map(|i| format!("{{a{}}}", i % 100))
                .collect::<String>();
            format!(
                "fn big() -> int {{\n{}    let s = \"{holes}\"\n    return s.len()\n}}\nfn main() {{\n    print(big())\n}}\n",
                locals(59_999)
            )
        },
    ];
    for (n, src) in cases.iter().enumerate() {
        let out = crate::source::run_source(src);
        let panic = out
            .panic
            .unwrap_or_else(|| panic!("case {n} ran: {}", out.stdout));
        assert_eq!(
            panic, "`big` needs more than 65,535 registers; split it into smaller functions",
            "case {n}"
        );
    }
}

/// A list literal whose every element needs a temporary of its own: each bound of the checker is
/// met, the function needs more registers than a frame has.
fn list_that_needs_too_many_registers() -> String {
    let items = (0..59_000)
        .map(|i| format!("[{i}][0]"))
        .collect::<Vec<_>>()
        .join(",");
    format!("[{items}]")
}

/// The function that cannot be compiled is reached by a closure, by `go`, by a module-level
/// initialiser and by a call from Rust: each says what the program did, plainly, as a panic that
/// names the body, and not that the VM failed.
#[test]
fn a_body_that_needs_too_many_registers_panics_plainly_on_every_way_in() {
    let list = list_that_needs_too_many_registers();
    let cases = [
        (
            "a closure",
            format!(
                "fn main() {{\n    let f = fn() -> int {{\n        let x = {list}\n        return x.len()\n    }}\n    print(f())\n}}\n"
            ),
        ),
        (
            "a coroutine",
            format!(
                "fn big() -> int {{\n    let x = {list}\n    return x.len()\n}}\nfn main() {{\n    let t = go big()\n    print(t.join())\n}}\n"
            ),
        ),
        (
            "a module-level value",
            format!("let g = {list}\nfn main() {{\n    print(g.len())\n}}\n"),
        ),
    ];
    for (what, src) in &cases {
        let out = crate::source::run_source(src);
        let panic = out
            .panic
            .unwrap_or_else(|| panic!("{what} ran: {}", out.stdout));
        assert!(
            panic.contains("needs more than 65,535 registers; split it into smaller functions"),
            "{what}: {panic}"
        );
        assert!(!panic.contains("internal error"), "{what}: {panic}");
        assert!(!panic.contains("cannot compile"), "{what}: {panic}");
    }
}

/// A body that has more call sites than a chunk can number is reported like one that needs too
/// many registers.
#[test]
fn a_function_with_too_many_call_sites_panics_plainly() {
    let calls = "    s += f()\n".repeat(66_000);
    let src = format!(
        "fn f() -> int {{\n    return 1\n}}\nfn main() {{\n    let mut s = 0\n{calls}    print(s)\n}}\n"
    );
    let out = crate::source::run_source(&src);
    let panic = out
        .panic
        .unwrap_or_else(|| panic!("it ran: {}", out.stdout));
    assert_eq!(
        panic,
        "`main` has more than 65,535 call sites; split it into smaller functions"
    );
}

/// A program limit is not a reason for `compile_all` to panic in Rust: the load goes on and the
/// run that needs the body reports it, as it does without `compile_all`.
#[test]
fn compile_all_leaves_a_program_limit_to_the_run() {
    let program = program_with_an_uncompilable_function();
    let mut m = Machine::new(Box::new(Out::default()), 100);
    m.set_compile_all(true);
    m.load(&program);
    let mut fiber = VmFiber::new();
    let err = m
        .call(&mut fiber, fn_id(&program, "main"), vec![])
        .expect_err("`big` cannot be compiled");
    let text = format!("{err:?}");
    assert!(
        text.contains("`big` needs more than 65,535 registers"),
        "{text}"
    );
    assert!(!text.contains("internal error"), "{text}");
}

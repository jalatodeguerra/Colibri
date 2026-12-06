//! A Rust-side driver for the helpers of native code (`helpers.rs`), for Miri.
//!
//! Miri cannot run machine code, so "native code" here is Rust: `extern "C"` functions with the
//! signature of a compiled chunk that call the helpers in the order compiled code does, over real
//! frames of a real machine. What Miri checks is what the helpers do with the pointers they are
//! given: that the context is re-derived from the raw pointers at every call, that the register
//! file is re-read after a frame push has moved it (`regs.resize`), that a boxed value is
//! duplicated, moved or left alone as the helper says, and that a Rust panic is parked in the
//! context and raised again only after the native frames are gone. The same tests run without
//! Miri as ordinary unit tests.
//!
//! Loading a program costs Miri minutes (the checker and the prelude), so every scenario runs in one
//! test, over one machine; each scenario leaves the machine as it found it.
//!
//! CI: the `miri` job runs `cargo miri test -p colibri-vm --features native --lib native::driver`.

use std::cell::Cell;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::rc::Rc;

use colibri_check::hir::{FnId, Program};
use colibri_core::value::Value;

use super::helpers::{
    rt_call, rt_check_hooks, rt_drop, rt_entry, rt_load, rt_pop_fast, rt_push, rt_return,
    rt_return_mem, rt_settle,
};
use super::{
    CALL_RERUN, CALL_RETURNED, CALL_RETURNED_SCALAR, CallDesc, EXIT, Enter, EntryDesc, ExitDesc,
    FAST_ENTRY, FastInfo, Kind, NativeCode, NativeCtx, NativeFn, RETURNED, activate, fast_sig,
    start_pc,
};
use crate::bytecode::Chunk;
use crate::fiber::{FrameKind, VmFiber};
use crate::machine::Machine;
use crate::source::check_source_with_stack_budget;

const SRC: &str = "fn add(a: int, b: int) -> int => a + b
fn main() { print(add(3, 4)) }
";

fn machine() -> (Machine, Program) {
    // Under Miri a local's address is not a place on a stack, so every comparison of stack
    // positions (the checker's budget, the machine's) is lifted.
    let (program, _) =
        check_source_with_stack_budget(SRC, usize::MAX / 4).expect("the program checks");
    let mut m = Machine::new(Box::new(std::io::sink()), 1000);
    m.set_native_stack_budget(usize::MAX / 4);
    m.load(&program);
    (m, program)
}

fn chunk(m: &Machine, p: &Program, name: &str) -> Rc<Chunk> {
    let id: FnId = p.fn_by_name(name).expect("the function exists");
    m.chunk_of(id).expect("a function").expect("a chunk")
}

/// Code whose machine function is Rust, with one entry at `pc`.
fn code(func: NativeFn, pc: u32, exits: Vec<ExitDesc>) -> Rc<NativeCode> {
    let mut all = vec![ExitDesc {
        pc: u32::MAX,
        deopt: false,
        flush: Box::new([]),
    }];
    all.extend(exits);
    Rc::new(NativeCode {
        func,
        entries: vec![Box::new(EntryDesc {
            pc,
            preload: Box::new([]),
            deopts: Cell::new(0),
        })],
        exits: all,
        fast: None,
        _calls: Vec::new(),
        _flushes: Vec::new(),
        refused: Default::default(),
        snapshots: Vec::new(),
        _jit: None,
    })
}

/// A fiber with one entry frame of `chunk` (what `Machine::call` makes), the register file as
/// small as it can be so that the next frame push moves it.
fn fiber_for(m: &mut Machine, chunk: &Rc<Chunk>) -> VmFiber {
    let mut fiber = VmFiber::new();
    fiber.stack_base = colibri_core::stack_position();
    Machine::push_frame(&mut fiber, Rc::clone(chunk), 0, 0, start_pc(chunk));
    fiber.frames.last_mut().unwrap().kind = FrameKind::NativeEntry;
    fiber.regs.shrink_to_fit();
    // The budget of an outermost entry, as `call` would begin it.
    let _ = m.core.begin_entry();
    fiber
}

thread_local! {
    /// What `fake_main` calls: the function, its window base and the result register.
    static PLAN: Cell<(u32, u16, u16)> = const { Cell::new((0, 0, 0)) };
}

/// `add`, compiled: loads its parameters at entry, adds, returns.
extern "C" fn fake_add(ctx: *mut NativeCtx, _entry: u32, _a: i64, _b: i64, _c: i64) -> u32 {
    let desc = EntryDesc {
        pc: 1,
        preload: Box::new([(0, Kind::Int), (1, Kind::Int)]),
        deopts: Cell::new(0),
    };
    // SAFETY: `ctx` is the context `run_native` made; it is used through the raw pointer only.
    unsafe {
        if rt_entry(ctx, &raw const desc) == 0 {
            return EXIT;
        }
        let sum = (*ctx).get(0).wrapping_add((*ctx).get(1));
        rt_return(ctx, Kind::Int as u32, sum)
    }
}

/// `main`, compiled: calls `add(3, 4)` through `rt_call`, loads the result from the register
/// file (which the callee's frame push moved), and returns it.
extern "C" fn fake_main(ctx: *mut NativeCtx, _entry: u32, _a: i64, _b: i64, _c: i64) -> u32 {
    let (f, base, d) = PLAN.get();
    let desc = CallDesc {
        pc: 0,
        f,
        d,
        base,
        ret_kind: 0,
        flush: Box::new([(base, Kind::Int), (base + 1, Kind::Int)]),
        cache: Default::default(),
        sig: 0,
    };
    // SAFETY: as in `fake_add`.
    unsafe {
        (*ctx).put(0, 3);
        (*ctx).put(1, 4);
        let st = rt_call(ctx, &raw const desc);
        assert_eq!(st, CALL_RETURNED);
        assert_eq!(rt_load(ctx, u32::from(d), Kind::Int as u32), 1);
        let v = (*ctx).get(0);
        rt_return(ctx, Kind::Int as u32, v)
    }
}

fn a_call_through_the_helpers_survives_the_register_file_moving(m: &mut Machine, p: &Program) {
    let (main, add) = (chunk(m, p, "main"), chunk(m, p, "add"));
    *add.native.code.borrow_mut() = Some(code(fake_add, start_pc(&add), Vec::new()));
    let callee = p.fn_by_name("add").unwrap();
    // The arguments sit at the top of main's window, so the callee's window runs past it and the
    // push grows (moves) the register file.
    PLAN.set((callee.0, main.nregs - 2, 0));
    let mut fiber = fiber_for(m, &main);
    let entries = m.native.stats.entries;
    let c = code(fake_main, 0, Vec::new());
    match m.run_native(&mut fiber, &c, 0) {
        Enter::Done(Value::Int(7)) => {}
        other => panic!("not the result: {:?}", matches!(other, Enter::Done(_))),
    }
    assert!(fiber.frames.is_empty());
    assert!(fiber.regs.len() > usize::from(main.nregs));
    assert_eq!(m.native.stats.entries, entries + 1);
    *add.native.code.borrow_mut() = None;
}

fn a_scalar_call_returns_payload_directly_and_falls_back_on_mismatch(m: &mut Machine, p: &Program) {
    extern "C" fn fake_main_scalar(
        ctx: *mut NativeCtx,
        _entry: u32,
        _a: i64,
        _b: i64,
        _c: i64,
    ) -> u32 {
        let (f, base, d) = PLAN.get();
        let desc = CallDesc {
            pc: 0,
            f,
            d,
            base,
            ret_kind: Kind::Int as u8,
            flush: Box::new([(base, Kind::Int), (base + 1, Kind::Int)]),
            cache: Default::default(),
            sig: 0,
        };
        // SAFETY: as in `fake_add`.
        unsafe {
            (*ctx).put(0, 10);
            (*ctx).put(1, 20);
            let st = rt_call(ctx, &raw const desc);
            assert_eq!(st, CALL_RETURNED_SCALAR);
            let v = (*ctx).get(0);
            rt_return(ctx, Kind::Int as u32, v)
        }
    }
    extern "C" fn fake_main_mismatch(
        ctx: *mut NativeCtx,
        _entry: u32,
        _a: i64,
        _b: i64,
        _c: i64,
    ) -> u32 {
        let (f, base, d) = PLAN.get();
        let desc = CallDesc {
            pc: 0,
            f,
            d,
            base,
            ret_kind: Kind::Float as u8,
            flush: Box::new([(base, Kind::Int), (base + 1, Kind::Int)]),
            cache: Default::default(),
            sig: 0,
        };
        // SAFETY: as in `fake_add`.
        unsafe {
            (*ctx).put(0, 10);
            (*ctx).put(1, 20);
            let st = rt_call(ctx, &raw const desc);
            assert_eq!(st, CALL_RETURNED);
            assert_eq!(rt_load(ctx, u32::from(d), Kind::Int as u32), 1);
            let v = (*ctx).get(0);
            rt_return(ctx, Kind::Int as u32, v)
        }
    }
    let (main, add) = (chunk(m, p, "main"), chunk(m, p, "add"));
    *add.native.code.borrow_mut() = Some(code(fake_add, start_pc(&add), Vec::new()));
    let callee = p.fn_by_name("add").unwrap();
    PLAN.set((callee.0, main.nregs - 2, 0));
    for func in [fake_main_scalar as NativeFn, fake_main_mismatch] {
        let mut fiber = fiber_for(m, &main);
        let c = code(func, 0, Vec::new());
        match m.run_native(&mut fiber, &c, 0) {
            Enter::Done(Value::Int(30)) => {}
            other => panic!("unexpected result: {:?}", matches!(other, Enter::Done(_))),
        }
        assert!(fiber.frames.is_empty());
    }
    *add.native.code.borrow_mut() = None;
}

/// `rt_call` that is refused (no code, no budget, no depth) has done nothing but write the
/// arguments: no frame, no charge.
fn a_refused_call_charges_nothing_and_pushes_nothing(m: &mut Machine, p: &Program) {
    let (main, add) = (chunk(m, p, "main"), chunk(m, p, "add"));
    let callee = p.fn_by_name("add").unwrap();
    let mut fiber = fiber_for(m, &main);
    let base = main.nregs - 2;
    let desc = CallDesc {
        pc: 0,
        f: callee.0,
        d: 0,
        base,
        ret_kind: 0,
        flush: Box::new([(base, Kind::Int), (base + 1, Kind::Int)]),
        cache: Default::default(),
        sig: 0,
    };
    let mut ctx = NativeCtx::new(m, &mut fiber);
    ctx.put(0, 3);
    ctx.put(1, 4);
    // SAFETY: `ctx` is live and used through this pointer only while the helper runs.
    let ctx_ptr = &raw mut ctx;
    let budget = unsafe { (*ctx_ptr).left };
    let depth = unsafe { (*(*ctx_ptr).machine).max_depth };
    // No native code for the callee.
    assert_eq!(unsafe { rt_call(ctx_ptr, &raw const desc) }, CALL_RERUN);
    // With code, but a budget that cannot pay the call.
    *add.native.code.borrow_mut() = Some(code(fake_add, start_pc(&add), Vec::new()));
    unsafe { (*ctx_ptr).left = 0 };
    assert_eq!(unsafe { rt_call(ctx_ptr, &raw const desc) }, CALL_RERUN);
    assert_eq!(
        unsafe { (*ctx_ptr).left },
        0,
        "a refused call charges nothing"
    );
    // With the budget, but a depth limit that is reached.
    unsafe { (*ctx_ptr).left = budget };
    unsafe { (*(*ctx_ptr).machine).max_depth = 1 };
    assert_eq!(unsafe { rt_call(ctx_ptr, &raw const desc) }, CALL_RERUN);
    assert_eq!(
        unsafe { (*ctx_ptr).left },
        budget,
        "nor does a refused depth"
    );
    unsafe { (*(*ctx_ptr).machine).max_depth = depth };
    drop(ctx);
    *add.native.code.borrow_mut() = None;
    assert_eq!(fiber.frames.len(), 1);
    // The arguments were written into the window the callee would have had.
    assert!(matches!(fiber.regs[usize::from(base)], Value::Int(3)));
    assert!(matches!(fiber.regs[usize::from(base) + 1], Value::Int(4)));
}

/// The tag tests: `rt_entry` and `rt_load` take only the kind they were compiled for and change
/// nothing when it is another; `rt_drop` clears a scalar and leaves a boxed value to the
/// interpreter.
fn the_helpers_test_tags_and_never_touch_a_boxed_value(m: &mut Machine, p: &Program) {
    let main = chunk(m, p, "main");
    let mut fiber = fiber_for(m, &main);
    fiber.regs[0] = Value::Float(1.5);
    fiber.regs[1] = Value::str("boxed");
    fiber.regs[2] = Value::Int(9);
    let mut ctx = NativeCtx::new(m, &mut fiber);
    let ctx_ptr = &raw mut ctx;
    let entry = |preload: Vec<(u16, Kind)>| EntryDesc {
        pc: 0,
        preload: preload.into_boxed_slice(),
        deopts: Cell::new(0),
    };
    let (both, mismatch, boxed) = (
        entry(vec![(0, Kind::Float), (2, Kind::Int)]),
        entry(vec![(2, Kind::Int), (0, Kind::Int)]),
        entry(vec![(1, Kind::Int)]),
    );
    // SAFETY (all of this block): `ctx` is live, and used through `ctx_ptr` only.
    unsafe {
        assert_eq!(rt_entry(ctx_ptr, &raw const both), 1);
        assert_eq!(f64::from_bits((*ctx_ptr).get(0) as u64), 1.5);
        assert_eq!((*ctx_ptr).get(1), 9);
        // One register of another kind: nothing is loaded as far as the caller can tell.
        assert_eq!(rt_entry(ctx_ptr, &raw const mismatch), 0);
        assert_eq!(rt_entry(ctx_ptr, &raw const boxed), 0);
        assert_eq!(rt_load(ctx_ptr, 1, Kind::Int as u32), 0);
        assert_eq!(rt_load(ctx_ptr, 2, Kind::Float as u32), 0);
        assert_eq!(rt_load(ctx_ptr, 2, Kind::Int as u32), 1);
        assert_eq!((*ctx_ptr).get(0), 9);
        assert_eq!(rt_load(ctx_ptr, 2, 99), 0, "a kind that does not exist");
        // A drop: scalars become `()`, the boxed value stays.
        assert_eq!(rt_drop(ctx_ptr, 2), 1);
        assert_eq!(rt_drop(ctx_ptr, 1), 0);
        // No hook panics are pending: the statement-end check is free.
        assert_eq!(rt_check_hooks(ctx_ptr), 0);
    }
    drop(ctx);
    assert!(matches!(fiber.regs[2], Value::Unit));
    assert!(matches!(&fiber.regs[1], Value::Str(s) if &**s == "boxed"));
}

extern "C" fn fake_return_mem_copy(
    ctx: *mut NativeCtx,
    _entry: u32,
    _a: i64,
    _b: i64,
    _c: i64,
) -> u32 {
    // SAFETY: as in `fake_add`.
    unsafe { rt_return_mem(ctx, 1, 1) }
}

/// `ReturnCopy` of a boxed register hands the entry a second owner and leaves the frame's.
fn a_return_of_a_boxed_register_copies_or_moves_it(m: &mut Machine, p: &Program) {
    extern "C" fn copy(ctx: *mut NativeCtx, e: u32, a: i64, b: i64, c: i64) -> u32 {
        fake_return_mem_copy(ctx, e, a, b, c)
    }
    extern "C" fn take(ctx: *mut NativeCtx, _e: u32, _a: i64, _b: i64, _c: i64) -> u32 {
        // SAFETY: as in `fake_add`.
        unsafe { rt_return_mem(ctx, 1, 0) }
    }
    for (func, keeps) in [(copy as NativeFn, true), (take, false)] {
        // `ReturnCopy` is for a parameter, which the caller owns: `add`'s frame has two.
        let add = chunk(m, p, "add");
        let mut fiber = fiber_for(m, &add);
        fiber.regs[1] = Value::str("kept");
        let c = code(func, 0, Vec::new());
        let Enter::Done(Value::Str(s)) = m.run_native(&mut fiber, &c, 0) else {
            panic!("the string was not returned");
        };
        assert_eq!(&*s, "kept");
        assert_eq!(Rc::strong_count(&s), if keeps { 2 } else { 1 });
        // A copy leaves the caller's value where it was; a move takes it.
        assert_eq!(matches!(fiber.regs.get(1), Some(Value::Str(_))), keeps);
        fiber.regs[1] = Value::Unit;
    }
}

/// A helper that fails by panicking parks the panic; whoever entered native code raises it once
/// the native frame is gone, whatever status the code returned.
fn a_panic_in_a_helper_is_parked_and_raised_by_the_entry(m: &mut Machine, p: &Program) {
    extern "C" fn bad(ctx: *mut NativeCtx, _entry: u32, _a: i64, _b: i64, _c: i64) -> u32 {
        // SAFETY: as in `fake_add`. The register does not exist: the helper's index panics.
        let ok = unsafe { rt_load(ctx, 1_000_000, Kind::Int as u32) };
        assert_eq!(ok, 0);
        // SAFETY: as above.
        assert!(unsafe { (*ctx).panic.is_some() });
        EXIT
    }
    let main = chunk(m, p, "main");
    let mut fiber = fiber_for(m, &main);
    let c = code(bad, 0, Vec::new());
    let raised = catch_unwind(AssertUnwindSafe(|| {
        let _ = m.run_native(&mut fiber, &c, 0);
    }));
    assert!(raised.is_err(), "the parked panic must be raised again");
    assert_eq!(fiber.frames.len(), 1, "and the frame is as it was");
}

/// An exit writes the registers native code held into the frame that was running, sets its pc,
/// and counts a deopt on the entry.
fn an_exit_writes_back_registers_and_the_pc(m: &mut Machine, p: &Program) {
    extern "C" fn leave(ctx: *mut NativeCtx, _entry: u32, _a: i64, _b: i64, _c: i64) -> u32 {
        // SAFETY: as in `fake_add`: the exit table of the code has an exit 1 with two registers.
        unsafe {
            (*ctx).put(0, 42);
            (*ctx).put(1, 1.25f64.to_bits() as i64);
            (*ctx).exit_idx = 1;
        }
        EXIT
    }
    let main = chunk(m, p, "main");
    let mut fiber = fiber_for(m, &main);
    let exit = ExitDesc {
        pc: 1,
        deopt: true,
        flush: Box::new([(0, Kind::Int), (1, Kind::Float)]),
    };
    let (exits, deopts) = (m.native.stats.exits, m.native.stats.deopts);
    let c = code(leave, 0, vec![exit]);
    assert!(matches!(m.run_native(&mut fiber, &c, 0), Enter::Resume));
    assert!(matches!(fiber.regs[0], Value::Int(42)));
    assert!(matches!(fiber.regs[1], Value::Float(x) if x == 1.25));
    assert_eq!(fiber.frames[0].pc, 1);
    assert_eq!(
        (m.native.stats.exits - exits, m.native.stats.deopts - deopts),
        (1, 1)
    );
    assert_eq!(c.entries[0].deopts.get(), 1);
    // `activate` leaves a returned frame alone.
    let _ = (
        activate as fn(&mut NativeCtx, &NativeCode, u32) -> u32,
        RETURNED,
    );
}

/// `code` with a scalar entry for two integers and an integer result.
fn fast_code(func: NativeFn, pc: u32, exits: Vec<ExitDesc>) -> Rc<NativeCode> {
    let c = code(func, pc, exits);
    let mut c = Rc::try_unwrap(c).unwrap_or_else(|_| unreachable!("a new Rc"));
    c.fast = Some(FastInfo {
        sig: fast_sig(&[Kind::Int, Kind::Int], Kind::Int),
        params: vec![Kind::Int, Kind::Int],
        deopts: Cell::new(0),
    });
    Rc::new(c)
}

/// The call of `add` that compiled code makes through the table: the call site, with the
/// signature it expects.
fn fast_desc(f: FnId, base: u16, d: u16) -> CallDesc {
    CallDesc {
        pc: 0,
        f: f.0,
        d,
        base,
        ret_kind: 0,
        flush: Box::new([(base, Kind::Int), (base + 1, Kind::Int)]),
        cache: Default::default(),
        sig: fast_sig(&[Kind::Int, Kind::Int], Kind::Int),
    }
}

/// Makes the call a compiled caller makes: `rt_push` gives the callee's machine function, which
/// is called with the arguments in registers.
///
/// # Safety
/// `ctx` is live and used through this pointer only.
unsafe fn call_fast(ctx: *mut NativeCtx, desc: &CallDesc, a: i64, b: i64) -> u32 {
    // SAFETY: `ctx` is live (the caller's contract).
    let fp = unsafe { rt_push(ctx, desc) };
    assert!(fp > 1, "the call was refused: {fp}");
    // SAFETY: `fp` is the address of an `extern "C"` function of the `NativeFn` type, which
    // `fast_fill` took from the callee's code.
    let f: NativeFn = unsafe { std::mem::transmute(std::ptr::with_exposed_provenance::<()>(fp)) };
    f(ctx, FAST_ENTRY, a, b, 0)
}

extern "C" fn fake_add_fast(ctx: *mut NativeCtx, entry: u32, a: i64, b: i64, _c: i64) -> u32 {
    assert_eq!(entry, FAST_ENTRY);
    // SAFETY: as in `fake_add`.
    unsafe {
        (*ctx).put(0, a.wrapping_add(b));
        rt_pop_fast(ctx)
    }
}

extern "C" fn fake_main_fast(ctx: *mut NativeCtx, _entry: u32, _a: i64, _b: i64, _c: i64) -> u32 {
    let (f, base, d) = PLAN.get();
    let desc = fast_desc(FnId(f), base, d);
    // SAFETY: as in `fake_add`.
    unsafe {
        assert_eq!(call_fast(ctx, &desc, 3, 4), RETURNED);
        // A second call through the same site is made from the copy the site kept.
        assert_eq!(call_fast(ctx, &desc, 30, 40), RETURNED);
        assert_eq!((*ctx).get(0), 70);
        assert_eq!((*ctx).fast_calls, 2);
        rt_return(ctx, Kind::Int as u32, 70)
    }
}

/// A call through the table pushes the callee's frame, the callee pops it and leaves the result in
/// the first scratch slot; the register file may move in between (the first push grows it).
fn a_call_through_the_table_pushes_and_pops_the_callee_frame(m: &mut Machine, p: &Program) {
    let (main, add) = (chunk(m, p, "main"), chunk(m, p, "add"));
    *add.native.code.borrow_mut() = Some(fast_code(fake_add_fast, start_pc(&add), Vec::new()));
    let callee = p.fn_by_name("add").unwrap();
    PLAN.set((callee.0, main.nregs - 2, 0));
    let mut fiber = fiber_for(m, &main);
    let c = code(fake_main_fast, 0, Vec::new());
    match m.run_native(&mut fiber, &c, 0) {
        Enter::Done(Value::Int(70)) => {}
        other => panic!("not the result: {:?}", matches!(other, Enter::Done(_))),
    }
    assert!(fiber.frames.is_empty());
    assert_eq!(m.native.stats.fast_calls, 2);
    m.native.stats.fast_calls = 0;
    *add.native.code.borrow_mut() = None;
    m.native.forget_fast();
}

thread_local! {
    /// How many frames deep `fake_add_nested` is.
    static NESTING: Cell<u32> = const { Cell::new(0) };
}

/// The second `add` of a chain: calls a third through the table, which exits; settles it; then
/// exits itself, after its call.
extern "C" fn fake_add_nested(ctx: *mut NativeCtx, entry: u32, _a: i64, _b: i64, _c: i64) -> u32 {
    assert_eq!(entry, FAST_ENTRY);
    // SAFETY: as in `fake_add`.
    unsafe {
        if NESTING.get() != 0 {
            // The leaf: leaves through exit 1.
            (*ctx).put(0, 42);
            (*ctx).exit_idx = 1;
            (*ctx).exit_after_call = 0;
            return EXIT;
        }
        NESTING.set(1);
        let callee = FnId(PLAN.get().0);
        let desc = fast_desc(callee, 1, 0);
        let st = call_fast(ctx, &desc, 1, 2);
        assert_eq!(st, EXIT);
        rt_settle(ctx);
        (*ctx).put(0, 55);
        (*ctx).exit_idx = 2;
        (*ctx).exit_after_call = 1;
        EXIT
    }
}

extern "C" fn fake_main_nested(ctx: *mut NativeCtx, _entry: u32, _a: i64, _b: i64, _c: i64) -> u32 {
    let (f, base, d) = PLAN.get();
    let desc = fast_desc(FnId(f), base, d);
    // SAFETY: as in `fake_add`.
    unsafe {
        let st = call_fast(ctx, &desc, 1, 2);
        assert_eq!(st, EXIT);
        rt_settle(ctx);
        (*ctx).put(0, 7);
        (*ctx).exit_idx = 1;
        (*ctx).exit_after_call = 1;
        EXIT
    }
}

/// Three compiled frames, the innermost two entered through the table: the innermost leaves, its
/// caller settles it into its frame, leaves in turn, and its caller settles that one (which is the
/// frame before the one that is on top) before the entry settles its own. Every frame has its
/// registers and its pc, and each deopt is counted on the entry that was left.
fn a_chain_of_exits_settles_every_frame_from_the_inside_out(m: &mut Machine, p: &Program) {
    let (main, add) = (chunk(m, p, "main"), chunk(m, p, "add"));
    let exit = |pc: u32| ExitDesc {
        pc,
        deopt: true,
        flush: Box::new([(0, Kind::Int)]),
    };
    let add_code = fast_code(fake_add_nested, start_pc(&add), vec![exit(1), exit(1)]);
    *add.native.code.borrow_mut() = Some(Rc::clone(&add_code));
    let callee = p.fn_by_name("add").unwrap();
    PLAN.set((callee.0, main.nregs - 2, 0));
    NESTING.set(0);
    let mut fiber = fiber_for(m, &main);
    let c = code(fake_main_nested, 0, vec![exit(0)]);
    assert!(matches!(m.run_native(&mut fiber, &c, 0), Enter::Resume));
    // `add`'s second frame is its first's callee: the leaf is the one that ran first.
    assert_eq!(fiber.frames.len(), 3);
    let base = |i: usize| fiber.frames[i].base as usize;
    assert!(matches!(fiber.regs[base(0)], Value::Int(7)));
    assert!(matches!(fiber.regs[base(1)], Value::Int(55)));
    assert!(matches!(fiber.regs[base(2)], Value::Int(42)));
    assert_eq!((fiber.frames[1].pc, fiber.frames[2].pc), (1, 1));
    assert_eq!(fiber.frames[0].pc, 0);
    let info = add_code.fast.as_ref().unwrap();
    assert_eq!(info.deopts.get(), 2);
    assert_eq!(c.entries[0].deopts.get(), 1);
    drop(fiber);
    *add.native.code.borrow_mut() = None;
    m.native.forget_fast();
}

/// Every scenario, over one machine.
#[test]
fn the_helpers_drive_clean() {
    let (mut m, p) = machine();
    a_call_through_the_helpers_survives_the_register_file_moving(&mut m, &p);
    a_scalar_call_returns_payload_directly_and_falls_back_on_mismatch(&mut m, &p);
    a_refused_call_charges_nothing_and_pushes_nothing(&mut m, &p);
    the_helpers_test_tags_and_never_touch_a_boxed_value(&mut m, &p);
    a_return_of_a_boxed_register_copies_or_moves_it(&mut m, &p);
    a_panic_in_a_helper_is_parked_and_raised_by_the_entry(&mut m, &p);
    an_exit_writes_back_registers_and_the_pc(&mut m, &p);
    a_call_through_the_table_pushes_and_pops_the_callee_frame(&mut m, &p);
    a_chain_of_exits_settles_every_frame_from_the_inside_out(&mut m, &p);
}

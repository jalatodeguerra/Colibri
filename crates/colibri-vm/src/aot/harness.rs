//! The harness of the differential tests: a program loaded into an interpreter and compiled into an
//! in-process JIT module (tests only: nothing shipped makes executable memory, design 7.7), with the
//! calls of both tiers on the same arguments and the observation of a result or a fault. The unit
//! tests (`tests*.rs`) and the differential runner (`diff.rs`, which the `aot-fuzz` feature also
//! builds for the fuzz target) run through it.
#![cfg_attr(not(test), allow(dead_code))]

use std::collections::HashMap;
use std::rc::Rc;

use cranelift_jit::{JITBuilder, JITModule};
use cranelift_module::{FuncId, Linkage, Module};

use colibri_check::HostEnv;
use colibri_check::hir::{FnId, Program};
use colibri_check::host::{body_hash, header_line};
use colibri_core::buf::BufObj;
use colibri_core::heap::FROZEN_MESSAGE;
use colibri_core::release::Release;
use colibri_core::value::Value as CoValue;
use colibri_rt_abi::rt::RtTableBuf;
use colibri_rt_abi::{
    FAULT_ASSERT, FAULT_BOUNDS, FAULT_CONVERT, FAULT_DIV_ZERO, FAULT_FROZEN_WRITE, FAULT_HELD_LIST,
    FAULT_INTRINSIC, FAULT_NONE, FAULT_OVERFLOW, FAULT_PANIC, Fault, IoBlock, RtShim, fault_name,
};
use colibri_syntax::{SourceMap, Span};

use super::{Compiled, Error, Options, compile_with};
use crate::fiber::VmFiber;
use crate::host::HostImpl;
use crate::machine::{Machine, NativeMode};

// ---- the harness ----

/// An argument: the interpreter gets the `Value`, compiled code its machine form.
#[derive(Clone, Debug)]
pub(super) enum Arg {
    Int(i64),
    /// A `u64`: the interpreter gets a `Value::U64`, compiled code its 64 bits.
    U64(u64),
    Float(f64),
    /// An `f32`: compiled code gets it through the trampoline of the function (the direct shapes
    /// of `invoke` have no `f32`).
    F32(f32),
    Bool(bool),
    /// A class object or a list: the compiled function gets the address of the object.
    Ref(CoValue),
    /// A buffer or a view of one: the interpreter gets the object, the compiled function its
    /// three machine values (address, length, frozen byte), read from the object through the
    /// layout contract.
    Buf(Rc<BufObj>),
    /// A view of memory that no buffer object owns (what a host's `io.output(c)` is): compiled
    /// code only, an unfrozen `(ptr, len)`.
    View(*mut u8, u64),
    /// A value of an `@io` class: the interpreter gets the host object, compiled code nothing (it
    /// is the block, which every compiled function takes first).
    Io(CoValue),
}

/// A machine value, as it goes into a register of the C calling convention.
#[derive(Clone, Copy)]
enum Raw {
    I(u64),
    F(f64),
}

/// What a call produced.
#[derive(Clone, Debug)]
pub(super) enum Outcome {
    Unit,
    /// An integer of any type: a `u64` as its bits.
    Int(i64),
    Float(u64),
    /// The bits of an `f32`.
    F32(u32),
    Bool(bool),
    Fault(Observed),
}

/// A fault, as the tests compare it: the code, the function's name and the line.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct Observed {
    pub code: u32,
    pub function: String,
    pub line: u32,
}

impl PartialEq for Outcome {
    fn eq(&self, other: &Outcome) -> bool {
        match (self, other) {
            (Outcome::Unit, Outcome::Unit) => true,
            (Outcome::Int(a), Outcome::Int(b)) => a == b,
            (Outcome::Float(a), Outcome::Float(b)) => a == b,
            (Outcome::F32(a), Outcome::F32(b)) => a == b,
            (Outcome::Bool(a), Outcome::Bool(b)) => a == b,
            (Outcome::Fault(a), Outcome::Fault(b)) => a == b,
            _ => false,
        }
    }
}

/// A compiled call with its arguments in machine form (see `Harness::prepare`).
pub(super) struct Prepared {
    id: FnId,
    code: *const u8,
    trampoline: Option<*const u8>,
    raw: Vec<Raw>,
    words: Vec<u64>,
}

/// Fills the `IoBlock` of a call (the tests of `@io` classes).
pub(super) type IoFill = Rc<dyn Fn(&mut IoBlock)>;

pub(super) struct Harness {
    pub program: Program,
    pub sources: SourceMap,
    pub machine: Machine,
    pub fiber: VmFiber,
    module: JITModule,
    pub compiled: Compiled,
    /// The table the compiled code is run with: the math wrappers and the shims of the test.
    table: RtTableBuf,
    /// The objects and lists the tests made: released through the machine when the harness goes
    /// (a class object may only die that way).
    made: Vec<CoValue>,
    /// For a function with a buffer parameter or more than three, a compiled function of the
    /// test with the signature `(io, args: *const u64, ret: *mut u64)`: it loads each argument
    /// from the array as the callee's parameter type and calls the function, so that a call of
    /// any shape needs no hand-written transmute.
    trampolines: HashMap<FnId, FuncId>,
    /// How many objects the build of this harness emitted and gated (one per target).
    pub(super) gated: usize,
    /// The const table the compiled calls are run with (`IoBlock::consts`): an activation's
    /// `const_entries`, set by the test that has one; null otherwise.
    pub(super) consts: *const colibri_rt_abi::ConstEntry,
    /// What fills the block of a compiled call after the table and the consts: the test's own
    /// channels, events and transport (an io class's accessors read them).
    pub(super) io_fill: Option<IoFill>,
}

/// The line of a span, 0 for a file the map does not have.
pub(super) fn line_in(sources: &SourceMap, span: Span) -> u32 {
    if sources.contains(span.file) {
        sources.line_col(span.file, span.start).0
    } else {
        0
    }
}

/// The in-process module of the tests (nothing shipped makes executable memory: the plugin links
/// an object, design 7.2 and 7.7). It keeps `cranelift-jit`'s default memory: pages mapped
/// read-write and made read-execute with `mprotect` (`VirtualProtect` on Windows, over a mapping
/// created executable) once the code is written, with the instruction cache flushed on aarch64.
/// The native tier needs a `MAP_JIT` arena on macOS (`native/jit_mac.rs`) because the `colibri`
/// binary may run under the hardened runtime, which kills a process that makes written pages
/// executable; a `cargo test` binary is not signed with the hardened runtime, and there the
/// default memory runs on Apple silicon as on Linux (it is what `cranelift-jit`'s own tests
/// use). The functions are called from one thread, after `finalize_definitions`.
pub(super) fn jit_module() -> JITModule {
    module_with(&super::REQUIRED_FLAGS)
}

/// The module of the tests with the given stack-probe flags (the compiler refuses any but the
/// required ones; the negative controls build the others).
pub(super) fn module_with(probe_flags: &[(&str, &str)]) -> JITModule {
    use cranelift_codegen::isa;
    use cranelift_codegen::settings::{self, Configurable};
    let mut shared = settings::builder();
    for (name, value) in [
        ("opt_level", "speed"),
        ("enable_verifier", "true"),
        ("preserve_frame_pointers", "true"),
    ]
    .into_iter()
    .chain(probe_flags.iter().copied())
    {
        shared.set(name, value).expect("a shared flag");
    }
    // The baseline of the object (SSE2 on x86-64): the host's own features (`SSE4.1` among them)
    // would let Cranelift lower `floor` to an instruction where the baseline makes a libcall, and
    // the tests must see what the object has.
    use cranelift_module::Module;
    let triple = JITModule::new(
        JITBuilder::with_flags(&[], cranelift_module::default_libcall_names())
            .expect("the host has a Cranelift backend"),
    )
    .isa()
    .triple()
    .clone();
    let isa = isa::lookup(triple)
        .expect("the host has a Cranelift backend")
        .finish(settings::Flags::new(shared))
        .expect("the flags suit the baseline");
    JITModule::new(JITBuilder::with_isa(
        isa,
        cranelift_module::default_libcall_names(),
    ))
}

unsafe extern "C" fn noop_entry(_: *const u8) {}
unsafe extern "C" fn noop_exit() {}
unsafe extern "C" fn noop_access(_: *const u8) {}

/// Hooks that do nothing: a hook-mode build run for its results only.
const NOOP_HOOKS: colibri_rt_abi::rt::TsanHooks = colibri_rt_abi::rt::TsanHooks {
    func_entry: noop_entry,
    func_exit: noop_exit,
    read: [noop_access; 5],
    write: [noop_access; 5],
    acquire: noop_access,
    release: noop_access,
};

/// What a test adds to the plain harness: the interfaces of a host, the interpreter's side of its
/// functions, the C-ABI shims compiled code calls, and the options of the compiler.
#[derive(Default)]
pub(super) struct Setup {
    pub host: Option<HostEnv>,
    pub impls: Vec<(&'static str, HostImpl)>,
    pub shims: Vec<(&'static str, RtShim)>,
    pub options: Options,
    /// What the TSan slots of the table hold (the recorder of the unit tests, the sanitizer's own
    /// functions in a sanitized build); hooks that do nothing when `options.tsan` is on and this is
    /// `None`. With `options.tsan` off the slots hold these hooks too if given (the code never
    /// calls them: a test of that).
    pub tsan_hooks: Option<colibri_rt_abi::rt::TsanHooks>,
    /// Fixed slots of the table that hold another function than the crate's own (a counting
    /// `str_eq`, say).
    pub slot_overrides: Vec<(u32, *const ())>,
}

/// The interface of a host that has `body` (the text of a `.cbi` file without its header).
pub(super) fn host_env(body: &str) -> HostEnv {
    let text = format!("{}\n{body}", header_line("host", &body_hash(body), &[]));
    HostEnv::from_text(&text).expect("the interface parses")
}

impl Harness {
    /// Loads `src` into an interpreter and compiles `roots` (and what they call).
    pub fn new(src: &str, roots: &[&str]) -> Harness {
        Harness::try_new(src, roots).unwrap_or_else(|e| panic!("{e}"))
    }

    pub fn try_new(src: &str, roots: &[&str]) -> Result<Harness, Error> {
        Harness::build(&Setup::default(), src, roots)
    }

    /// With the host functions, shims and options of `setup`.
    pub fn build(setup: &Setup, src: &str, roots: &[&str]) -> Result<Harness, Error> {
        let (program, sources) = match &setup.host {
            Some(env) => crate::source::check_source_with_host(src, env),
            None => crate::source::check_source(src),
        }
        .unwrap_or_else(|e| panic!("the test program does not check:\n{e}"));
        let mut machine = Machine::new(Box::new(std::io::sink()), 1000);
        machine.set_native(NativeMode::Off);
        machine.load(&program);
        for (name, imp) in &setup.impls {
            let id = program
                .host_fns
                .iter()
                .position(|h| h.name == *name || h.name.ends_with(&format!(".{name}")))
                .unwrap_or_else(|| panic!("no host function {name}"));
            machine.set_host_fn(colibri_check::hir::HostFnId(id as u32), imp.clone());
        }
        let mut fiber = VmFiber::new();
        machine
            .run_module(&mut fiber)
            .expect("the module initialises");
        let ids: Vec<FnId> = roots
            .iter()
            .map(|n| {
                program
                    .fn_by_name(n)
                    .unwrap_or_else(|| panic!("no function {n}"))
            })
            .collect();
        let mut module = jit_module();
        let compiled = compile_with(
            &mut module,
            &program,
            &ids,
            &|s| line_in(&sources, s),
            &setup.options,
        )?;
        let mut trampolines = HashMap::new();
        for l in &compiled.functions {
            let sig = &program.fns[l.fn_id.0 as usize].sig;
            let views = sig.params.iter().any(|p| {
                matches!(p, colibri_check::types::Ty::Adt(id, _)
                    if colibri_check::types::is_buffer_family(*id))
            });
            // An `f32` has no direct shape in `invoke` (a trampoline loads it from its word).
            let single = sig.ret == colibri_check::types::Ty::F32
                || sig.params.contains(&colibri_check::types::Ty::F32);
            if views || sig.params.len() > 3 || single {
                trampolines.insert(l.fn_id, define_trampoline(&mut module, l.func, &l.symbol));
            }
        }
        module
            .finalize_definitions()
            .map_err(|e| Error::Backend(e.to_string()))?;
        // Every program the tests compile is also emitted as an object for every target and
        // passes the gate (7.4.5): the whole corpus of the differential tests is the corpus of
        // the zero-undefined-symbol gate.
        #[cfg(test)]
        let gated = super::tests_obj::gate_every_target(&program, &sources, &ids, &setup.options);
        #[cfg(not(test))]
        let gated = 0;
        let shim_of = |name: &str| -> Option<RtShim> {
            setup
                .shims
                .iter()
                .find(|(n, _)| name.ends_with(&format!(".{n}")))
                .map(|(_, s)| *s)
        };
        // Hook mode needs the TSan slots filled: the test's own hooks, or ones that do nothing.
        let hooks = setup
            .tsan_hooks
            .as_ref()
            .or(setup.options.tsan.then_some(&NOOP_HOOKS));
        let mut builder = super::table_builder(&compiled, &shim_of, hooks)
            .unwrap_or_else(|e| panic!("the table of the test: {e}"));
        for (slot, f) in &setup.slot_overrides {
            builder.set(*slot, *f).expect("a fixed slot");
        }
        let table = builder.finish();
        Ok(Harness {
            program,
            sources,
            machine,
            fiber,
            module,
            compiled,
            table,
            made: Vec::new(),
            trampolines,
            gated,
            consts: std::ptr::null(),
            io_fill: None,
        })
    }

    /// The in-process module, to read the declared signatures of the compiled functions.
    pub(super) fn module_ref(&self) -> &JITModule {
        &self.module
    }

    pub(super) fn fn_id(&self, name: &str) -> FnId {
        self.program
            .fn_by_name(name)
            .unwrap_or_else(|| panic!("no function {name}"))
    }

    /// The message of the panic the interpreter makes on `args`, if it does.
    pub(super) fn interpret_message(&mut self, name: &str, args: &[Arg]) -> Option<String> {
        let id = self.fn_id(name);
        let vals = args
            .iter()
            .map(|a| match a {
                Arg::Int(i) => CoValue::Int(*i),
                Arg::U64(u) => CoValue::U64(*u),
                Arg::Float(f) => CoValue::Float(*f),
                Arg::F32(f) => CoValue::F32(*f),
                Arg::Bool(b) => CoValue::Bool(*b),
                Arg::Io(v) => v.clone(),
                other => panic!("an argument the message tests do not use: {other:?}"),
            })
            .collect();
        self.machine
            .call(&mut self.fiber, id, vals)
            .err()
            .map(|p| p.message)
    }

    /// Runs the function in the interpreter.
    pub fn interpret(&mut self, name: &str, args: &[Arg]) -> Outcome {
        self.interpret_detail(name, args).0
    }

    /// [`Harness::interpret`] with the message of the panic, when there is one: what the `aux`
    /// of the compiled fault is checked against (`diff.rs`).
    pub(super) fn interpret_detail(
        &mut self,
        name: &str,
        args: &[Arg],
    ) -> (Outcome, Option<String>) {
        let id = self.fn_id(name);
        let vals = args
            .iter()
            .map(|a| match a {
                Arg::Int(i) => CoValue::Int(*i),
                Arg::U64(u) => CoValue::U64(*u),
                Arg::Float(f) => CoValue::Float(*f),
                Arg::F32(f) => CoValue::F32(*f),
                Arg::Bool(b) => CoValue::Bool(*b),
                Arg::Ref(v) => v.clone(),
                Arg::Buf(b) => CoValue::Buf(Rc::clone(b)),
                Arg::Io(v) => v.clone(),
                Arg::View(..) => panic!("a view of host memory has no interpreter value"),
            })
            .collect();
        match self.machine.call(&mut self.fiber, id, vals) {
            Ok(CoValue::Unit) => (Outcome::Unit, None),
            Ok(CoValue::Int(i)) => (Outcome::Int(i), None),
            Ok(CoValue::U64(u)) => (Outcome::Int(u as i64), None),
            Ok(CoValue::Float(f)) => (Outcome::Float(f.to_bits()), None),
            Ok(CoValue::F32(f)) => (Outcome::F32(f.to_bits()), None),
            Ok(CoValue::Bool(b)) => (Outcome::Bool(b), None),
            Ok(other) => panic!("a result the tests do not compare: {other:?}"),
            Err(p) => {
                let code = fault_code_of(&p.message);
                // The trace of a panic in a host function starts with the host function's own frame;
                // compiled code names the compiled function that called it.
                let top = p
                    .stack
                    .iter()
                    .find(|f| {
                        !self.program.host_fns.iter().any(|h| {
                            h.name == f.function || h.name.ends_with(&format!(".{}", f.function))
                        })
                    })
                    .expect("a panic has a stack");
                (
                    Outcome::Fault(Observed {
                        code,
                        function: top.function.clone(),
                        line: line_in(&self.sources, top.span),
                    }),
                    Some(p.message),
                )
            }
        }
    }

    /// Runs the compiled function with a fresh block; the block is given back for tests that
    /// read it.
    pub fn run_compiled(&self, name: &str, args: &[Arg]) -> (Outcome, IoBlock) {
        self.run_compiled_at(name, args, None)
    }

    /// [`Harness::run_compiled`] with the function's code at `code` instead of in the in-process
    /// module (the object, linked and loaded: `tests_obj`). The arguments must fit the shapes of
    /// `invoke`, which a buffer's three words and a float do.
    pub(super) fn run_compiled_at(
        &self,
        name: &str,
        args: &[Arg],
        code: Option<*const u8>,
    ) -> (Outcome, IoBlock) {
        self.run_compiled_on(name, args, code, None)
    }

    /// [`Harness::run_compiled_at`] on another run-time table than the harness's own (the one a
    /// host makes from the object's record), when `rt` is given.
    pub(super) fn run_compiled_on(
        &self,
        name: &str,
        args: &[Arg],
        code: Option<*const u8>,
        rt: Option<*const colibri_rt_abi::RtTable>,
    ) -> (Outcome, IoBlock) {
        let call = self.prepare_at(name, args, code);
        let mut io = self.new_io();
        if let Some(rt) = rt {
            io.rt = rt;
        }
        let out = self.run_prepared(&call, &mut io);
        let out = if io.fault.code != FAULT_NONE {
            let f: Fault = io.fault;
            Outcome::Fault(Observed {
                code: f.code,
                function: self.program.fns[f.fn_id as usize].name.clone(),
                line: f.line,
            })
        } else {
            out
        };
        (out, io)
    }

    /// A call of the compiled function with its arguments in machine form: what
    /// [`Harness::run_prepared`] needs, made before it so that the call itself allocates
    /// nothing.
    pub(super) fn prepare(&self, name: &str, args: &[Arg]) -> Prepared {
        self.prepare_at(name, args, None)
    }

    pub(super) fn prepare_at(
        &self,
        name: &str,
        args: &[Arg],
        code_at: Option<*const u8>,
    ) -> Prepared {
        let id = self.fn_id(name);
        let lowered = self
            .compiled
            .functions
            .iter()
            .find(|l| l.fn_id == id)
            .unwrap_or_else(|| panic!("{name} was not compiled"));
        let raw: Vec<Raw> = args
            .iter()
            .flat_map(|a| match a {
                Arg::Int(i) => vec![Raw::I(*i as u64)],
                Arg::U64(u) => vec![Raw::I(*u)],
                Arg::Float(f) => vec![Raw::F(*f)],
                // The trampoline loads the low 4 bytes of the word as an `f32`.
                Arg::F32(f) => vec![Raw::I(u64::from(f.to_bits()))],
                Arg::Bool(b) => vec![Raw::I(u64::from(*b))],
                Arg::Ref(CoValue::Obj(o)) => vec![Raw::I(Rc::as_ptr(o) as usize as u64)],
                // An interface value: compiled code gets the class object it wraps.
                Arg::Ref(CoValue::Dyn(d)) => match &d.val {
                    CoValue::Obj(o) => vec![Raw::I(Rc::as_ptr(o) as usize as u64)],
                    other => panic!("an interface value of {other:?}"),
                },
                Arg::Ref(CoValue::List(l)) => vec![Raw::I(Rc::as_ptr(l) as usize as u64)],
                // The payload pointer of the `SyncHandle`, as `load_payload` reads it.
                Arg::Ref(CoValue::Sync(h)) => vec![Raw::I(h.payload_addr() as u64)],
                Arg::Ref(other) => panic!("not a reference argument: {other:?}"),
                Arg::Buf(b) => view_words(b).map(Raw::I).to_vec(),
                Arg::View(p, n) => vec![Raw::I(*p as usize as u64), Raw::I(*n), Raw::I(0)],
                // An `@io` value is the block: no machine value.
                Arg::Io(_) => vec![],
            })
            .collect();
        let words = raw
            .iter()
            .map(|r| match r {
                Raw::I(w) => *w,
                Raw::F(f) => f.to_bits(),
            })
            .collect();
        Prepared {
            id,
            code: code_at.unwrap_or_else(|| self.module.get_finalized_function(lowered.func)),
            // The trampolines call the in-process functions: code of another module is called
            // directly.
            trampoline: self
                .trampolines
                .get(&id)
                .filter(|_| code_at.is_none())
                .map(|t| self.module.get_finalized_function(*t)),
            raw,
            words,
        }
    }

    /// Runs a prepared call on `io`, which must have the table (`IoBlock::rt`). Makes no
    /// allocation of its own (a fault is read from `io` by the caller).
    pub(super) fn run_prepared(&self, call: &Prepared, io: &mut IoBlock) -> Outcome {
        let ret_ty = &self.program.fns[call.id.0 as usize].sig.ret;
        if let Some(tramp) = call.trampoline {
            let mut ret = [0u64; 1];
            // SAFETY: `tramp` is the trampoline of the function: `(io, args, ret)`; `words` has
            // one 8-byte word per machine value of the arguments, in the order of the callee's
            // parameters (the analysis checked the kinds against the parameter types), and
            // `ret` has room for the one result; `io` is a live block.
            unsafe {
                std::mem::transmute::<*const u8, extern "C" fn(*mut IoBlock, *const u64, *mut u64)>(
                    tramp,
                )(io, call.words.as_ptr(), ret.as_mut_ptr());
            }
            match ret_ty {
                colibri_check::types::Ty::Unit => Outcome::Unit,
                colibri_check::types::Ty::Int(_) => Outcome::Int(ret[0] as i64),
                colibri_check::types::Ty::Float => Outcome::Float(ret[0]),
                colibri_check::types::Ty::F32 => Outcome::F32(ret[0] as u32),
                colibri_check::types::Ty::Bool => Outcome::Bool(ret[0] & 0xff != 0),
                other => panic!("a result the tests do not compare: {other:?}"),
            }
        } else {
            // SAFETY: `code` is the finalized code of a function whose signature is `io` first,
            // then `raw` in order (the analysis checked the kinds against the parameter types,
            // and the test passes arguments of those types), and `io` is a live block.
            unsafe { invoke(call.code, io, &call.raw, ret_ty) }
        }
    }

    /// The address of the compiled code of `name` in the in-process module (valid while the
    /// harness lives; the two-thread tests call it from another thread).
    pub(super) fn code_of(&self, name: &str) -> *const u8 {
        let id = self.fn_id(name);
        let lowered = self
            .compiled
            .functions
            .iter()
            .find(|l| l.fn_id == id)
            .unwrap_or_else(|| panic!("{name} was not compiled"));
        self.module.get_finalized_function(lowered.func)
    }

    /// The block a compiled call is run with: no channels or events, the table of the test.
    pub(super) fn new_io(&self) -> IoBlock {
        let mut io = IoBlock::empty();
        io.rt = self.table.as_ptr();
        io.consts = self.consts;
        if let Some(fill) = &self.io_fill {
            fill(&mut io);
        }
        io
    }

    /// Runs both and asserts that they agree: the same result bit for bit, or the same fault in
    /// the same function on the same line.
    pub fn check(&mut self, name: &str, args: &[Arg]) -> Outcome {
        let want = self.interpret(name, args);
        let (got, io) = self.run_compiled(name, args);
        assert_eq!(
            got, want,
            "{name}({args:?}): compiled {got:?}, interpreter {want:?}"
        );
        if let Outcome::Fault(o) = &got {
            assert_eq!(io.fault.code, o.code, "{}", fault_name(o.code));
        }
        got
    }
}

/// The three machine values of a buffer as compiled code takes them: the address of the first
/// element, the length, and the frozen byte, read through the offsets of the layout contract
/// (what a compiled function reads from a `Buffer` it finds in a field).
pub(super) fn view_words(b: &Rc<BufObj>) -> [u64; 3] {
    let base = Rc::as_ptr(b).cast::<u8>();
    // SAFETY: the buffer is alive; the three words are the fields at the published offsets of a
    // `BufObj` (checked against the layout contract by `Contract`), of these types.
    unsafe {
        [
            base.add(colibri_core::buf::PTR).cast::<u64>().read(),
            base.add(colibri_core::buf::LEN).cast::<u64>().read(),
            u64::from(base.add(colibri_core::buf::FROZEN).read()),
        ]
    }
}

/// A function that loads each argument of `target` from an array and calls it (see
/// `Harness::trampolines`).
pub(super) fn define_trampoline(module: &mut JITModule, target: FuncId, name: &str) -> FuncId {
    use cranelift_codegen::ir::types::I64;
    use cranelift_codegen::ir::{AbiParam, InstBuilder, MemFlagsData, UserFuncName};
    use cranelift_frontend::{FunctionBuilder, FunctionBuilderContext};
    let callee_sig = module
        .declarations()
        .get_function_decl(target)
        .signature
        .clone();
    let mut sig = module.make_signature();
    sig.params.extend([AbiParam::new(I64); 3]);
    let id = module
        .declare_function(&format!("tramp_{name}"), Linkage::Export, &sig)
        .expect("the trampoline declares");
    let mut ctx = module.make_context();
    ctx.func.signature = sig;
    ctx.func.name = UserFuncName::user(0, 1_000_000 + id.as_u32());
    let mut fctx = FunctionBuilderContext::new();
    let mut b = FunctionBuilder::new(&mut ctx.func, &mut fctx);
    let entry = b.create_block();
    b.append_block_params_for_function_params(entry);
    b.switch_to_block(entry);
    let [io, args, ret] = b.block_params(entry)[..] else {
        unreachable!("three parameters")
    };
    let mut vals = vec![io];
    for (i, p) in callee_sig.params.iter().skip(1).enumerate() {
        let off = i32::try_from(i * 8).expect("a small offset");
        vals.push(
            b.ins()
                .load(p.value_type, MemFlagsData::trusted(), args, off),
        );
    }
    let callee = module.declare_func_in_func(target, b.func);
    let call = b.ins().call(callee, &vals);
    if let Some(r) = b.inst_results(call).first().copied() {
        b.ins().store(MemFlagsData::trusted(), r, ret, 0);
    }
    b.ins().return_(&[]);
    b.seal_all_blocks();
    b.finalize(module.target_config());
    module
        .define_function(id, &mut ctx)
        .expect("the trampoline defines");
    id
}

/// The fault code of an interpreter panic message. The interpreter's `panic("m")` and failed
/// `assert(c, "m")` both panic with just `m`: a test names its messages after the fault it stands
/// for, `"P: ..."` for a `panic` and `"A: ..."` for an `assert`.
fn fault_code_of(message: &str) -> u32 {
    fault_code(message).unwrap_or_else(|| panic!("a panic the tests have no code for: {message}"))
}

/// The fault code a panic message stands for, if it stands for one (see [`fault_code_of`]).
pub(super) fn fault_code(message: &str) -> Option<u32> {
    Some(if message.starts_with("P: ") {
        FAULT_PANIC
    } else if message.starts_with("A: ") {
        FAULT_ASSERT
    } else if message == FROZEN_MESSAGE {
        FAULT_FROZEN_WRITE
    } else if message == "integer overflow" {
        FAULT_OVERFLOW
    } else if message == "division by zero" || message == "modulo by zero" {
        FAULT_DIV_ZERO
    } else if message.contains("is empty")
        || message.contains("must have the same length")
        || message.contains("negative exponent")
        || (message.starts_with("shift by ") && message.contains("is out of range for"))
    {
        FAULT_INTRINSIC
    } else if message.contains("does not fit in") || message.contains("cannot convert `nan`") {
        FAULT_CONVERT
    } else if message.contains("out of bounds") {
        FAULT_BOUNDS
    } else if message.contains("while") || message.contains("during iteration") {
        FAULT_HELD_LIST
    } else {
        return None;
    })
}

/// Calls `ptr` as `extern "C" fn(io, args..) -> ret` for every shape of up to three arguments
/// of the two register classes (positional, so it is right on every C ABI).
///
/// # Safety
/// `ptr` must be a function with exactly that signature.
unsafe fn invoke(
    ptr: *const u8,
    io: *mut IoBlock,
    args: &[Raw],
    ret: &colibri_check::types::Ty,
) -> Outcome {
    use Raw::{F, I};
    use colibri_check::types::Ty;
    macro_rules! shapes {
        ($r:ty) => {
            match args {
                [] => std::mem::transmute::<*const u8, extern "C" fn(*mut IoBlock) -> $r>(ptr)(io),
                [I(a)] => std::mem::transmute::<*const u8, extern "C" fn(*mut IoBlock, u64) -> $r>(
                    ptr,
                )(io, *a),
                [F(a)] => std::mem::transmute::<*const u8, extern "C" fn(*mut IoBlock, f64) -> $r>(
                    ptr,
                )(io, *a),
                [I(a), I(b)] => std::mem::transmute::<
                    *const u8,
                    extern "C" fn(*mut IoBlock, u64, u64) -> $r,
                >(ptr)(io, *a, *b),
                [I(a), F(b)] => std::mem::transmute::<
                    *const u8,
                    extern "C" fn(*mut IoBlock, u64, f64) -> $r,
                >(ptr)(io, *a, *b),
                [F(a), I(b)] => std::mem::transmute::<
                    *const u8,
                    extern "C" fn(*mut IoBlock, f64, u64) -> $r,
                >(ptr)(io, *a, *b),
                [F(a), F(b)] => std::mem::transmute::<
                    *const u8,
                    extern "C" fn(*mut IoBlock, f64, f64) -> $r,
                >(ptr)(io, *a, *b),
                [I(a), I(b), I(c)] => std::mem::transmute::<
                    *const u8,
                    extern "C" fn(*mut IoBlock, u64, u64, u64) -> $r,
                >(ptr)(io, *a, *b, *c),
                // A buffer (three words) and a float: the vector loops' shape.
                [I(a), I(b), I(c), F(d)] => std::mem::transmute::<
                    *const u8,
                    extern "C" fn(*mut IoBlock, u64, u64, u64, f64) -> $r,
                >(ptr)(io, *a, *b, *c, *d),
                [I(a), I(b), F(c)] => std::mem::transmute::<
                    *const u8,
                    extern "C" fn(*mut IoBlock, u64, u64, f64) -> $r,
                >(ptr)(io, *a, *b, *c),
                [I(a), F(b), I(c)] => std::mem::transmute::<
                    *const u8,
                    extern "C" fn(*mut IoBlock, u64, f64, u64) -> $r,
                >(ptr)(io, *a, *b, *c),
                [I(a), F(b), F(c)] => std::mem::transmute::<
                    *const u8,
                    extern "C" fn(*mut IoBlock, u64, f64, f64) -> $r,
                >(ptr)(io, *a, *b, *c),
                [F(a), I(b), I(c)] => std::mem::transmute::<
                    *const u8,
                    extern "C" fn(*mut IoBlock, f64, u64, u64) -> $r,
                >(ptr)(io, *a, *b, *c),
                [F(a), I(b), F(c)] => std::mem::transmute::<
                    *const u8,
                    extern "C" fn(*mut IoBlock, f64, u64, f64) -> $r,
                >(ptr)(io, *a, *b, *c),
                [F(a), F(b), I(c)] => std::mem::transmute::<
                    *const u8,
                    extern "C" fn(*mut IoBlock, f64, f64, u64) -> $r,
                >(ptr)(io, *a, *b, *c),
                [F(a), F(b), F(c)] => std::mem::transmute::<
                    *const u8,
                    extern "C" fn(*mut IoBlock, f64, f64, f64) -> $r,
                >(ptr)(io, *a, *b, *c),
                _ => panic!("the tests call with at most three arguments, or a buffer and a float"),
            }
        };
    }
    // SAFETY: each arm of `shapes!` calls `ptr` with the signature the caller promised.
    unsafe {
        match ret {
            Ty::Unit => {
                shapes!(());
                Outcome::Unit
            }
            Ty::Int(_) => Outcome::Int(shapes!(u64) as i64),
            Ty::Float => Outcome::Float(shapes!(f64).to_bits()),
            // Only the low byte of the register is the value.
            Ty::Bool => Outcome::Bool(shapes!(u64) & 0xff != 0),
            other => panic!("a result the tests do not compare: {other:?}"),
        }
    }
}

impl Drop for Harness {
    fn drop(&mut self) {
        for v in std::mem::take(&mut self.made) {
            self.machine.release(v);
        }
    }
}

impl Harness {
    /// Has the harness release `v` (an object or a list) when it goes: a class object may only
    /// die through the machine.
    pub(super) fn keep(&mut self, v: &CoValue) {
        self.made.push(v.clone());
    }

    /// Calls an interpreter function that takes no arguments and gives a fresh object or list.
    pub(super) fn make(&mut self, name: &str) -> CoValue {
        let id = self.fn_id(name);
        let v = self
            .machine
            .call(&mut self.fiber, id, Vec::new())
            .expect("the constructor runs");
        self.made.push(v.clone());
        v
    }
}

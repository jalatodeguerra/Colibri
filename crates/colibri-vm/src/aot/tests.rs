//! The differential tests of the compiler: every function runs compiled (in-process, through a
//! JIT module, tests only) and in the interpreter on the same inputs, and the results are
//! compared bit for bit (floats by their bits); a fault must be the same fault in both, in the
//! same function and on the same line.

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
    FAULT_INTRINSIC, FAULT_NONE, FAULT_OVERFLOW, FAULT_PANIC, FAULT_SHIM_PANIC, Fault, IoBlock,
    RtShim, ShimTy, fault_name,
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
    Float(f64),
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
    Int(i64),
    Float(u64),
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
fn jit_module() -> JITModule {
    module_with(&super::REQUIRED_FLAGS)
}

/// The module of the tests with the given stack-probe flags (the compiler refuses any but the
/// required ones; the negative controls build the others).
fn module_with(probe_flags: &[(&str, &str)]) -> JITModule {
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

/// What a test adds to the plain harness: the interfaces of a host, the interpreter's side of its
/// functions, the C-ABI shims compiled code calls, and the options of the compiler.
#[derive(Default)]
pub(super) struct Setup {
    pub host: Option<HostEnv>,
    pub impls: Vec<(&'static str, HostImpl)>,
    pub shims: Vec<(&'static str, RtShim)>,
    pub options: Options,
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
            if views || sig.params.len() > 3 {
                trampolines.insert(l.fn_id, define_trampoline(&mut module, l.func, &l.symbol));
            }
        }
        module
            .finalize_definitions()
            .map_err(|e| Error::Backend(e.to_string()))?;
        // Every program the tests compile is also emitted as an object for every target and
        // passes the gate (7.4.5): the whole corpus of the differential tests is the corpus of
        // the zero-undefined-symbol gate.
        let gated = super::tests_obj::gate_every_target(&program, &sources, &ids, &setup.options);
        let shim_of = |name: &str| -> Option<RtShim> {
            setup
                .shims
                .iter()
                .find(|(n, _)| name.ends_with(&format!(".{n}")))
                .map(|(_, s)| *s)
        };
        let table = super::build_table(&compiled, &shim_of)
            .unwrap_or_else(|e| panic!("the table of the test: {e}"));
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
        })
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
                Arg::Float(f) => CoValue::Float(*f),
                Arg::Bool(b) => CoValue::Bool(*b),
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
        let id = self.fn_id(name);
        let vals = args
            .iter()
            .map(|a| match a {
                Arg::Int(i) => CoValue::Int(*i),
                Arg::Float(f) => CoValue::Float(*f),
                Arg::Bool(b) => CoValue::Bool(*b),
                Arg::Ref(v) => v.clone(),
                Arg::Buf(b) => CoValue::Buf(Rc::clone(b)),
                Arg::View(..) => panic!("a view of host memory has no interpreter value"),
            })
            .collect();
        match self.machine.call(&mut self.fiber, id, vals) {
            Ok(CoValue::Unit) => Outcome::Unit,
            Ok(CoValue::Int(i)) => Outcome::Int(i),
            Ok(CoValue::Float(f)) => Outcome::Float(f.to_bits()),
            Ok(CoValue::Bool(b)) => Outcome::Bool(b),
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
                Outcome::Fault(Observed {
                    code,
                    function: top.function.clone(),
                    line: line_in(&self.sources, top.span),
                })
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
        let call = self.prepare_at(name, args, code);
        let mut io = self.new_io();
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
                Arg::Float(f) => vec![Raw::F(*f)],
                Arg::Bool(b) => vec![Raw::I(u64::from(*b))],
                Arg::Ref(CoValue::Obj(o)) => vec![Raw::I(Rc::as_ptr(o) as usize as u64)],
                Arg::Ref(CoValue::List(l)) => vec![Raw::I(Rc::as_ptr(l) as usize as u64)],
                // The address of the `SyncHandle`, as a field's handle is read.
                Arg::Ref(CoValue::Sync(h)) => vec![Raw::I(Rc::as_ptr(h) as usize as u64)],
                Arg::Ref(other) => panic!("not a reference argument: {other:?}"),
                Arg::Buf(b) => view_words(b).map(Raw::I).to_vec(),
                Arg::View(p, n) => vec![Raw::I(*p as usize as u64), Raw::I(*n), Raw::I(0)],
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
                colibri_check::types::Ty::Int(colibri_check::types::IntTy::I64) => {
                    Outcome::Int(ret[0] as i64)
                }
                colibri_check::types::Ty::Float => Outcome::Float(ret[0]),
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
fn define_trampoline(module: &mut JITModule, target: FuncId, name: &str) -> FuncId {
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
    if message.starts_with("P: ") {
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
    {
        FAULT_INTRINSIC
    } else if message.contains("does not fit in") || message.contains("cannot convert `nan`") {
        FAULT_CONVERT
    } else if message.contains("out of bounds") {
        FAULT_BOUNDS
    } else if message.contains("while") || message.contains("during iteration") {
        FAULT_HELD_LIST
    } else {
        panic!("a panic the tests have no code for: {message}")
    }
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
    use colibri_check::types::{IntTy, Ty};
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
            Ty::Int(IntTy::I64) => Outcome::Int(shapes!(u64) as i64),
            Ty::Float => Outcome::Float(shapes!(f64).to_bits()),
            // Only the low byte of the register is the value.
            Ty::Bool => Outcome::Bool(shapes!(u64) & 0xff != 0),
            other => panic!("a result the tests do not compare: {other:?}"),
        }
    }
}

// ---- inputs ----

pub(super) const INTS: [i64; 17] = [
    0,
    1,
    -1,
    2,
    3,
    -7,
    10,
    50,
    96,
    100,
    1 << 32,
    i64::MAX,
    i64::MIN,
    i64::MAX - 1,
    i64::MIN + 1,
    4_611_686_018_427_387_904,
    -4_611_686_018_427_387_905,
];

/// With two NaNs of different payloads and signs among them: the pairs show which operand's
/// payload an operation keeps, in both.
pub(super) const FLOATS: [f64; 16] = [
    0.0,
    -0.0,
    1.0,
    0.5,
    -2.5,
    3.0,
    1e300,
    -1e300,
    f64::INFINITY,
    f64::NEG_INFINITY,
    f64::NAN,
    f64::from_bits(0x7ff8_0000_0000_0001),
    f64::from_bits(0xfff4_0000_0000_0002),
    f64::MIN_POSITIVE,
    5e-324,
    1.0 / 3.0,
];

fn ints1() -> Vec<Vec<Arg>> {
    INTS.iter().map(|&a| vec![Arg::Int(a)]).collect()
}

fn ints2() -> Vec<Vec<Arg>> {
    INTS.iter()
        .flat_map(|&a| INTS.iter().map(move |&b| vec![Arg::Int(a), Arg::Int(b)]))
        .collect()
}

fn floats2() -> Vec<Vec<Arg>> {
    FLOATS
        .iter()
        .flat_map(|&a| {
            FLOATS
                .iter()
                .map(move |&b| vec![Arg::Float(a), Arg::Float(b)])
        })
        .collect()
}

/// Runs `name` on every input in both and compares; returns how many of them faulted.
fn check_all(h: &mut Harness, name: &str, inputs: &[Vec<Arg>]) -> usize {
    inputs
        .iter()
        .filter(|a| matches!(h.check(name, a), Outcome::Fault(_)))
        .count()
}

// ---- the layout contract of the block ----

#[test]
fn the_contract_adds_the_io_entries_after_the_core_ones() {
    let running = colibri_core::layout::Layout::running().unwrap();
    let l = super::contract_layout().unwrap();
    assert_eq!(&l.entries()[..running.entries().len()], running.entries());
    let io: Vec<_> = l.entries()[running.entries().len()..]
        .iter()
        .map(|e| (e.name.as_str(), e.value))
        .collect();
    // The block's offsets, then the slot numbers of the table, in the order `layout_numbers` gives.
    let want: Vec<(String, u64)> = colibri_rt_abi::layout_numbers()
        .map(|(n, v)| (format!("io.{n}"), v))
        .collect();
    assert_eq!(
        io.iter()
            .map(|(n, v)| (n.to_string(), *v))
            .collect::<Vec<_>>(),
        want
    );
    assert_eq!(io.len(), 15 + colibri_rt_abi::slot::NAMED.len());
    assert_eq!(l.get("io.rt.slot.sin"), Some(0));
    assert_eq!(l.get("io.rt.slot.host"), Some(256));
    assert_eq!(
        l.get("io.abi"),
        Some(u64::from(colibri_rt_abi::IOBLOCK_ABI))
    );
    assert_eq!(
        l.get("io.size"),
        Some(std::mem::size_of::<IoBlock>() as u64)
    );
    assert_eq!(
        l.get("io.fault"),
        Some(std::mem::offset_of!(IoBlock, fault) as u64)
    );
    assert_eq!(
        l.get("io.fault.line"),
        Some(std::mem::offset_of!(Fault, line) as u64)
    );
    // The hash changes with them, and a recorded copy compares equal.
    assert_ne!(l.hash(), running.hash());
    assert_eq!(l.compare(&super::contract_layout().unwrap()), Ok(()));
}

#[test]
fn a_layout_without_the_io_entries_or_with_other_numbers_is_refused() {
    let running = colibri_core::layout::Layout::running().unwrap();
    let err = super::Contract::from_layout(running).unwrap_err();
    assert!(err.contains("io.abi"), "{err}");
    let mut other = running.clone();
    for (name, value) in colibri_rt_abi::layout_numbers() {
        // A block whose fault record sits 8 bytes further on.
        let value = if name == "fault" { value + 8 } else { value };
        other.push(format!("io.{name}"), value).unwrap();
    }
    let err = super::Contract::from_layout(&other).unwrap_err();
    assert!(err.contains("io.fault"), "{err}");
    assert!(super::Contract::running().is_ok());
}

/// The slot numbers are part of the layout: an object compiled against a table that numbers a
/// wrapper differently is refused, never run (a call through the wrong slot would be a call of
/// another function).
#[test]
fn a_layout_with_another_slot_number_is_refused() {
    let l = super::contract_layout().unwrap();
    for name in [
        "io.rt.slot.sin",
        "io.rt.slot.floor",
        "io.rt.slot.host",
        "io.rt.slot.gcd",
    ] {
        let v = l.get(name).unwrap();
        let err = super::Contract::from_layout(&with_entry(&l, name, v + 1)).unwrap_err();
        assert!(err.contains(name), "{err}");
    }
    assert!(super::Contract::from_layout(&with_entry(&l, "io.rt", 0)).is_err());
}

/// `layout` with the entry `name` set to `value` (through the recorded form, as an object's
/// numbers are read back).
pub(super) fn with_entry(
    layout: &colibri_core::layout::Layout,
    name: &str,
    value: u64,
) -> colibri_core::layout::Layout {
    let mut l = colibri_core::layout::Layout::new();
    for e in layout.entries() {
        let v = if e.name == name { value } else { e.value };
        let mut bytes = 1u32.to_le_bytes().to_vec();
        bytes.extend_from_slice(&(e.name.len() as u32).to_le_bytes());
        bytes.extend_from_slice(e.name.as_bytes());
        bytes.extend_from_slice(&v.to_le_bytes());
        let one = colibri_core::layout::Layout::from_bytes(&bytes).unwrap();
        let mut all = l.to_bytes();
        let n = u32::from_le_bytes([all[0], all[1], all[2], all[3]]) + 1;
        all[..4].copy_from_slice(&n.to_le_bytes());
        all.extend_from_slice(&one.to_bytes()[4..]);
        l = colibri_core::layout::Layout::from_bytes(&all).unwrap();
    }
    l
}

/// The list write reads the guard's two counters as one word, iterations in its low half: a
/// layout that puts them otherwise is refused, not compiled against.
#[test]
fn a_guard_whose_counters_are_not_one_word_is_refused() {
    let l = super::contract_layout().unwrap();
    assert!(super::Contract::from_layout(&with_entry(&l, "guard.places", 4)).is_ok());
    for places in [0, 8, 12] {
        let err =
            super::Contract::from_layout(&with_entry(&l, "guard.places", places)).unwrap_err();
        assert!(err.contains("guard"), "{err}");
    }
}

// ---- scalars and control flow: the rows of tests/realtime/alloc_rows.toml, with results ----

/// `scalar_control_flow` of the table, with a trip count and two results (the row's own result
/// goes through a global and `float()`, which are not lowered yet).
fn scalar_control_flow(ret: &str, ty: &str) -> String {
    format!(
        r#"
fn row(n: int) -> {ty} {{
    let mut a = 0
    let mut f = 0.0
    let mut good = true
    let mut i = 0
    while i < n {{
        i += 1
        if i % 2 == 0 {{ continue }}
        if i > 95 {{ break }}
        match i % 3 {{
            0 => {{ a += 1 }}
            1 => {{ a += 2 }}
            _ => {{}}
        }}
        good = good && i > 3
        f += if good {{ 1.0 }} else {{ -0.5 }}
    }}
    return {ret}
}}
"#
    )
}

fn trips() -> Vec<Vec<Arg>> {
    [0, 1, 2, 3, 4, 5, 6, 7, 50, 95, 96, 97, 100, 1000, -3]
        .iter()
        .map(|&n| vec![Arg::Int(n)])
        .collect()
}

#[test]
fn row_scalar_control_flow() {
    let mut h = Harness::new(&scalar_control_flow("f", "float"), &["row"]);
    assert_eq!(check_all(&mut h, "row", &trips()), 0);
    let mut h = Harness::new(&scalar_control_flow("a", "int"), &["row"]);
    assert_eq!(check_all(&mut h, "row", &trips()), 0);
    // The loop has both arms, `continue` and `break` in play for a large trip count.
    let Outcome::Int(a) = h.check("row", &[Arg::Int(100)]) else {
        panic!()
    };
    assert_eq!(a, 48);
}

#[test]
fn row_match_on_bools_and_ints() {
    let src = r#"
fn row(n: int) -> int {
    let mut a = 0
    for i in 0..n {
        match i > 50 {
            true => { a += 1 }
            false => { a += 2 }
        }
        match i {
            0 => { a += 100 }
            7 => { a += 1000 }
            _ => {}
        }
    }
    return a
}
"#;
    let mut h = Harness::new(src, &["row"]);
    assert_eq!(check_all(&mut h, "row", &trips()), 0);
    assert_eq!(h.check("row", &[Arg::Int(100)]), Outcome::Int(1251));
}

/// A `match` on a `bool` whose arms the checker finds exhaustive only with a guard in between:
/// the analysis still sees that the last arm always matches, so the `Unsupported` after it (no
/// arm matched), which would be a build error, is not reached.
#[test]
fn an_exhaustive_match_on_a_bool_with_a_guard_compiles() {
    let src = r#"
fn pick(b: bool, g: bool) -> int {
    match b {
        true if g => { return 1 }
        false => { return 2 }
        true => { return 3 }
    }
}
"#;
    let mut h = Harness::new(src, &["pick"]);
    let mut seen = Vec::new();
    for (b, g) in [(false, false), (false, true), (true, false), (true, true)] {
        seen.push(h.check("pick", &[Arg::Bool(b), Arg::Bool(g)]));
    }
    let ints = [2, 2, 3, 1].map(Outcome::Int);
    assert_eq!(seen, ints);
}

#[test]
fn row_return_early_and_calls_between_compiled_functions() {
    let src = r#"
fn pick(i: int) -> int {
    if i > 50 { return 1 }
    return 2
}
fn chain(x: float) -> float { return step(x) + step(x * 2.0) }
fn step(x: float) -> float { return x * 0.5 + 1.0 }
fn row(n: int) -> int {
    let mut a = 0
    for i in 0..n { a += pick(i) }
    return a
}
fn rowf(n: int) -> float {
    let mut a = 0.0
    let mut x = 0.0
    for i in 0..n {
        a += chain(x)
        x += 1.0
    }
    return a
}
"#;
    let mut h = Harness::new(src, &["row", "rowf"]);
    assert_eq!(check_all(&mut h, "row", &trips()), 0);
    assert_eq!(check_all(&mut h, "rowf", &trips()), 0);
    assert_eq!(h.check("row", &[Arg::Int(100)]), Outcome::Int(151));
    // `chain` was compiled as a callee, with `step` under it.
    let names: Vec<_> = h
        .compiled
        .functions
        .iter()
        .map(|l| l.name.as_str())
        .collect();
    assert_eq!(names, ["pick", "chain", "step", "row", "rowf"]);
}

#[test]
fn row_for_range_with_a_bound_that_is_not_a_constant() {
    let src = r#"
fn row(lim: int) -> int {
    let mut a = 0
    for i in 0..100 { a += i }
    for i in 10..lim { a += i }
    for i in 0..=lim { a += 1 }
    return a
}
"#;
    let mut h = Harness::new(src, &["row"]);
    assert_eq!(check_all(&mut h, "row", &trips()), 0);
    // An inclusive range ending at the largest int must stop, not wrap.
    let src = r#"
fn row() -> int {
    let mut n = 0
    for i in 9223372036854775805..=9223372036854775807 { n += 1 }
    return n
}
"#;
    let mut h = Harness::new(src, &["row"]);
    assert_eq!(h.check("row", &[]), Outcome::Int(3));
}

#[test]
fn row_if_and_block_as_values_unary_and_logic() {
    let src = r#"
fn row(n: int) -> float {
    let mut a = 0.0
    for i in 0..n {
        let good = i > 3 && !(i == 50) || i == 2
        let v = if good {
            let w = 1.0
            -w
        } else { 1.0 }
        a += v
    }
    return a
}
fn flags(a: int, b: int) -> int {
    let mut r = 0
    if a < b { r += 1 }
    if a <= b { r += 2 }
    if a == b { r += 4 }
    if a != b { r += 8 }
    if a > b { r += 16 }
    if a >= b { r += 32 }
    return r
}
fn fflags(a: float, b: float) -> int {
    let mut r = 0
    if a < b { r += 1 }
    if a <= b { r += 2 }
    if a == b { r += 4 }
    if a != b { r += 8 }
    if a > b { r += 16 }
    if a >= b { r += 32 }
    return r
}
fn logic(a: bool, b: bool) -> int {
    let mut r = 0
    if a && b { r += 1 }
    if a || b { r += 2 }
    if !a { r += 4 }
    if a == b { r += 8 }
    if a != b { r += 16 }
    if a < b { r += 32 }
    if a <= b { r += 64 }
    if a > b { r += 128 }
    if a >= b { r += 256 }
    return r
}
"#;
    let mut h = Harness::new(src, &["row", "flags", "fflags", "logic"]);
    assert_eq!(check_all(&mut h, "row", &trips()), 0);
    assert_eq!(check_all(&mut h, "flags", &ints2()), 0);
    assert_eq!(check_all(&mut h, "fflags", &floats2()), 0);
    // Every comparison on NaN: only `!=` holds.
    assert_eq!(
        h.check("fflags", &[Arg::Float(f64::NAN), Arg::Float(1.0)]),
        Outcome::Int(8)
    );
    let bools: Vec<Vec<Arg>> = [(false, false), (false, true), (true, false), (true, true)]
        .iter()
        .map(|&(a, b)| vec![Arg::Bool(a), Arg::Bool(b)])
        .collect();
    assert_eq!(check_all(&mut h, "logic", &bools), 0);
}

// ---- arithmetic and its faults ----

#[test]
fn integer_arithmetic_faults_like_the_interpreter() {
    let src = r#"
fn add(a: int, b: int) -> int { return a + b }
fn sub(a: int, b: int) -> int { return a - b }
fn mul(a: int, b: int) -> int { return a * b }
fn div(a: int, b: int) -> int { return a / b }
fn rem(a: int, b: int) -> int { return a % b }
fn neg(a: int) -> int { return -a }
fn addk(a: int) -> int { return a + 7 }
fn mulk(a: int) -> int { return a * 3 }
fn divk(a: int) -> int { return a / 7 }
fn remk(a: int) -> int { return a % 7 }
fn eqk(a: int) -> bool { return a == 7 }
fn nek(a: int) -> bool { return a != 7 }
"#;
    let roots = [
        "add", "sub", "mul", "div", "rem", "neg", "addk", "mulk", "divk", "remk", "eqk", "nek",
    ];
    let mut h = Harness::new(src, &roots);
    for f in ["add", "sub", "mul", "div", "rem"] {
        let faults = check_all(&mut h, f, &ints2());
        assert!(faults > 0, "{f} has inputs that fault");
    }
    for f in ["neg", "addk", "mulk", "divk", "remk", "eqk", "nek"] {
        check_all(&mut h, f, &ints1());
    }
    // The faults are the right ones, on the right line.
    let o = |code, line, f: &str| {
        Outcome::Fault(Observed {
            code,
            function: f.into(),
            line,
        })
    };
    assert_eq!(
        h.check("add", &[Arg::Int(i64::MAX), Arg::Int(1)]),
        o(FAULT_OVERFLOW, 2, "add")
    );
    assert_eq!(
        h.check("sub", &[Arg::Int(i64::MIN), Arg::Int(1)]),
        o(FAULT_OVERFLOW, 3, "sub")
    );
    assert_eq!(
        h.check("mul", &[Arg::Int(1 << 62), Arg::Int(2)]),
        o(FAULT_OVERFLOW, 4, "mul")
    );
    assert_eq!(
        h.check("div", &[Arg::Int(1), Arg::Int(0)]),
        o(FAULT_DIV_ZERO, 5, "div")
    );
    assert_eq!(
        h.check("div", &[Arg::Int(i64::MIN), Arg::Int(-1)]),
        o(FAULT_OVERFLOW, 5, "div")
    );
    assert_eq!(
        h.check("rem", &[Arg::Int(1), Arg::Int(0)]),
        o(FAULT_DIV_ZERO, 6, "rem")
    );
    assert_eq!(
        h.check("rem", &[Arg::Int(i64::MIN), Arg::Int(-1)]),
        o(FAULT_OVERFLOW, 6, "rem")
    );
    assert_eq!(
        h.check("neg", &[Arg::Int(i64::MIN)]),
        o(FAULT_OVERFLOW, 7, "neg")
    );
    assert_eq!(
        h.check("addk", &[Arg::Int(i64::MAX - 3)]),
        o(FAULT_OVERFLOW, 8, "addk")
    );
    assert_eq!(
        h.check("mulk", &[Arg::Int(i64::MAX)]),
        o(FAULT_OVERFLOW, 9, "mulk")
    );
    // No fault just below the edge.
    assert_eq!(
        h.check("add", &[Arg::Int(i64::MAX - 1), Arg::Int(1)]),
        Outcome::Int(i64::MAX)
    );
    assert_eq!(
        h.check("rem", &[Arg::Int(-7), Arg::Int(2)]),
        Outcome::Int(-1)
    );
    assert_eq!(
        h.check("div", &[Arg::Int(-7), Arg::Int(2)]),
        Outcome::Int(-3)
    );
}

#[test]
fn float_arithmetic_is_bit_for_bit_the_interpreters() {
    let src = r#"
fn add(a: float, b: float) -> float { return a + b }
fn sub(a: float, b: float) -> float { return a - b }
fn mul(a: float, b: float) -> float { return a * b }
fn div(a: float, b: float) -> float { return a / b }
fn neg(a: float) -> float { return -a }
fn mix(a: float, b: float) -> float { return (a * b - a) / (b + 1.0) * 0.1 + 2.0 }
"#;
    let mut h = Harness::new(src, &["add", "sub", "mul", "div", "neg", "mix"]);
    for f in ["add", "sub", "mul", "div", "mix"] {
        assert_eq!(check_all(&mut h, f, &floats2()), 0);
    }
    let one: Vec<Vec<Arg>> = FLOATS.iter().map(|&a| vec![Arg::Float(a)]).collect();
    assert_eq!(check_all(&mut h, "neg", &one), 0);
    // A NaN and a signed zero keep their bits.
    let Outcome::Float(bits) = h.check("neg", &[Arg::Float(0.0)]) else {
        panic!()
    };
    assert_eq!(bits, (-0.0f64).to_bits());
}

#[test]
fn a_fault_in_a_callee_names_the_callee_and_unwinds_through_the_callers() {
    let src = r#"
fn inner(a: int) -> int {
    let b = a * 2
    return b + 1
}
fn middle(a: int) -> int {
    let x = inner(a)
    return x + 1
}
fn outer(a: int) -> int {
    let mut t = 0
    for i in 0..3 {
        t += middle(a + i)
    }
    return t
}
"#;
    let mut h = Harness::new(src, &["outer"]);
    let fault = |function: &str, line| {
        Outcome::Fault(Observed {
            code: FAULT_OVERFLOW,
            function: function.into(),
            line,
        })
    };
    // `a * 2` in `inner`.
    assert_eq!(
        h.check("outer", &[Arg::Int(i64::MAX / 2 + 1)]),
        fault("inner", 3)
    );
    let (_, io) = h.run_compiled("outer", &[Arg::Int(i64::MAX / 2 + 1)]);
    assert_eq!(io.fault.fn_id, h.program.fn_by_name("inner").unwrap().0);
    // `x + 1` in `middle`, two frames below `outer`.
    assert_eq!(
        h.check("outer", &[Arg::Int(i64::MAX / 2)]),
        fault("middle", 8)
    );
    // `t += ...` in `outer` itself: the second call of `middle` makes the sum too large.
    assert_eq!(h.check("outer", &[Arg::Int(1 << 61)]), fault("outer", 13));
    // The first fault is the one reported: nothing runs after it.
    let (_, io) = h.run_compiled("outer", &[Arg::Int(i64::MAX / 2)]);
    assert_eq!((io.fault.code, io.fault.line), (FAULT_OVERFLOW, 8));
    assert_eq!(check_all(&mut h, "outer", &ints1()), 6);
}

// ---- what is refused ----

pub(super) fn refusal(src: &str, root: &str) -> super::Refusal {
    match Harness::try_new(src, &[root]) {
        Err(Error::Refused(r)) => r,
        Err(other) => panic!("{other}"),
        Ok(_) => panic!("{root} compiled"),
    }
}

#[test]
fn what_cannot_be_typed_is_refused_with_function_and_line() {
    // A string value: no compiled kind.
    let r = refusal("fn f(s: str) -> int { return 1 }\n", "f");
    assert_eq!((r.function.as_str(), r.line), ("f", 1), "{r}");
    assert!(r.reason.contains("parameter 0"), "{r}");
    // An instruction with no compiled form, on the line of the statement.
    let src = "fn g(a: float) -> float {\n    let x = a + 1.0\n    print(x)\n    return x\n}\n";
    let r = refusal(src, "g");
    assert_eq!((r.function.as_str(), r.line), ("g", 3), "{r}");
    assert!(r.to_string().starts_with("g: line 3: pc "), "{r}");
    assert!(r.op.starts_with("Print"), "{r}");
    // The same, deep in a callee: the refusal names the callee.
    let src = "fn deep(a: int) -> int {\n    let xs = [a, a]\n    return xs[0]\n}\nfn top(a: int) -> int { return deep(a) }\n";
    let r = refusal(src, "top");
    assert_eq!(r.function, "deep", "{r}");
    assert_eq!(r.line, 2, "{r}");
    // A value of a type with no compiled kind is refused where it is read, not later.
    let src = "fn h(a: int) -> int {\n    let s = \"abc\"\n    return a\n}\n";
    let r = refusal(src, "h");
    assert_eq!((r.function.as_str(), r.line), ("h", 2), "{r}");
}

#[test]
fn a_mutating_receiver_defer_and_generics_are_refused() {
    let src = "struct P { n: int }\nimpl P {\n    fn bump(mut self) { self.n = self.n + 1 }\n}\n";
    let (program, _) = crate::source::check_source(src).unwrap();
    let name = &program
        .fns
        .iter()
        .find(|f| f.name.ends_with("bump"))
        .unwrap()
        .name;
    let r = refusal(src, name);
    assert!(r.reason.contains("mut self"), "{r}");
    let src = "fn f(a: int) -> int {\n    defer print(a)\n    return a\n}\n";
    let r = refusal(src, "f");
    assert!(r.reason.contains("defer"), "{r}");
    let r = refusal("fn id[T](a: T) -> T { return a }\n", "id");
    assert!(r.reason.contains("generic"), "{r}");
}

/// The compiler refuses a cycle in the call graph itself (the `@realtime` pass does too): the
/// static stack bound needs an acyclic graph (7.4.8). The refusal names the call that closes the
/// cycle; a callee shared by two callers is not a cycle.
#[test]
fn recursion_direct_or_mutual_is_refused_and_a_shared_callee_is_not() {
    let src =
        "fn fact(n: int) -> int {\n    if n < 2 { return 1 }\n    return n * fact(n - 1)\n}\n";
    let r = refusal(src, "fact");
    assert_eq!((r.function.as_str(), r.line), ("fact", 3), "{r}");
    assert!(r.reason.contains("recursion (fact -> fact)"), "{r}");
    assert!(r.op.starts_with("Call"), "{r}");
    let src = "fn even(n: int) -> bool {\n    if n == 0 { return true }\n    return odd(n - 1)\n}\n\
               fn odd(n: int) -> bool {\n    if n == 0 { return false }\n    return even(n - 1)\n}\n\
               fn top(n: int) -> bool { return even(n) }\n";
    let r = refusal(src, "top");
    assert!(r.reason.contains("recursion (even -> odd -> even)"), "{r}");
    assert_eq!((r.function.as_str(), r.line), ("odd", 7), "{r}");
    // A diamond: `top` calls `l` and `r`, both call `leaf`.
    let src = r#"
fn leaf(x: int) -> int { return x + 1 }
fn l(x: int) -> int { return leaf(x) * 2 }
fn r(x: int) -> int { return leaf(x) * 3 }
fn top(x: int) -> int { return l(x) + r(x) + leaf(x) }
"#;
    let mut h = Harness::new(src, &["top"]);
    assert_eq!(check_all(&mut h, "top", &ints1()), 6);
}

/// The analysis of `src`'s function `name` with its code replaced by `code` (bytecode the
/// bytecode compiler does not make today, to show what the analysis does with it).
fn analyse_code(
    src: &str,
    name: &str,
    code: Vec<crate::bytecode::Op>,
) -> Result<(), super::Refusal> {
    let (program, sources) = crate::source::check_source(src).unwrap();
    let id = program.fn_by_name(name).unwrap();
    let env = crate::compile::CompileEnv::for_program(&program);
    let chunk =
        crate::compile::compile_body(&program.fns[id.0 as usize].body, Some(id), &env).unwrap();
    let mut an =
        super::kinds::FnInfo::new(&program, id, Rc::new(chunk), &|s| line_in(&sources, s))?;
    an.lines = vec![0; code.len()];
    an.code = code;
    an.analyse()
}

/// A register that holds a value on one path into an instruction and none on another is not
/// that value there: compiled code would read whatever its variable holds on the second path (a
/// zero, a null pointer for a reference).
#[test]
fn a_register_without_a_value_on_one_path_is_refused() {
    use crate::bytecode::Op;
    let src = "fn f(c: bool) -> int {\n    let a = 1\n    let b = 2\n    return a + b\n}\n";
    // r0 is `c`; r1 is written only when `c` is false.
    let code = vec![
        Op::JmpIf { r: 0, off: 1 },
        Op::LoadInt { d: 1, i: 5 },
        Op::Return { s: 1 },
    ];
    let r = analyse_code(src, "f", code).unwrap_err();
    assert_eq!(r.pc, 2, "{r}");
    assert!(r.reason.starts_with("r1 "), "{r}");
    // The same where the path with the value reaches the read first: only the meeting of the
    // two paths can say it.
    let code = vec![
        Op::JmpIf { r: 0, off: 1 },
        Op::Jmp { off: 1 },
        Op::LoadInt { d: 1, i: 5 },
        Op::Return { s: 1 },
    ];
    let r = analyse_code(src, "f", code).unwrap_err();
    assert_eq!(r.pc, 3, "{r}");
    assert!(r.reason.starts_with("r1 "), "{r}");
    // Written on both paths, it is fine.
    let code = vec![
        Op::JmpIf { r: 0, off: 2 },
        Op::LoadInt { d: 1, i: 5 },
        Op::Jmp { off: 1 },
        Op::LoadInt { d: 1, i: 6 },
        Op::Return { s: 1 },
    ];
    analyse_code(src, "f", code).unwrap();
}

/// A call's window and the registers above it are the callee's: an argument register read after
/// the call holds nothing of the caller's.
#[test]
fn the_registers_of_a_call_window_hold_nothing_after_the_call() {
    use crate::bytecode::Op;
    let src = "fn id(a: int) -> int { return a }\nfn f(x: int) -> int { return id(x) }\n";
    let (program, _) = crate::source::check_source(src).unwrap();
    let id = program.fn_by_name("f").unwrap();
    let env = crate::compile::CompileEnv::for_program(&program);
    let chunk =
        crate::compile::compile_body(&program.fns[id.0 as usize].body, Some(id), &env).unwrap();
    let code: Vec<Op> = chunk.real_code().iter().map(std::cell::Cell::get).collect();
    let call = code
        .iter()
        .position(|o| matches!(o, Op::Call { .. }))
        .unwrap();
    let Op::Call { d, base, .. } = code[call] else {
        unreachable!()
    };
    // The real code returns the result; a return of the argument register is refused.
    let mut real = code[..=call].to_vec();
    real.push(Op::Return { s: d });
    analyse_code(src, "f", real).unwrap();
    let mut stale = code[..=call].to_vec();
    stale.push(Op::Return { s: base });
    let r = analyse_code(src, "f", stale).unwrap_err();
    assert_eq!(r.pc, call + 1, "{r}");
}

/// `Unsupported` (what the bytecode compiler could not compile, or a `match` that no arm
/// matched) that the analysis reaches is a build error naming the function and the form, never
/// a fault at run time.
#[test]
fn a_reachable_unsupported_instruction_is_a_build_error() {
    use crate::bytecode::Op;
    let src = "fn f(b: bool) -> int {\n    match b {\n        true => { return 1 }\n        false => { return 2 }\n    }\n}\n";
    let (program, sources) = crate::source::check_source(src).unwrap();
    let id = program.fn_by_name("f").unwrap();
    let env = crate::compile::CompileEnv::for_program(&program);
    let chunk =
        crate::compile::compile_body(&program.fns[id.0 as usize].body, Some(id), &env).unwrap();
    let code: Vec<Op> = chunk.real_code().iter().map(std::cell::Cell::get).collect();
    let unsupported = *code
        .iter()
        .find(|o| matches!(o, Op::Unsupported { .. }))
        .expect("the match ends with an unsupported instruction");
    // The function itself compiles: the end of its match is not reached.
    let _ = (&sources, Harness::new(src, &["f"]));
    let r = analyse_code(src, "f", vec![unsupported]).unwrap_err();
    assert_eq!((r.function.as_str(), r.pc), ("f", 0), "{r}");
    assert!(r.op.starts_with("Unsupported"), "{r}");
    assert!(r.reason.contains("no `match` arm matched"), "{r}");
}

/// Values of `()` have no machine form: a `()` field or list element is read as nothing, and the
/// index of a list of `()` is still checked.
#[test]
fn unit_fields_and_list_elements_are_read_as_nothing_with_bounds() {
    let src = r#"
class U { u: (), n: int }
fn mk() -> U { return U { u: (), n: 3 } }
fn units() -> List[()] { return [(), ()] }
fn field(x: U) -> int {
    let a = x.u
    return x.n
}
fn elem(xs: List[()], i: int) -> int {
    let b = xs[i]
    return i
}
"#;
    let mut h = Harness::new(src, &["field", "elem"]);
    let (a, b) = (Arg::Ref(h.make("mk")), Arg::Ref(h.make("mk")));
    assert_eq!(h.check_state("field", &a, &b, &[]), Outcome::Int(3));
    let xs = Arg::Ref(h.make("units"));
    let mut faults = 0;
    for i in [0, 1, 2, -1, i64::MIN] {
        faults += usize::from(matches!(
            h.check("elem", &[xs.clone(), Arg::Int(i)]),
            Outcome::Fault(_)
        ));
    }
    assert_eq!(faults, 3);
}

// ---- class fields and list elements through the layout contract ----

/// What the objects of a test hold, as bits: every field of an object, or every element of a
/// list, and what the objects and lists among them hold, in order (`()` is nothing). The test
/// data has no cycles.
pub(super) fn contents(v: &CoValue) -> Vec<u64> {
    let mut out = Vec::new();
    let each = |x: &CoValue, out: &mut Vec<u64>| match x {
        CoValue::Unit => {}
        CoValue::Int(i) => out.push(*i as u64),
        CoValue::Float(f) => out.push(f.to_bits()),
        CoValue::Bool(b) => out.push(u64::from(*b)),
        CoValue::Obj(_) | CoValue::List(_) => out.extend(contents(x)),
        // A handle: its kind and the bits of every cell it names.
        CoValue::Sync(h) => out.extend(super::tests_sync::sync_words(h)),
        // A buffer: its length, whether it is frozen, and its elements as words (the last one
        // padded with zeros).
        CoValue::Buf(b) => {
            out.push(b.len() as u64);
            out.push(u64::from(b.is_frozen()));
            out.extend(b.to_bytes().chunks(8).map(|c| {
                let mut w = [0u8; 8];
                w[..c.len()].copy_from_slice(c);
                u64::from_le_bytes(w)
            }));
        }
        other => panic!("not a scalar, an object or a list: {other:?}"),
    };
    match v {
        CoValue::Obj(o) => o.with_fields(|fs| fs.iter().for_each(|x| each(x, &mut out))),
        CoValue::List(l) => l.snapshot().iter().for_each(|x| each(x, &mut out)),
        other => panic!("not an object or a list: {other:?}"),
    }
    out
}

impl Drop for Harness {
    fn drop(&mut self) {
        for v in std::mem::take(&mut self.made) {
            self.machine.release(v);
        }
    }
}

impl Harness {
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

    /// Runs `name` in the interpreter on `a` and compiled on `b` (two equal objects, lists or
    /// lists of them), and checks the results and then what the two hold.
    pub(super) fn check_state(&mut self, name: &str, a: &Arg, b: &Arg, rest: &[Arg]) -> Outcome {
        let (mut ia, mut ib) = (vec![a.clone()], vec![b.clone()]);
        ia.extend_from_slice(rest);
        ib.extend_from_slice(rest);
        let want = self.interpret(name, &ia);
        let (got, _) = self.run_compiled(name, &ib);
        assert_eq!(got, want, "{name}: compiled {got:?}, interpreter {want:?}");
        let (Arg::Ref(a), Arg::Ref(b)) = (a, b) else {
            panic!("not references")
        };
        assert_eq!(contents(a), contents(b), "{name}: what the two hold");
        got
    }
}

const OBJECTS: &str = r#"
class Wide { v: float, n: int, on: bool }
class Narrow { a: float, b: int }
fn wide() -> Wide { return Wide { v: 1.5, n: 3, on: true } }
fn narrow() -> Narrow { return Narrow { a: 0.25, b: 7 } }
fn row(h: Wide) -> float {
    let mut x = 0.0
    for i in 0..100 {
        x += 0.5
        h.v = x + h.v * 0.5
        h.n = h.n + 1
        h.on = !h.on
    }
    return h.v
}
fn read(h: Wide) -> int {
    if h.on { return h.n }
    return 0 - h.n
}
fn narrow_step(t: Narrow, k: int) -> int {
    t.b = t.b + k
    t.a = t.a * 2.0
    return t.b
}
impl Wide {
    fn step(self, x: float) -> float {
        self.v = self.v * 0.5 + x
        self.n += 1
        return self.v
    }
}
fn row_method(h: Wide) -> float {
    let mut a = 0.0
    for i in 0..100 { a += h.step(1.0) }
    return a
}
fn put_int(h: Wide, k: int) { h.n = k }
fn put_float(h: Wide, k: float) { h.v = k }
"#;

#[test]
fn row_class_fields_read_and_scalar_write_inline_and_in_a_block() {
    let mut h = Harness::new(
        OBJECTS,
        &["row", "read", "narrow_step", "put_int", "put_float"],
    );
    // Three fields: the block case; two: inline in the object.
    let (a, b) = (h.make("wide"), h.make("wide"));
    let (a, b) = (Arg::Ref(a), Arg::Ref(b));
    h.check_state("row", &a, &b, &[]);
    h.check_state("read", &a, &b, &[]);
    for k in INTS {
        h.check_state("put_int", &a, &b, &[Arg::Int(k)]);
    }
    for k in FLOATS {
        h.check_state("put_float", &a, &b, &[Arg::Float(k)]);
    }
    let (a, b) = (Arg::Ref(h.make("narrow")), Arg::Ref(h.make("narrow")));
    for k in [1, -1, 0, i64::MAX, 5, i64::MIN] {
        h.check_state("narrow_step", &a, &b, &[Arg::Int(k)]);
    }
    // The field really holds what the loop made: the result is not a constant of both sides.
    let (a, b) = (Arg::Ref(h.make("wide")), Arg::Ref(h.make("wide")));
    let Outcome::Float(bits) = h.check_state("row", &a, &b, &[]) else {
        panic!()
    };
    assert!(f64::from_bits(bits) > 50.0);
}

#[test]
fn row_call_of_a_class_method() {
    let mut h = Harness::new(OBJECTS, &["row_method"]);
    let (a, b) = (Arg::Ref(h.make("wide")), Arg::Ref(h.make("wide")));
    h.check_state("row_method", &a, &b, &[]);
    assert!(
        h.compiled
            .functions
            .iter()
            .any(|l| l.name.ends_with("step"))
    );
    // A frozen receiver faults inside the method, on the line of the write.
    let (a, b) = (h.make("wide"), h.make("wide"));
    for v in [&a, &b] {
        let CoValue::Obj(o) = v else { panic!() };
        o.freeze();
    }
    let got = h.check_state("row_method", &Arg::Ref(a), &Arg::Ref(b), &[]);
    let Outcome::Fault(f) = got else {
        panic!("{got:?}")
    };
    assert!(
        f.function.ends_with("step") && f.code == FAULT_FROZEN_WRITE,
        "{f:?}"
    );
}

#[test]
fn a_write_to_a_frozen_object_is_a_fault_and_leaves_it_alone() {
    let mut h = Harness::new(OBJECTS, &["put_int", "put_float", "row", "narrow_step"]);
    for (maker, f, arg) in [
        ("wide", "put_int", Arg::Int(9)),
        ("wide", "put_float", Arg::Float(9.0)),
        ("narrow", "narrow_step", Arg::Int(1)),
        ("wide", "row", Arg::Int(0)),
    ] {
        let (a, b) = (h.make(maker), h.make(maker));
        for v in [&a, &b] {
            let CoValue::Obj(o) = v else { panic!() };
            o.freeze();
        }
        let before = contents(&a);
        let rest: Vec<Arg> = if f == "row" { vec![] } else { vec![arg] };
        let got = h.check_state(f, &Arg::Ref(a.clone()), &Arg::Ref(b.clone()), &rest);
        let Outcome::Fault(o) = got else {
            panic!("{f} wrote to a frozen object")
        };
        assert_eq!(o.code, FAULT_FROZEN_WRITE, "{f}");
        assert_eq!(contents(&b), before, "{f}: the object is untouched");
    }
}

const LISTS: &str = r#"
fn floats() -> List[float] { return [1.5, -2.0, 0.25, 8.0] }
fn ints() -> List[int] { return [4, 5, 6] }
fn flags() -> List[bool] { return [true, false, true] }
fn sum(xs: List[float]) -> float {
    let mut a = 0.0
    for i in 0..xs.len() { a += xs[i] }
    return a
}
fn put(xs: List[float], i: int, v: float) { xs[i] = v }
fn bump(xs: List[int], i: int) -> int {
    xs[i] = xs[i] + 1
    return xs[i]
}
fn flip(xs: List[bool], i: int) -> bool {
    xs[i] = !xs[i]
    return xs[i]
}
fn len_of(xs: List[int]) -> int { return xs.len() }
"#;

#[test]
fn row_list_index_read_and_scalar_write_with_bounds() {
    let mut h = Harness::new(LISTS, &["sum", "put", "bump", "flip", "len_of"]);
    let (a, b) = (Arg::Ref(h.make("floats")), Arg::Ref(h.make("floats")));
    h.check_state("sum", &a, &b, &[]);
    let mut faults = 0;
    for i in [0, 1, 3, 4, -1, i64::MIN, i64::MAX, 1 << 32] {
        for v in [0.5, f64::NAN, -0.0] {
            let r = h.check_state("put", &a, &b, &[Arg::Int(i), Arg::Float(v)]);
            faults += usize::from(matches!(r, Outcome::Fault(_)));
        }
    }
    assert_eq!(faults, 5 * 3);
    h.check_state("sum", &a, &b, &[]);
    let (a, b) = (Arg::Ref(h.make("ints")), Arg::Ref(h.make("ints")));
    h.check_state("len_of", &a, &b, &[]);
    for i in [0, 2, 3, -1, 2, 2] {
        h.check_state("bump", &a, &b, &[Arg::Int(i)]);
    }
    let (a, b) = (Arg::Ref(h.make("flags")), Arg::Ref(h.make("flags")));
    for i in [0, 1, 1, 3] {
        h.check_state("flip", &a, &b, &[Arg::Int(i)]);
    }
    // The fault names the length and the index in the two halves of `aux`; an index outside
    // the `i32` range is saturated, never wrapped into one in range.
    let b = h.make("floats");
    for (i, low) in [
        (7, 7),
        (-1, 0xFFFF_FFFF),
        (1 << 32, 0x7FFF_FFFF),
        (i64::MAX, 0x7FFF_FFFF),
        (i64::MIN, 0x8000_0000),
    ] {
        let (out, io) = h.run_compiled("put", &[Arg::Ref(b.clone()), Arg::Int(i), Arg::Float(1.0)]);
        assert!(matches!(out, Outcome::Fault(ref f) if f.code == FAULT_BOUNDS));
        assert_eq!(io.fault.aux, (4 << 32) | low, "{i}");
    }
}

#[test]
fn a_write_to_a_held_or_frozen_list_is_a_fault_in_both() {
    let mut h = Harness::new(LISTS, &["put", "bump"]);
    // Held: something iterates the list (the interpreter's `for` holds its guard).
    let (a, b) = (h.make("floats"), h.make("floats"));
    let (CoValue::List(la), CoValue::List(lb)) = (&a, &b) else {
        panic!()
    };
    let (ta, tb) = (la.iter_hold(), lb.iter_hold());
    let got = h.check_state(
        "put",
        &Arg::Ref(a.clone()),
        &Arg::Ref(b.clone()),
        &[Arg::Int(0), Arg::Float(1.0)],
    );
    assert!(
        matches!(got, Outcome::Fault(ref f) if f.code == FAULT_HELD_LIST),
        "{got:?}"
    );
    // The guard is checked before the index, as `ListObj::assign` does.
    let got = h.check_state(
        "put",
        &Arg::Ref(a.clone()),
        &Arg::Ref(b.clone()),
        &[Arg::Int(9), Arg::Float(1.0)],
    );
    assert!(
        matches!(got, Outcome::Fault(ref f) if f.code == FAULT_HELD_LIST),
        "{got:?}"
    );
    drop((ta, tb));
    // Released: the write goes through again.
    let got = h.check_state(
        "put",
        &Arg::Ref(a.clone()),
        &Arg::Ref(b.clone()),
        &[Arg::Int(0), Arg::Float(1.0)],
    );
    assert_eq!(got, Outcome::Unit);
    // Frozen (a `const` list, or the copy of a `Shared`).
    la.freeze();
    lb.freeze();
    let before = contents(&b);
    let got = h.check_state(
        "put",
        &Arg::Ref(a.clone()),
        &Arg::Ref(b.clone()),
        &[Arg::Int(1), Arg::Float(2.0)],
    );
    assert!(
        matches!(got, Outcome::Fault(ref f) if f.code == FAULT_FROZEN_WRITE),
        "{got:?}"
    );
    let got = h.check_state(
        "put",
        &Arg::Ref(a),
        &Arg::Ref(b.clone()),
        &[Arg::Int(-1), Arg::Float(2.0)],
    );
    assert!(
        matches!(got, Outcome::Fault(ref f) if f.code == FAULT_FROZEN_WRITE),
        "{got:?}"
    );
    assert_eq!(contents(&b), before);
}

/// The row's own shape: the list is a field of the processor (`let xs = h.xs`), and an object
/// is a field of another; a reference read from a field is the address of its object, `rc.data`
/// on from the pointer the `Value` holds. Both with the fields inline and in a block.
#[test]
fn row_list_index_through_a_field_and_an_object_in_a_field() {
    let src = r#"
class Inner { a: float, b: int }
class Holder { xs: List[float], v: float, inner: Inner }
class Pair { xs: List[float], inner: Inner }
fn holder() -> Holder { return Holder { xs: [1.0, 2.0, 3.0], v: 0.0, inner: Inner { a: 0.5, b: 2 } } }
fn pair() -> Pair { return Pair { xs: [1.0, 2.0, 3.0], inner: Inner { a: 0.5, b: 2 } } }
fn row(h: Holder) -> float {
    let xs = h.xs
    let mut a = 0.0
    let mut b = 0.5
    for i in 0..100 {
        xs[1] = b
        a += xs[0] + xs[2]
        b += 0.25
    }
    h.v = a
    let inner = h.inner
    inner.b = inner.b + 1
    return a + inner.a
}
fn row_pair(p: Pair, i: int) -> float {
    let xs = p.xs
    xs[i] = xs[i] * 2.0
    p.inner.a = p.inner.a + 1.0
    return xs[i] + p.inner.a
}
"#;
    let mut h = Harness::new(src, &["row", "row_pair"]);
    let (a, b) = (h.make("holder"), h.make("holder"));
    let got = h.check_state("row", &Arg::Ref(a.clone()), &Arg::Ref(b.clone()), &[]);
    assert!(matches!(got, Outcome::Float(_)), "{got:?}");
    // What the fields point at changed the same way.
    let parts = |v: &CoValue| {
        let CoValue::Obj(o) = v else { panic!() };
        o.with_fields(|fs| (contents(&fs[0]), contents(&fs[2])))
    };
    assert_eq!(parts(&a), parts(&b));
    assert_eq!(parts(&b).1, [0.5f64.to_bits(), 3]);
    let (a, b) = (h.make("pair"), h.make("pair"));
    for i in [0, 2, 3, -1] {
        h.check_state(
            "row_pair",
            &Arg::Ref(a.clone()),
            &Arg::Ref(b.clone()),
            &[Arg::Int(i)],
        );
    }
    let parts = |v: &CoValue| {
        let CoValue::Obj(o) = v else { panic!() };
        o.with_fields(|fs| (contents(&fs[0]), contents(&fs[1])))
    };
    assert_eq!(parts(&a), parts(&b));
}

// ---- the rows of the allocation table ----

/// The rows of `tests/realtime/alloc_rows.toml` that the compiler needs for its milestone M1, by
/// `id`, with `since`: read with a line scan (no TOML parser in this crate).
fn m1_rows() -> Vec<String> {
    let path = concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../../tests/realtime/alloc_rows.toml"
    );
    let text = std::fs::read_to_string(path).expect("the table of rows is in the repository");
    let (mut id, mut rows) = (String::new(), Vec::new());
    for line in text.lines() {
        if let Some(v) = line.strip_prefix("id = ") {
            id = v.trim().trim_matches('"').to_string();
        } else if line.starts_with("since = \"M1\"") {
            rows.push(std::mem::take(&mut id));
        }
    }
    rows
}

// ---- math, numeric methods, host functions, shims, the stack ----

/// The edge values of the math tests: the `FLOATS` of the other tests and the ones where a
/// rounding or a range reduction goes wrong.
fn math_floats() -> Vec<f64> {
    let mut v = FLOATS.to_vec();
    v.extend([
        0.1,
        -0.5,
        2.5,
        -2.5,
        1.5,
        710.0,
        -710.0,
        4503599627370496.0,
        0.49999999999999994,
        1e-300,
        -5e-324,
        f64::MAX,
        f64::MIN,
        std::f64::consts::PI,
    ]);
    v
}

fn floats1(vs: &[f64]) -> Vec<Vec<Arg>> {
    vs.iter().map(|&a| vec![Arg::Float(a)]).collect()
}

fn floats_pairs(vs: &[f64]) -> Vec<Vec<Arg>> {
    vs.iter()
        .flat_map(|&a| vs.iter().map(move |&b| vec![Arg::Float(a), Arg::Float(b)]))
        .collect()
}

/// Every `MathFn` (the `Op::Math` instruction, by its method form) is, compiled, the `libm`
/// function of the interpreter: same bits for every edge input, NaN payloads and signed zeros
/// included.
#[test]
fn every_math_op_is_the_libm_function_bit_for_bit() {
    use colibri_check::hir::MathFn;
    let mut src = String::new();
    for f in MathFn::ALL {
        let n = f.name();
        if f.arity() == 2 {
            src += &format!("fn f_{n}(x: float, y: float) -> float {{ return x.{n}(y) }}\n");
        } else {
            src += &format!("fn f_{n}(x: float) -> float {{ return x.{n}() }}\n");
        }
    }
    let roots: Vec<String> = MathFn::ALL
        .iter()
        .map(|f| format!("f_{}", f.name()))
        .collect();
    let roots: Vec<&str> = roots.iter().map(String::as_str).collect();
    let mut h = Harness::new(&src, &roots);
    let vs = math_floats();
    for f in MathFn::ALL {
        let name = format!("f_{}", f.name());
        let inputs = if f.arity() == 2 {
            floats_pairs(&vs)
        } else {
            floats1(&vs)
        };
        assert_eq!(check_all(&mut h, &name, &inputs), 0);
    }
    // Argument order of the binary ones: `y.atan2(x)` is `atan2(y, x)`.
    let a = h.check("f_atan2", &[Arg::Float(1.0), Arg::Float(2.0)]);
    let b = h.check("f_atan2", &[Arg::Float(2.0), Arg::Float(1.0)]);
    assert_ne!(a, b);
    // Nothing of it is inline: the object reaches `libm` only through the table.
    assert!(h.compiled.stack.bound >= super::RUNTIME_STACK);
}

/// The float methods: the rounding ones through the table (never Cranelift's own, which is a
/// libcall on the baseline), `sqrt` and `abs` as instructions, `min`/`max` by the rule of design 4,
/// `clamp` with its fault.
#[test]
fn float_methods_are_the_interpreters_bit_for_bit() {
    let src = r#"
fn f_abs(x: float) -> float { return x.abs() }
fn f_sqrt(x: float) -> float { return x.sqrt() }
fn f_floor(x: float) -> float { return x.floor() }
fn f_ceil(x: float) -> float { return x.ceil() }
fn f_round(x: float) -> float { return x.round() }
fn f_is_nan(x: float) -> bool { return x.is_nan() }
fn f_min(x: float, y: float) -> float { return x.min(y) }
fn f_max(x: float, y: float) -> float { return x.max(y) }
fn f_clamp(x: float, lo: float, hi: float) -> float { return x.clamp(lo, hi) }
"#;
    let mut h = Harness::new(
        src,
        &[
            "f_abs", "f_sqrt", "f_floor", "f_ceil", "f_round", "f_is_nan", "f_min", "f_max",
            "f_clamp",
        ],
    );
    let vs = math_floats();
    for f in [
        "f_abs", "f_sqrt", "f_floor", "f_ceil", "f_round", "f_is_nan",
    ] {
        assert_eq!(check_all(&mut h, f, &floats1(&vs)), 0, "{f}");
    }
    for f in ["f_min", "f_max"] {
        assert_eq!(check_all(&mut h, f, &floats_pairs(&vs)), 0, "{f}");
    }
    // Exact where Rust is: halves go away from zero, a zero keeps its sign.
    let bits = |o: Outcome| match o {
        Outcome::Float(b) => b,
        other => panic!("{other:?}"),
    };
    assert_eq!(
        bits(h.check("f_round", &[Arg::Float(2.5)])),
        3.0f64.to_bits()
    );
    assert_eq!(
        bits(h.check("f_round", &[Arg::Float(-2.5)])),
        (-3.0f64).to_bits()
    );
    assert_eq!(
        bits(h.check("f_floor", &[Arg::Float(-0.0)])),
        (-0.0f64).to_bits()
    );
    assert_eq!(
        bits(h.check("f_ceil", &[Arg::Float(-0.5)])),
        (-0.0f64).to_bits()
    );
    // `clamp` over a grid of ranges: the empty ones (and a NaN bound) are the `INTRINSIC` fault
    // in the interpreter's panic and in the record, on the same line.
    let mut faults = 0;
    for &x in &[0.0, -3.0, 7.5, f64::NAN, f64::INFINITY] {
        for &lo in &[-1.0, 0.0, 2.0, 5.0, f64::NAN, f64::NEG_INFINITY] {
            for &hi in &[-2.0, 0.0, 3.0, 6.0, f64::NAN, f64::INFINITY] {
                let args = [Arg::Float(x), Arg::Float(lo), Arg::Float(hi)];
                if let Outcome::Fault(o) = h.check("f_clamp", &args) {
                    assert_eq!(o.code, FAULT_INTRINSIC);
                    assert_eq!((o.function.as_str(), o.line), ("f_clamp", 10), "{args:?}");
                    faults += 1;
                }
            }
        }
    }
    assert!(faults > 20, "{faults}");
}

/// `min` and `max` of equal zeros: `-0.0` and `+0.0` in either order, in the interpreter and in
/// the compiled code (Rust's `f64::min` leaves it open), and a `nan` operand is ignored.
#[test]
fn min_and_max_of_equal_zeros_have_one_answer_in_both_tiers() {
    let src = r#"
fn f_min(x: float, y: float) -> float { return x.min(y) }
fn f_max(x: float, y: float) -> float { return x.max(y) }
"#;
    let mut h = Harness::new(src, &["f_min", "f_max"]);
    let (z, nz) = (0.0f64, -0.0f64);
    let out = |h: &mut Harness, f: &str, a: f64, b: f64| match h
        .check(f, &[Arg::Float(a), Arg::Float(b)])
    {
        Outcome::Float(bits) => bits,
        other => panic!("{other:?}"),
    };
    for (a, b) in [(z, nz), (nz, z), (nz, nz)] {
        assert_eq!(
            out(&mut h, "f_min", a, b),
            nz.to_bits(),
            "min({a:?}, {b:?})"
        );
    }
    assert_eq!(out(&mut h, "f_min", z, z), z.to_bits());
    for (a, b) in [(z, nz), (nz, z), (z, z)] {
        assert_eq!(out(&mut h, "f_max", a, b), z.to_bits(), "max({a:?}, {b:?})");
    }
    assert_eq!(out(&mut h, "f_max", nz, nz), nz.to_bits());
    for x in [1.0, -1.0, 0.0, -0.0, f64::INFINITY] {
        assert_eq!(out(&mut h, "f_min", f64::NAN, x), x.to_bits());
        assert_eq!(out(&mut h, "f_min", x, f64::NAN), x.to_bits());
        assert_eq!(out(&mut h, "f_max", f64::NAN, x), x.to_bits());
        assert_eq!(out(&mut h, "f_max", x, f64::NAN), x.to_bits());
    }
    assert!(f64::from_bits(out(&mut h, "f_min", f64::NAN, f64::NAN)).is_nan());
}

/// The wrappers of the table are the language's rule for `min` and `max`: the interpreter's
/// functions and the run-time ones are two copies of one expression and give one answer.
#[test]
fn the_table_wrappers_and_the_interpreters_functions_agree() {
    let vs = math_floats();
    for &x in &vs {
        for &y in &vs {
            let same = |a: f64, b: f64| a.to_bits() == b.to_bits();
            assert!(same(
                colibri_core::num::fmin(x, y),
                colibri_rt_abi::rt::rt_fmin(x, y)
            ));
            assert!(same(
                colibri_core::num::fmax(x, y),
                colibri_rt_abi::rt::rt_fmax(x, y)
            ));
        }
    }
}

/// The integer methods that are instructions: `abs` of the smallest `int` is the `OVERFLOW`
/// fault, an empty `clamp` range the `INTRINSIC` one, `wrapping_*` wraps.
#[test]
fn int_methods_and_their_faults_are_the_interpreters() {
    let src = r#"
fn i_abs(a: int) -> int {
    return a.abs()
}
fn i_min(a: int, b: int) -> int { return a.min(b) }
fn i_max(a: int, b: int) -> int { return a.max(b) }
fn i_clamp(a: int, b: int, c: int) -> int {
    return a.clamp(b, c)
}
fn i_wadd(a: int, b: int) -> int { return a.wrapping_add(b) }
fn i_wsub(a: int, b: int) -> int { return a.wrapping_sub(b) }
fn i_wmul(a: int, b: int) -> int { return a.wrapping_mul(b) }
"#;
    let mut h = Harness::new(
        src,
        &[
            "i_abs", "i_min", "i_max", "i_clamp", "i_wadd", "i_wsub", "i_wmul",
        ],
    );
    assert_eq!(check_all(&mut h, "i_abs", &ints1()), 1);
    for f in ["i_min", "i_max", "i_wadd", "i_wsub", "i_wmul"] {
        assert_eq!(check_all(&mut h, f, &ints2()), 0, "{f}");
    }
    let mut faults = 0;
    for &a in &INTS {
        for &b in &INTS {
            for &c in &[0, 1, -1, 50, i64::MAX, i64::MIN] {
                if let Outcome::Fault(o) =
                    h.check("i_clamp", &[Arg::Int(a), Arg::Int(b), Arg::Int(c)])
                {
                    assert_eq!(
                        (o.code, o.function.as_str(), o.line),
                        (FAULT_INTRINSIC, "i_clamp", 8)
                    );
                    faults += 1;
                }
            }
        }
    }
    assert!(faults > 100, "{faults}");
    let Outcome::Fault(o) = h.check("i_abs", &[Arg::Int(i64::MIN)]) else {
        panic!("no fault")
    };
    assert_eq!(
        (o.code, o.function.as_str(), o.line),
        (FAULT_OVERFLOW, "i_abs", 3)
    );
}

// ---- host shims ----

pub(super) mod shims {
    use super::*;
    use colibri_core::host::HostFault;

    pub const BODY: &str = "\
@realtime fn scale(x: float, k: int) -> float
@realtime fn is_big(x: float) -> bool
@realtime fn flip(b: bool) -> bool
@realtime fn halve(i: int) -> int
@realtime fn div_checked(a: int, b: int) -> int
@realtime fn boom(a: int) -> int
@realtime fn poke(a: int)
fn unmarked(a: int) -> int
";

    colibri_rt_abi::rt_shim! {
        pub fn scale(x: f64, k: i64) -> f64 { x * k as f64 + 0.25 }
    }
    pub extern "C" fn is_big(_io: *mut IoBlock, x: f64) -> bool {
        x > 100.0
    }
    pub extern "C" fn flip(_io: *mut IoBlock, b: bool) -> bool {
        !b
    }
    pub extern "C" fn halve(_io: *mut IoBlock, i: i64) -> i64 {
        i / 2
    }
    /// A shim that writes a fault on purpose, written by hand (`rt_shim!` bodies do not see the
    /// block).
    ///
    /// # Safety
    /// `io` points to a live block (the compiled caller passes its own).
    pub unsafe extern "C" fn div_checked(io: *mut IoBlock, a: i64, b: i64) -> i64 {
        if b == 0 {
            // SAFETY: the caller's promise, above.
            unsafe { (*io).fault.code = FAULT_DIV_ZERO };
            return 0;
        }
        a.wrapping_div(b)
    }
    colibri_rt_abi::rt_shim! {
        pub fn boom(a: i64) -> i64 {
            if a > 0 {
                std::panic::resume_unwind(Box::new("a shim of the test"));
            }
            a
        }
    }
    pub extern "C" fn poke(_io: *mut IoBlock, _a: i64) {}

    pub fn shim(ptr: *const (), params: &'static [ShimTy], ret: ShimTy) -> RtShim {
        RtShim { ptr, params, ret }
    }

    pub fn setup() -> Setup {
        use ShimTy::*;
        let imp = |f: fn(&[CoValue]) -> Result<CoValue, HostFault>| -> HostImpl {
            Rc::new(move |_m, _f, args| f(args))
        };
        Setup {
            host: Some(host_env(BODY)),
            impls: vec![
                (
                    "scale",
                    imp(|a| match (&a[0], &a[1]) {
                        (CoValue::Float(x), CoValue::Int(k)) => {
                            Ok(CoValue::Float(x * *k as f64 + 0.25))
                        }
                        _ => unreachable!(),
                    }),
                ),
                (
                    "is_big",
                    imp(|a| match &a[0] {
                        CoValue::Float(x) => Ok(CoValue::Bool(*x > 100.0)),
                        _ => unreachable!(),
                    }),
                ),
                (
                    "flip",
                    imp(|a| match &a[0] {
                        CoValue::Bool(b) => Ok(CoValue::Bool(!*b)),
                        _ => unreachable!(),
                    }),
                ),
                (
                    "halve",
                    imp(|a| match &a[0] {
                        CoValue::Int(i) => Ok(CoValue::Int(i / 2)),
                        _ => unreachable!(),
                    }),
                ),
                (
                    "div_checked",
                    imp(|a| match (&a[0], &a[1]) {
                        (CoValue::Int(_), CoValue::Int(0)) => {
                            Err(HostFault::Panic("division by zero".into()))
                        }
                        (CoValue::Int(a), CoValue::Int(b)) => Ok(CoValue::Int(a.wrapping_div(*b))),
                        _ => unreachable!(),
                    }),
                ),
                ("poke", imp(|_| Ok(CoValue::Unit))),
            ],
            shims: vec![
                ("scale", scale::shim()),
                ("is_big", shim(is_big as *const (), &[Float], Bool)),
                ("flip", shim(flip as *const (), &[Bool], Bool)),
                ("halve", shim(halve as *const (), &[Int], Int)),
                (
                    "div_checked",
                    shim(div_checked as *const (), &[Int, Int], Int),
                ),
                ("boom", boom::shim()),
                ("poke", shim(poke as *const (), &[Int], Unit)),
            ],
            options: Options::default(),
        }
    }
}

pub(super) const SHIM_SRC: &str = r#"
@realtime
fn f_scale(x: float, k: int) -> float {
    return scale(x, k)
}
@realtime
fn f_bools(x: float, b: bool) -> bool {
    return flip(is_big(x) == b)
}
@realtime
fn f_halve(i: int) -> int {
    poke(i)
    return halve(i) + halve(i + 1)
}
@realtime
fn f_div(a: int, b: int) -> int {
    return div_checked(a, b) + 1
}
@realtime
fn f_mid(a: int, b: int) -> int {
    let r = f_div(a, b)
    return r * 2
}
@realtime
fn f_top(a: int, b: int) -> int {
    return f_mid(a, b) + 5
}
@realtime
fn f_boom(a: int) -> int {
    return boom(a) + 1
}
@realtime
fn f_boom_up(a: int) -> int {
    let r = f_boom(a)
    return r + 7
}
"#;

#[test]
fn a_realtime_host_function_is_a_call_through_the_table_with_the_interpreters_result() {
    let setup = shims::setup();
    let mut h = Harness::build(
        &setup,
        SHIM_SRC,
        &["f_scale", "f_bools", "f_halve", "f_top"],
    )
    .unwrap_or_else(|e| panic!("{e}"));
    let uses: Vec<&str> = h.compiled.shims.iter().map(|s| s.name.as_str()).collect();
    for want in [
        "host.scale",
        "host.is_big",
        "host.flip",
        "host.halve",
        "host.poke",
        "host.div_checked",
    ] {
        assert!(uses.contains(&want), "{want} in {uses:?}");
    }
    assert!(
        h.compiled
            .shims
            .iter()
            .all(|s| s.slot >= colibri_rt_abi::slot::HOST)
    );
    for x in math_floats() {
        for k in [0i64, 1, -3, 1 << 40] {
            h.check("f_scale", &[Arg::Float(x), Arg::Int(k)]);
        }
        for b in [false, true] {
            h.check("f_bools", &[Arg::Float(x), Arg::Bool(b)]);
        }
    }
    for i in [0i64, 1, -1, 7, i64::MAX - 1, i64::MIN] {
        h.check("f_halve", &[Arg::Int(i)]);
    }
}

#[test]
fn a_fault_a_shim_writes_gets_the_function_and_the_line_of_the_call() {
    let setup = shims::setup();
    let mut h = Harness::build(&setup, SHIM_SRC, &["f_top"]).unwrap_or_else(|e| panic!("{e}"));
    let ok = h.check("f_top", &[Arg::Int(9), Arg::Int(3)]);
    assert_eq!(ok, Outcome::Int((9 / 3 + 1) * 2 + 5));
    let Outcome::Fault(o) = h.check("f_top", &[Arg::Int(9), Arg::Int(0)]) else {
        panic!("no fault")
    };
    assert_eq!((o.code, o.function.as_str()), (FAULT_DIV_ZERO, "f_div"));
    // The call is on the line of `return div_checked(a, b) + 1`.
    assert_eq!(
        SHIM_SRC.lines().nth(o.line as usize - 1).map(str::trim),
        Some("return div_checked(a, b) + 1")
    );
}

#[test]
fn a_panic_in_a_shim_is_a_fault_and_never_unwinds_into_compiled_frames() {
    let setup = shims::setup();
    let h = Harness::build(&setup, SHIM_SRC, &["f_boom_up"]).unwrap_or_else(|e| panic!("{e}"));
    let (out, io) = h.run_compiled("f_boom_up", &[Arg::Int(0)]);
    assert_eq!(out, Outcome::Int(1 + 7));
    assert_eq!(io.fault.code, FAULT_NONE);
    // The panic is caught by `guard` in the shim (this call returns, it does not unwind), the
    // code is `SHIM_PANIC` with the function and the line of the call, and the caller above
    // returns at once with the record untouched.
    let (out, io) = h.run_compiled("f_boom_up", &[Arg::Int(5)]);
    let Outcome::Fault(o) = out else {
        panic!("{out:?}")
    };
    assert_eq!((o.code, o.function.as_str()), (FAULT_SHIM_PANIC, "f_boom"));
    assert_eq!(
        SHIM_SRC.lines().nth(o.line as usize - 1).map(str::trim),
        Some("return boom(a) + 1")
    );
    assert_eq!(io.fault.code, FAULT_SHIM_PANIC);
}

#[test]
fn a_host_function_the_compiler_cannot_call_is_refused_with_its_name_and_the_reason() {
    let refuse = |body: &str, src: &str| -> String {
        let setup = Setup {
            host: Some(host_env(body)),
            ..Setup::default()
        };
        match Harness::build(&setup, src, &["f"]) {
            Err(e) => e.to_string(),
            Ok(_) => panic!("compiled: {src}"),
        }
    };
    // Not marked realtime: the checker's own pass refuses it before the compiler is asked, so
    // the program has to be one that the checker lets through: an unmarked caller is not
    // compiled, and a marked one cannot call it (see colibri-check). The compiler still checks.
    let m = refuse(
        "@realtime fn open(a: int) -> Rt\n@host class Rt {}\nimpl Rt {\n    @realtime fn level(self) -> float\n}\n",
        "@realtime\nfn f(a: int) -> float {\n    let r = open(a)\n    return r.level()\n}\n",
    );
    assert!(
        m.contains("`host.open`") && m.contains("a `Value::Host` is never"),
        "{m}"
    );
    let m = refuse(
        "@host class AudioIO {}\nimpl AudioIO {\n    @realtime fn frames(self) -> int\n}\n@realtime fn get() -> AudioIO\n",
        "@realtime\nfn f() -> int {\n    let io = get()\n    return io.frames()\n}\n",
    );
    assert!(m.contains("not yet") && m.contains("`clap` package"), "{m}");
    let m = refuse(
        "@realtime fn view(a: int) -> Slice[float]\n",
        "@realtime\nfn f(a: int) -> int {\n    let v = view(a)\n    return v.len()\n}\n",
    );
    assert!(
        m.contains("`host.view`") && m.contains("not yet built"),
        "{m}"
    );
}

/// Only the standard library's `math` (interface name `std.math`, which `Vm::module`, bindings and
/// their interfaces cannot take) is lowered by the compiler: a host module that is also called
/// `math`, with a realtime `floor` of the same signature, is a host function like any other, called
/// through its shim, whatever its body does.
#[test]
fn a_host_module_named_math_is_called_through_its_shim() {
    extern "C" fn floor_shim(_io: *mut IoBlock, x: f64) -> f64 {
        x + 0.5
    }
    let body = "@realtime fn floor(x: float) -> float\n";
    let text = format!("{}\n{body}", header_line("math", &body_hash(body), &[]));
    let setup = Setup {
        host: Some(HostEnv::from_text(&text).expect("the interface parses")),
        impls: vec![(
            "floor",
            Rc::new(|_m, _f, args: &[CoValue]| match args[0] {
                CoValue::Float(x) => Ok(CoValue::Float(x + 0.5)),
                _ => unreachable!(),
            }),
        )],
        shims: vec![(
            "floor",
            shims::shim(floor_shim as *const (), &[ShimTy::Float], ShimTy::Float),
        )],
        ..Setup::default()
    };
    let src = "import math\n@realtime\nfn f(x: float) -> float {\n    return math.floor(x)\n}\n";
    let mut h = Harness::build(&setup, src, &["f"]).unwrap_or_else(|e| panic!("{e}"));
    let names: Vec<&str> = h.compiled.shims.iter().map(|s| s.name.as_str()).collect();
    assert_eq!(names, ["math.floor"]);
    assert_eq!(
        h.check("f", &[Arg::Float(2.25)]),
        Outcome::Float(2.75f64.to_bits())
    );
}

#[test]
fn a_table_without_the_shim_or_with_another_signature_is_refused() {
    use colibri_rt_abi::rt::TableError;
    let setup = shims::setup();
    let h = Harness::build(&setup, SHIM_SRC, &["f_scale"]).unwrap_or_else(|e| panic!("{e}"));
    let none = |_: &str| None;
    assert!(matches!(
        super::build_table(&h.compiled, &none),
        Err(TableError::Missing(_))
    ));
    let wrong = |_: &str| {
        Some(shims::shim(
            shims::halve as *const (),
            &[ShimTy::Int],
            ShimTy::Int,
        ))
    };
    assert!(matches!(
        super::build_table(&h.compiled, &wrong),
        Err(TableError::Signature { .. })
    ));
}

// ---- the stack ----

/// `n` values that are all live at the end (each from a call, which the optimiser does not move to
/// its use): the function's frame is at least `8 * n` bytes of
/// spills, more than the page the probes step by when `n` is over 512.
fn wide_function(name: &str, n: usize) -> String {
    let mut s = format!(
        "@realtime\nfn {name}_one(x: float) -> float {{\n    return x * 1.5\n}}\n@realtime\nfn {name}(x: float) -> float {{\n"
    );
    for i in 0..n {
        s.push_str(&format!("    let v{i} = {name}_one(x + {i}.25)\n"));
    }
    s.push_str("    let a1 = v0 + v1\n");
    for i in 2..n {
        s.push_str(&format!("    let a{i} = a{} + v{i}\n", i - 1));
    }
    s.push_str(&format!("    return a{}\n}}\n", n - 1));
    s
}

fn frame_of(h: &Harness, name: &str) -> u64 {
    let id = h.program.fn_by_name(name).expect("a function");
    h.compiled
        .stack
        .frames
        .iter()
        .find(|(f, _)| *f == id)
        .unwrap_or_else(|| panic!("no frame for {name}"))
        .1
}

/// The bytes of stack that `f` uses, measured by painting a fresh stack of its own (on Unix a
/// coroutine's stack is plain mapped memory down to its guard page) and finding the deepest byte
/// that changed. The coroutine's own entry frames are counted too, so this is an upper bound.
#[cfg(unix)]
fn stack_used(f: impl FnOnce() + 'static) -> u64 {
    use corosensei::stack::{DefaultStack, Stack};
    use corosensei::{Coroutine, CoroutineResult, Yielder};
    const PAINT: u8 = 0xa5;
    // A whole number of pages: `DefaultStack` maps exactly this much under `base`, writable, with
    // its guard page below (which `limit()` includes).
    const SIZE: usize = 256 * 1024;
    let stack = DefaultStack::new(SIZE).expect("a stack");
    let base = stack.base().get();
    let limit = base - SIZE;
    // SAFETY: the stack is this function's, nothing runs on it yet, and all of it from `limit` to
    // `base` is mapped and writable.
    unsafe { std::ptr::write_bytes(limit as *mut u8, PAINT, base - limit) };
    let mut co = Coroutine::with_stack(stack, move |_: &Yielder<(), ()>, ()| f());
    assert!(matches!(co.resume(()), CoroutineResult::Return(())));
    let stack = co.into_stack();
    // SAFETY: the coroutine has finished, so the stack is this function's again, and every byte
    // of it was painted above (or written since).
    let bytes = unsafe { std::slice::from_raw_parts(limit as *const u8, base - limit) };
    let untouched = bytes
        .iter()
        .position(|b| *b != PAINT)
        .unwrap_or(bytes.len());
    drop(stack);
    (base - limit - untouched) as u64
}

/// The stack the run-time functions of the table use (design 7.4.8: the bound adds
/// `RUNTIME_STACK` under a frame that calls the table): each math wrapper over inputs that take
/// `libm` down its deepest paths (the large-argument reduction of `sin`, the subnormals of `pow`),
/// `rt_gcd`, the buffer kernels (row 8), and the shim guard with a body that returns and one
/// that panics (the unwinder; a panic hook runs on top of that and is the embedder's, row 11). The allowance is at least
/// twice the largest, measured in a debug build, whose frames are larger than a release build's.
#[cfg(unix)]
#[test]
fn the_run_time_functions_use_at_most_half_their_stack_allowance() {
    use colibri_rt_abi::rt;
    let mut xs: Vec<f64> = math_floats();
    xs.extend([
        1e22,
        1e300,
        -1e300,
        2f64.powi(1000),
        std::f64::consts::FRAC_PI_2,
        3.0e15,
        0.7,
        709.7,
        -745.1,
        1e-310,
    ]);
    type Unary = extern "C" fn(f64) -> f64;
    type Binary = extern "C" fn(f64, f64) -> f64;
    let unary: [(&str, Unary); 20] = [
        ("sin", rt::rt_sin),
        ("cos", rt::rt_cos),
        ("tan", rt::rt_tan),
        ("asin", rt::rt_asin),
        ("acos", rt::rt_acos),
        ("atan", rt::rt_atan),
        ("sinh", rt::rt_sinh),
        ("cosh", rt::rt_cosh),
        ("tanh", rt::rt_tanh),
        ("exp", rt::rt_exp),
        ("exp2", rt::rt_exp2),
        ("ln", rt::rt_ln),
        ("log2", rt::rt_log2),
        ("log10", rt::rt_log10),
        ("cbrt", rt::rt_cbrt),
        ("trunc", rt::rt_trunc),
        ("floor", rt::rt_floor),
        ("ceil", rt::rt_ceil),
        ("nearest", rt::rt_nearest),
        ("round", rt::rt_round),
    ];
    let binary: [(&str, Binary); 6] = [
        ("atan2", rt::rt_atan2),
        ("pow", rt::rt_pow),
        ("hypot", rt::rt_hypot),
        ("log", rt::rt_log),
        ("fmin", rt::rt_fmin),
        ("fmax", rt::rt_fmax),
    ];
    let mut all: Vec<(&str, u64)> = Vec::new();
    for (name, f) in unary {
        let xs = xs.clone();
        all.push((
            name,
            stack_used(move || {
                for x in xs {
                    std::hint::black_box(f(std::hint::black_box(x)));
                }
            }),
        ));
    }
    for (name, f) in binary {
        let xs = xs.clone();
        all.push((
            name,
            stack_used(move || {
                for &x in &xs {
                    for &y in &xs {
                        std::hint::black_box(f(std::hint::black_box(x), y));
                    }
                }
            }),
        ));
    }
    all.push((
        "gcd",
        stack_used(|| {
            let mut io = IoBlock::empty();
            for (a, b) in [(i64::MIN, 0), (i64::MAX, i64::MAX - 1), (12, -18)] {
                // SAFETY: `io` is a live block, used by this coroutine only.
                std::hint::black_box(unsafe { rt::rt_gcd(&mut io, a, b) });
            }
        }),
    ));
    all.push((
        "guard",
        stack_used(|| {
            let mut io = IoBlock::empty();
            // SAFETY: as above.
            std::hint::black_box(unsafe { rt::guard(&mut io, 0i64, || std::hint::black_box(7)) });
        }),
    ));
    all.push((
        "guard of a panic",
        stack_used(|| {
            let mut io = IoBlock::empty();
            // SAFETY: as above.
            let r = unsafe {
                rt::guard(&mut io, -1i64, || -> i64 {
                    std::panic::resume_unwind(Box::new("a shim of the test"))
                })
            };
            assert_eq!((r, io.fault.code), (-1, FAULT_SHIM_PANIC));
        }),
    ));
    // The buffer kernels (row 8), over every element kind and every path: long views (the
    // vectorized loops, `memset`, `memmove`), a view onto itself, partly overlapping views, and
    // the faults (two lengths, a kind an operation does not have).
    let mut words = vec![0u64; 2 * 4096 + 16];
    all.push((
        "buffer kernels",
        stack_used(move || {
            use colibri_rt_abi::{ELEM_F32, ELEM_F64, ELEM_I32, ELEM_I64, ELEM_U8};
            let mut io = IoBlock::empty();
            let base = words.as_mut_ptr().cast::<u8>();
            let n = 4096u64;
            for elem in [ELEM_F32, ELEM_F64, ELEM_I32, ELEM_I64, ELEM_U8] {
                // SAFETY: `words` holds 2 * 4096 + 16 words, so every view below (at most 4096
                // elements of at most 8 bytes, starting at most 4096 + 8 words in) lies inside
                // it; the kernels take raw pointers, so the overlaps are allowed; `io` is live.
                unsafe {
                    let (d, s) = (base, base.add(n as usize * 8).cast_const());
                    let shifted = base.add(24).cast_const();
                    rt::rt_buf_fill(&mut io, d, n, elem, 0x3ff0_0000_0000_0000);
                    rt::rt_buf_copy(&mut io, d, n, s, n, elem);
                    rt::rt_buf_copy(&mut io, d, n, shifted, n, elem);
                    rt::rt_buf_copy(&mut io, d, n, s, n - 1, elem);
                    for k in [0.5, f64::NAN] {
                        rt::rt_buf_scale(&mut io, d, n, elem, k);
                        rt::rt_buf_add_from(&mut io, d, n, s, n, elem, k);
                        rt::rt_buf_add_from(&mut io, d, n, d.cast_const(), n, elem, k);
                        rt::rt_buf_add_from(&mut io, d, n, shifted, n, elem, k);
                        rt::rt_buf_scale_from(&mut io, d, n, s, n, elem, k);
                        rt::rt_buf_scale_from(&mut io, d, n, d.cast_const(), n, elem, k);
                        rt::rt_buf_scale_from(&mut io, d, n, shifted, n, elem, k);
                        rt::rt_buf_add_from(&mut io, d, n, s, 1, elem, k);
                    }
                }
                std::hint::black_box(&mut io);
            }
        }),
    ));
    // The coroutine's entry alone, to read the numbers by.
    let empty = stack_used(|| {});
    let (name, most) = all
        .iter()
        .copied()
        .max_by_key(|(_, n)| *n)
        .expect("measured");
    use std::io::Write;
    let _ = writeln!(
        std::io::stderr(),
        "run-time stack (bytes, the coroutine's entry {empty} included): {all:?}"
    );
    assert!(
        2 * most <= super::RUNTIME_STACK,
        "`{name}` uses {most} bytes of stack, over half of RUNTIME_STACK ({})",
        super::RUNTIME_STACK
    );
}

#[test]
fn a_frame_over_a_page_is_probed_inline_and_computes_the_same() {
    let src = wide_function("wide", 700);
    let mut h = Harness::new(&src, &["wide"]);
    assert!(frame_of(&h, "wide") > 4096, "{}", frame_of(&h, "wide"));
    for x in [0.0, 1.0, -2.5, 1e300, f64::NAN] {
        h.check("wide", &[Arg::Float(x)]);
    }
}

#[test]
fn the_stack_bound_is_the_deepest_path_of_frames_plus_what_the_table_needs() {
    let src = format!(
        "{}{}",
        wide_function("big", 600),
        r#"
@realtime
fn leaf(x: float) -> float {
    return x * 2.0
}
@realtime
fn mid(x: float) -> float {
    return leaf(x) + leaf(x + 1.0)
}
@realtime
fn rounds(x: float) -> float {
    return x.floor() + mid(x)
}
@realtime
fn top(x: float) -> float {
    return mid(x) + big(x)
}
@realtime
fn top2(x: float) -> float {
    return rounds(x) + leaf(x)
}
"#
    );
    let h = Harness::new(&src, &["top", "top2"]);
    let f = |n: &str| frame_of(&h, n);
    let bound_of = |n: &str| {
        let id = h.program.fn_by_name(n).expect("a function");
        h.compiled
            .stack
            .roots
            .iter()
            .find(|(r, _)| *r == id)
            .expect("a root")
            .1
    };
    // `top` calls `mid` -> `leaf` and `big`: the deeper of the two paths, no table in it.
    let deepest = f("top") + (f("mid") + f("leaf")).max(f("big") + f("big_one"));
    assert_eq!(bound_of("top"), deepest);
    // `rounds` calls the table (`floor`): the run-time functions below its frame are counted,
    // and the path through `mid` is shorter than that allowance.
    let below = (f("mid") + f("leaf")).max(super::RUNTIME_STACK);
    assert_eq!(bound_of("top2"), f("top2") + f("rounds") + below);
    assert_eq!(
        h.compiled.stack.bound,
        bound_of("top").max(bound_of("top2"))
    );
    assert!(h.compiled.stack.largest_frame >= f("big"));
}

#[test]
fn a_bound_over_the_limit_is_a_build_error_naming_the_function() {
    let src = format!(
        "{}{}",
        wide_function("big", 600),
        "@realtime\nfn top(x: float) -> float {\n    return big(x)\n}\n"
    );
    let ok = Harness::try_new(&src, &["top"]).expect("under the default limit");
    let bound = ok.compiled.stack.bound;
    let setup = Setup {
        options: Options {
            stack_limit: bound - 1,
            ..Options::default()
        },
        ..Setup::default()
    };
    match Harness::build(&setup, &src, &["top"]) {
        Err(Error::Stack {
            function,
            bound: b,
            limit,
        }) => {
            assert_eq!((function.as_str(), b, limit), ("top", bound, bound - 1));
        }
        Err(other) => panic!("{other}"),
        Ok(_) => panic!("compiled over the limit"),
    }
    let setup = Setup {
        options: Options {
            stack_limit: bound,
            ..Options::default()
        },
        ..Setup::default()
    };
    assert!(Harness::build(&setup, &src, &["top"]).is_ok());
}

thread_local! {
    static PROBE: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

extern "C" fn probe(_io: *mut IoBlock, _a: i64) {
    let here = 0u8;
    PROBE.with(|p| p.set(std::hint::black_box(&here) as *const u8 as usize));
}

#[test]
fn the_stack_a_run_uses_is_between_the_frames_and_the_bound() {
    // `big` has 600 values live (a few KiB of spills) when it calls the shim, which records the
    // stack pointer of its frame.
    let big = wide_function("big", 600)
        .replace(
            "fn big(x: float) -> float {",
            "fn big(x: float, a: int) -> float {",
        )
        .replace(
            "    let a1 = v0 + v1\n",
            "    poke(a)\n    let a1 = v0 + v1\n",
        );
    let src = format!(
        "{big}{}",
        r#"
@realtime
fn mid(x: float, a: int) -> float {
    return big(x, a) + 1.0
}
@realtime
fn top(x: float, a: int) -> float {
    return mid(x, a) * 2.0
}
@realtime
fn shallow(a: int) -> int {
    poke(a)
    return a
}
"#
    );
    let mut setup = shims::setup();
    setup.shims = vec![(
        "poke",
        shims::shim(probe as *const (), &[ShimTy::Int], ShimTy::Unit),
    )];
    let h = Harness::build(&setup, &src, &["top", "shallow"]).unwrap_or_else(|e| panic!("{e}"));
    // What the test's own calls (`run_compiled` and the call shim) put between `before` and the
    // first compiled frame is measured with a function that calls the shim and nothing else.
    let measure = |name: &str, args: &[Arg]| -> u64 {
        let before = 0u8;
        let start = std::hint::black_box(&before) as *const u8 as usize;
        let (out, _) = h.run_compiled(name, args);
        assert!(!matches!(out, Outcome::Fault(_)), "{out:?}");
        (start - PROBE.with(|p| p.get())) as u64
    };
    let overhead = measure("shallow", &[Arg::Int(0)]) - frame_of(&h, "shallow");
    let used = measure("top", &[Arg::Float(1.0), Arg::Int(0)]);
    let frames = ["top", "mid", "big"]
        .map(|n| frame_of(&h, n))
        .iter()
        .sum::<u64>();
    let bound = h.compiled.stack.bound;
    // The run really went deep (the spills of 600 values), the frames the compiler reports are
    // what it used (to the alignment of the frames), and the bound is above it.
    assert!(used > 4096, "used {used}");
    assert!(
        used.abs_diff(frames + overhead) <= 64,
        "used {used}, frames {frames}, overhead {overhead}"
    );
    assert!(used <= bound + overhead, "used {used}, bound {bound}");
}

#[test]
fn a_module_without_inline_probes_is_refused() {
    for flags in [
        &[
            ("enable_probestack", "false"),
            ("probestack_strategy", "inline"),
        ][..],
        &[
            ("enable_probestack", "true"),
            ("probestack_strategy", "outline"),
        ][..],
    ] {
        let mut module = module_with(flags);
        let program = crate::source::check_source("fn main() {}\n")
            .expect("checks")
            .0;
        let r = compile_with(&mut module, &program, &[], &|_| 0, &Options::default());
        let Err(Error::Backend(m)) = r else {
            panic!("compiled with {flags:?}")
        };
        assert!(m.contains("probestack"), "{m}");
    }
}

// ---- no symbol outside the module ----

/// The machine code of a function with a frame of `bytes`, compiled by `module`.
fn big_frame_code(module: &mut JITModule, bytes: u32) -> cranelift_codegen::Context {
    use cranelift_codegen::ir::types::I64;
    use cranelift_codegen::ir::{
        AbiParam, InstBuilder, StackSlotData, StackSlotKind, UserFuncName,
    };
    use cranelift_frontend::{FunctionBuilder, FunctionBuilderContext};
    use cranelift_module::{Linkage, Module};
    let mut sig = module.make_signature();
    sig.params.push(AbiParam::new(I64));
    let id = module
        .declare_function("big_frame", Linkage::Export, &sig)
        .expect("declares");
    let mut ctx = module.make_context();
    ctx.func.signature = sig;
    ctx.func.name = UserFuncName::user(0, id.as_u32());
    let mut fbc = FunctionBuilderContext::new();
    let mut b = FunctionBuilder::new(&mut ctx.func, &mut fbc);
    let entry = b.create_block();
    b.append_block_params_for_function_params(entry);
    b.switch_to_block(entry);
    let slot = b.create_sized_stack_slot(StackSlotData::new(StackSlotKind::ExplicitSlot, bytes, 4));
    let p = b.block_params(entry)[0];
    b.ins().stack_store(I64, p, slot, 0);
    b.ins().return_(&[]);
    b.seal_all_blocks();
    b.finalize(module.isa().frontend_config());
    module.define_function(id, &mut ctx).expect("defines");
    ctx
}

#[test]
fn a_frame_that_needs_a_probe_function_is_a_symbol_the_check_refuses() {
    // The control: with the outline strategy a large frame calls the probe function, which the
    // object would not define (7.4.5). Only on x86-64: Cranelift's aarch64 backend has no outline
    // probe and panics when asked for one (`compile` refuses the flags before that). With the
    // required flags the same code has no call, on every target.
    if cfg!(target_arch = "x86_64") {
        let mut outline = module_with(&[
            ("enable_probestack", "true"),
            ("probestack_strategy", "outline"),
        ]);
        let ctx = big_frame_code(&mut outline, 64 * 1024);
        match super::check_symbols("big_frame", &ctx, &|_| true) {
            Err(Error::Backend(m)) => assert!(
                m.contains("big_frame") && m.contains("outside the compiled functions"),
                "{m}"
            ),
            other => panic!("{other:?}"),
        }
    }
    let mut inline = jit_module();
    let ctx = big_frame_code(&mut inline, 64 * 1024);
    super::check_symbols("big_frame", &ctx, &|_| true).expect("inline probes name no symbol");
}

/// The machine code of `caller`, which calls `callee`, declared in `module` with `linkage`, and
/// the ids of the two.
fn caller_code(
    module: &mut JITModule,
    linkage: cranelift_module::Linkage,
) -> (
    cranelift_codegen::Context,
    cranelift_module::FuncId,
    cranelift_module::FuncId,
) {
    use cranelift_codegen::ir::{InstBuilder, UserFuncName};
    use cranelift_frontend::{FunctionBuilder, FunctionBuilderContext};
    use cranelift_module::{Linkage, Module};
    let sig = module.make_signature();
    let callee = module
        .declare_function("callee", linkage, &sig)
        .expect("declares");
    let caller = module
        .declare_function("caller", Linkage::Export, &sig)
        .expect("declares");
    let mut ctx = module.make_context();
    ctx.func.signature = sig;
    ctx.func.name = UserFuncName::user(0, caller.as_u32());
    let mut fbc = FunctionBuilderContext::new();
    let mut b = FunctionBuilder::new(&mut ctx.func, &mut fbc);
    let entry = b.create_block();
    b.switch_to_block(entry);
    let f = module.declare_func_in_func(callee, b.func);
    b.ins().call(f, &[]);
    b.ins().return_(&[]);
    b.seal_all_blocks();
    b.finalize(module.isa().frontend_config());
    module.define_function(caller, &mut ctx).expect("defines");
    (ctx, caller, callee)
}

/// A call of a function the module imports is a symbol the object does not define, though
/// Cranelift names it like a function of the module: only the compiled functions pass.
#[test]
fn a_call_of_an_imported_function_is_a_symbol_the_check_refuses() {
    use cranelift_module::Linkage;
    let mut module = jit_module();
    let (ctx, caller, callee) = caller_code(&mut module, Linkage::Import);
    let own = |id| id == caller;
    match super::check_symbols("caller", &ctx, &own) {
        Err(Error::Backend(m)) => assert!(m.contains("outside the compiled functions"), "{m}"),
        other => panic!("{other:?}"),
    }
    // The same call of a function that is compiled into the module passes.
    let own = |id| id == caller || id == callee;
    super::check_symbols("caller", &ctx, &own).expect("a call between compiled functions");
}

#[test]
fn compiled_math_and_shims_name_no_symbol_but_the_functions_of_the_module() {
    // Every math form, the rounding ones included, on the baseline ISA; `compile` runs the
    // check on every function, so a libcall (`floor` without SSE4.1, `fma`, `memcpy`) would be
    // an error here. What it declares is the module's own functions, all of them `Export`.
    use colibri_check::hir::MathFn;
    let mut src = String::from(
        "@realtime\nfn all(x: float, y: float) -> float {\n    let r0 = x.floor() + x.ceil() + x.round() + x.sqrt() + x.abs()\n    let r1 = x.min(y) + x.max(y) + x.clamp(-1.0, 1.0)\n",
    );
    for (k, f) in MathFn::ALL.iter().enumerate() {
        let n = f.name();
        if f.arity() == 2 {
            src += &format!("    let m{k} = x.{n}(y)\n");
        } else {
            src += &format!("    let m{k} = x.{n}()\n");
        }
    }
    src += "    return r0 + r1";
    for k in 0..MathFn::ALL.len() {
        src += &format!(" + m{k}");
    }
    src += "\n}\n";
    let src = src.as_str();
    let h = Harness::try_new(src, &["all"]);
    let h = h.unwrap_or_else(|e| panic!("{e}"));
    assert_eq!(h.compiled.functions.len(), 1);
}

/// The functions of `math` the compiler lowers (design 7.4.5): the list `colibri-std` pins as the
/// realtime ones of the module, and the names `host::MathHost` knows.
#[test]
fn the_math_host_functions_the_compiler_lowers_are_the_pinned_twenty_one() {
    let want = [
        "sqrt",
        "floor",
        "ceil",
        "round",
        "fract",
        "radians",
        "degrees",
        "signf",
        "log",
        "lerp",
        "is_nan",
        "is_finite",
        "clampf",
        "min",
        "max",
        "clamp",
        "abs",
        "sign",
        "floor_div",
        "floor_mod",
        "gcd",
    ];
    assert_eq!(super::MATH_HOST_FNS, want);
    for name in want {
        assert!(super::host::MathHost::from_name(name).is_some(), "{name}");
    }
    assert_eq!(super::host::MathHost::ALL.len(), want.len());
}

/// Every M1 row is either lowered by this part, with the differential test of this file that
/// runs its form (named here, and checked to exist), or waits for a later row of the plan. A new
/// M1 row, or one that moves, fails here until it is placed.
#[test]
fn every_m1_row_is_covered_or_waits_for_a_named_row() {
    let covered = [
        (
            "buffer_index_read_write_len",
            "row_buffer_index_read_write_len",
        ),
        (
            "buffer_narrow_element_types",
            "row_buffer_narrow_element_types",
        ),
        ("buffer_bulk_operations", "row_buffer_bulk_operations"),
        (
            "buffer_in_a_field_and_a_list",
            "row_buffer_in_a_field_and_a_list",
        ),
        (
            "slice_index_read_write_len",
            "row_slice_index_read_write_len",
        ),
        (
            "slice_narrow_element_types",
            "row_slice_narrow_element_types",
        ),
        ("slice_bulk_operations", "row_slice_bulk_operations"),
        ("scalar_control_flow", "row_scalar_control_flow"),
        ("match_bool", "row_match_on_bools_and_ints"),
        (
            "return_early",
            "row_return_early_and_calls_between_compiled_functions",
        ),
        (
            "for_range",
            "row_for_range_with_a_bound_that_is_not_a_constant",
        ),
        (
            "if_and_block_as_values_logic",
            "row_if_and_block_as_values_unary_and_logic",
        ),
        (
            "class_field_read_and_scalar_write",
            "row_class_fields_read_and_scalar_write_inline_and_in_a_block",
        ),
        (
            "list_index_read_and_scalar_write",
            "row_list_index_through_a_field_and_an_object_in_a_field",
        ),
        (
            "call_of_a_function",
            "row_return_early_and_calls_between_compiled_functions",
        ),
        ("call_of_a_class_method", "row_call_of_a_class_method"),
        (
            "num_method_wrapping",
            "int_methods_and_their_faults_are_the_interpreters",
        ),
        (
            "num_method_int_abs_min_max",
            "int_methods_and_their_faults_are_the_interpreters",
        ),
        (
            "num_method_float_clamp",
            "float_methods_are_the_interpreters_bit_for_bit",
        ),
        (
            "num_method_float_sqrt_floor",
            "float_methods_are_the_interpreters_bit_for_bit",
        ),
        (
            "math_ops_unary",
            "every_math_op_is_the_libm_function_bit_for_bit",
        ),
        (
            "math_ops_binary",
            "every_math_op_is_the_libm_function_bit_for_bit",
        ),
        (
            "call_host_function_scalar",
            "a_realtime_host_function_is_a_call_through_the_table_with_the_interpreters_result",
        ),
        // Row 9: the conversions, the faults, the budget.
        (
            "convert_int_to_float",
            "every_conversion_of_the_allow_list_is_the_interpreters",
        ),
        (
            "convert_float_to_int",
            "float_to_int_truncates_toward_zero_and_faults_at_the_edges",
        ),
        (
            "panic_with_a_literal_not_taken",
            "a_passing_assert_and_a_panic_not_taken_change_nothing",
        ),
        (
            "assert_with_a_literal_message",
            "a_passing_assert_and_a_panic_not_taken_change_nothing",
        ),
        (
            "num_method_saturating_and_pow",
            "pow_is_the_interpreters_with_its_two_faults",
        ),
        // Row 7c part 2: the `Atomic` and `ParamValues` handles.
        (
            "atomic_load_store_swap",
            "row_atomic_load_store_swap_is_the_interpreters",
        ),
        (
            "atomic_fetch_add_compare_exchange",
            "row_atomic_fetch_add_and_compare_exchange_are_the_interpreters",
        ),
        (
            "param_values_get_set_len",
            "row_param_values_get_set_len_are_the_interpreters_with_the_bounds_fault",
        ),
        (
            "sync_handles_in_a_field",
            "row_sync_handles_in_a_field_and_a_list_are_the_interpreters",
        ),
    ];
    let files = [
        include_str!("tests.rs"),
        include_str!("tests_buf.rs"),
        include_str!("tests_num.rs"),
        include_str!("tests_sync.rs"),
    ];
    for (row, test) in covered {
        let found = files.iter().any(|file| {
            file.find(&format!("\nfn {test}() {{"))
                .is_some_and(|at| file[..at].trim_end().ends_with("#[test]"))
        });
        assert!(
            found,
            "row {row}: no test `{test}` in the files of the tests"
        );
    }
    let waits = [
        // 7 part 2: the const table.
        "let_of_a_reference_type",
        // `math` host functions: `colibri-std/tests/math_compiled.rs` (the compiler lowers them by
        // name, which only the runtime's program has).
        "math_module_functions",
        "math_module_functions_that_check_their_arguments",
        "f32_widens_to_float",
    ];
    let mut want = m1_rows();
    want.sort();
    let mut have: Vec<String> = covered
        .iter()
        .map(|(row, _)| *row)
        .chain(waits)
        .map(str::to_string)
        .collect();
    have.sort();
    assert_eq!(have, want);
}

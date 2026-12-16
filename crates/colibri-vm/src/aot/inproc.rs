//! Compiled code run in this process, on the arguments of an interpreted call, and compared with
//! it (real-time design 3.6 and 7.6): the second half of `colibri test --realtime`.
//!
//! A [`Native`] is one `@realtime` function compiled with its call graph into an in-process module
//! (a development configuration: nothing shipped makes executable memory, design 7.7), with the
//! options `colibri build-rt` uses by default. It is run on a *copy* of the arguments the test
//! gave the interpreter, with the budget the compiled entry records, and [`Native::judge`] compares
//! what the two did: the result bit for bit, a fault (function, line and the code the message
//! stands for) and the contents of every buffer argument afterwards.
//!
//! **What can be compared.** The arguments must be what a copy can be made of without the
//! activation walk: an `int`, a `float`, a `bool`, a `Buffer` or a view of one. Any other
//! parameter (an object, a list, a handle) and a function that reads module values through the
//! const table need the ownership walk and frozen private copies of the graph (design 8.3), which
//! the test runner does not make in this part: [`Native::prepare`] says so and the call is
//! reported as interpreter only, not failed. The same for a function that calls a host function
//! this process has no C-ABI shim for.

use std::rc::Rc;

use cranelift_jit::JITModule;

use colibri_check::hir::{FnId, Program};
use colibri_check::types::{IntTy, Ty, is_buffer_family};
use colibri_core::buf::{BufObj, ElemKind};
use colibri_core::value::Value;
use colibri_rt_abi::rt::RtTableBuf;
use colibri_rt_abi::{FAULT_BUDGET, FAULT_NONE, Fault, IoBlock, fault_name};
use colibri_syntax::Span;

use super::harness::{define_trampoline, fault_code, jit_module, view_words};
use super::{Compiled, Error, Options, build_table_with, compile_with};

/// The options `colibri build-rt` uses when it is given none: the budget on, the vectorizer on, the
/// default policy.
pub fn default_options() -> Options {
    Options::default()
}

/// The text of a compile error as `colibri build-rt` prints it (after `error: `).
pub fn describe(e: &Error) -> String {
    match e {
        Error::Refused(r) => format!("not compilable: {r}"),
        other => other.to_string(),
    }
}

/// One function compiled in this process.
pub struct Native {
    // Keeps the code alive.
    _module: JITModule,
    compiled: Compiled,
    table: RtTableBuf,
    entry: *const u8,
    root: FnId,
    params: Vec<Ty>,
    ret: Ty,
    name: String,
    fn_names: Vec<String>,
    budget: i64,
}

/// What building a [`Native`] came to.
pub enum Built {
    /// The function compiled and can be run.
    Ready(Box<Native>),
    /// It compiled, but this process cannot run it on a copy of its arguments: the reason.
    InterpreterOnly(String),
}

/// What the interpreter did, as [`Native::judge`] takes it.
pub enum Interp<'a> {
    /// It returned this value.
    Returned(&'a Value),
    /// It panicked: the message, and the function and line of the frame that faulted.
    Panicked {
        message: &'a str,
        function: &'a str,
        line: u32,
    },
}

/// The arguments of one call in the form the compiled function takes them, with copies of the
/// buffers (the compiled run writes to the copies; a buffer given twice has one copy).
pub struct Case {
    words: Vec<u64>,
    /// The buffers the test gave and their copies, in the order of the parameters.
    buffers: Vec<(Rc<BufObj>, Rc<BufObj>)>,
}

impl Native {
    /// Compiles `root` and everything it calls, with the options `build-rt` uses by default.
    /// `Err` is a build error as `build-rt` says it: the function does not compile.
    pub fn build(
        program: &Program,
        root: FnId,
        line_of: &dyn Fn(Span) -> u32,
    ) -> Result<Built, String> {
        Native::build_with(program, root, line_of, &default_options())
    }

    /// [`Native::build`] with the options of the compiler given (the budget policy, or a
    /// defect to inject in a test).
    pub fn build_with(
        program: &Program,
        root: FnId,
        line_of: &dyn Fn(Span) -> u32,
        options: &Options,
    ) -> Result<Built, String> {
        let mut module = jit_module();
        let compiled = compile_with(&mut module, program, &[root], line_of, options)
            .map_err(|e| describe(&e))?;
        let def = &program.fns[root.0 as usize];
        if !compiled.consts.is_empty() {
            return Ok(Built::InterpreterOnly(format!(
                "it reads module values through the const table ({} of them), which needs the activation of design 8.3",
                compiled.consts.len()
            )));
        }
        for p in &def.sig.params {
            if let Some(why) = unsupported(p) {
                return Ok(Built::InterpreterOnly(why));
            }
        }
        if !matches!(
            def.sig.ret,
            Ty::Unit | Ty::Float | Ty::Bool | Ty::Int(IntTy::I64)
        ) {
            return Ok(Built::InterpreterOnly(format!(
                "it returns a `{}`, which the comparison cannot read",
                show(&def.sig.ret)
            )));
        }
        let table = match build_table_with(&compiled, &|_| None, None) {
            Ok(t) => t,
            Err(e) => {
                return Ok(Built::InterpreterOnly(format!(
                    "it calls a host function this process has no shim for ({e:?})"
                )));
            }
        };
        let lowered = compiled
            .functions
            .iter()
            .find(|l| l.fn_id == root)
            .ok_or_else(|| format!("{} was not compiled", def.name))?;
        let (func, symbol) = (lowered.func, lowered.symbol.clone());
        let tramp = define_trampoline(&mut module, func, &symbol);
        module
            .finalize_definitions()
            .map_err(|e| format!("cannot finalize the compiled code: {e}"))?;
        let entry = module.get_finalized_function(tramp);
        // The budget the entry records; a call of the test has no frames and no events of its
        // own, so it is the base.
        let budget = compiled
            .budget
            .get(&root)
            .map_or(i64::MAX, |h| h.for_call(0, 0));
        Ok(Built::Ready(Box::new(Native {
            _module: module,
            compiled,
            table,
            entry,
            root,
            params: def.sig.params.clone(),
            ret: def.sig.ret.clone(),
            name: def.name.clone(),
            fn_names: program.fns.iter().map(|f| f.name.clone()).collect(),
            budget,
        })))
    }

    /// The name of the compiled function.
    pub fn name(&self) -> &str {
        &self.name
    }

    /// The budget of one call, in steps (the entry's recorded hint for a call of no frames and
    /// no events), or `i64::MAX` when the build has none.
    pub fn budget(&self) -> i64 {
        self.budget
    }

    /// The arguments of a call as the compiled function takes them, with copies of the buffers;
    /// `Err` says why this call cannot be compared (an argument that is not what the parameter
    /// says, which the checker rules out, or a buffer that is not a plain one).
    pub fn prepare(&self, args: &[Value]) -> Result<Case, String> {
        let mut words = Vec::new();
        let mut buffers = Vec::new();
        if args.len() != self.params.len() {
            return Err(format!(
                "{} arguments for {} parameters",
                args.len(),
                self.params.len()
            ));
        }
        for (a, p) in args.iter().zip(&self.params) {
            match (a, p) {
                (Value::Int(i), Ty::Int(IntTy::I64)) => words.push(*i as u64),
                (Value::Float(f), Ty::Float) => words.push(f.to_bits()),
                (Value::Bool(b), Ty::Bool) => words.push(u64::from(*b)),
                (Value::Buf(b), Ty::Adt(id, _)) if is_buffer_family(*id) => {
                    // The same buffer given twice (`gain(b, b, 2.0)`, in place) is one copy
                    // given twice: the compiled run sees the aliasing the interpreter does.
                    let copy = match buffers.iter().find(|(given, _)| Rc::ptr_eq(given, b)) {
                        Some((_, copy)) => Rc::clone(copy),
                        None => b.duplicate(),
                    };
                    words.extend(view_words(&copy));
                    buffers.push((Rc::clone(b), copy));
                }
                (other, ty) => {
                    return Err(format!(
                        "an argument of `{}` is {other:?}, which the comparison cannot copy",
                        show(ty)
                    ));
                }
            }
        }
        Ok(Case { words, buffers })
    }

    /// Runs the compiled function on the copies of `case` with its budget, and compares what it
    /// did with what the interpreter did (`interp`, after the call: the buffers of the test hold
    /// what the interpreter left). `Err` is the difference, in words.
    pub fn judge(&self, case: &Case, interp: &Interp<'_>) -> Result<(), String> {
        let mut io = IoBlock::empty();
        io.rt = self.table.as_ptr();
        io.budget = self.budget;
        let mut ret = [0u64; 1];
        // SAFETY: `entry` is the trampoline of the function, `(io, args, ret)`: `words` has one
        // word per machine value of the arguments in the order of the callee's parameters (the
        // kinds were checked against the parameter types in `prepare`) and `ret` has room for the
        // one result; `io` is a live block with the table of this module.
        unsafe {
            std::mem::transmute::<*const u8, extern "C" fn(*mut IoBlock, *const u64, *mut u64)>(
                self.entry,
            )(&mut io, case.words.as_ptr(), ret.as_mut_ptr());
        }
        let fault: Fault = io.fault;
        match (interp, fault.code) {
            (Interp::Returned(v), FAULT_NONE) => {
                self.same_result(v, ret[0], !case.buffers.is_empty())?;
                for (i, (theirs, mine)) in case.buffers.iter().enumerate() {
                    same_buffer(theirs, mine).map_err(|at| {
                        format!(
                            "buffer argument {} differs after the call at element {at}: the interpreter left {}, the compiled code {}",
                            i + 1,
                            element(theirs, at),
                            element(mine, at)
                        )
                    })?;
                }
                Ok(())
            }
            (Interp::Returned(v), code) => Err(format!(
                "the compiled `{}` faulted ({}) in `{}` at line {} where the interpreter returned {}{}",
                self.name,
                fault_name(code),
                self.fn_name(fault.fn_id),
                fault.line,
                show_value(v),
                if code == FAULT_BUDGET {
                    format!(
                        ": the budget of {} steps the entry records was used up (a BUDGET fault)",
                        self.budget
                    )
                } else {
                    String::new()
                }
            )),
            (
                Interp::Panicked {
                    message,
                    function,
                    line,
                },
                FAULT_NONE,
            ) => Err(format!(
                "the interpreter panicked in `{function}` at line {line} ({message}) where the compiled `{}` returned",
                self.name
            )),
            (
                Interp::Panicked {
                    message,
                    function,
                    line,
                },
                code,
            ) => {
                let there = self.fn_name(fault.fn_id);
                if there != *function || fault.line != *line {
                    return Err(format!(
                        "the interpreter panicked in `{function}` at line {line} ({message}) and the compiled `{}` faulted ({}) in `{there}` at line {}",
                        self.name,
                        fault_name(code),
                        fault.line
                    ));
                }
                self.same_fault(code, fault.aux, message)
            }
        }
    }

    /// Whether the compiled fault `code` with `aux` is the interpreter's panic `message` (raised
    /// in the same function on the same line): the same kind of fault, and the same `aux` as the
    /// one the message stands for, exactly as the differential runner compares them. A `panic`
    /// or an `assert` names its message by its index in the table of literals, so the text it
    /// names must be the interpreter's message, whatever that says.
    fn same_fault(&self, code: u32, aux: i64, message: &str) -> Result<(), String> {
        use colibri_rt_abi::{FAULT_ASSERT, FAULT_PANIC};
        let literals = &self.compiled.literals;
        if matches!(code, FAULT_PANIC | FAULT_ASSERT) {
            return match usize::try_from(aux).ok().and_then(|i| literals.get(i)) {
                Some(text) if text == message => Ok(()),
                Some(text) => Err(format!(
                    "the interpreter panicked ({message}) and the compiled `{}` faulted with {} and the message `{text}`",
                    self.name,
                    fault_name(code)
                )),
                None => Err(format!(
                    "the interpreter panicked ({message}) and the compiled `{}` faulted with {} and an `aux` of {aux:#x}, which names no message",
                    self.name,
                    fault_name(code)
                )),
            };
        }
        match fault_code(message) {
            Some(c) if c == code => match super::fault_aux::expected_aux(code, message, literals) {
                Ok(want) if want == aux => Ok(()),
                Ok(want) => Err(format!(
                    "the interpreter panicked ({message}) and the compiled `{}` faulted with {} but another `aux`: {aux:#x}, not {want:#x}",
                    self.name,
                    fault_name(code)
                )),
                Err(why) => Err(format!(
                    "the interpreter panicked ({message}) and the compiled `{}` faulted with {}, whose `aux` ({aux:#x}) cannot be checked against that message: {why}",
                    self.name,
                    fault_name(code)
                )),
            },
            Some(c) => Err(format!(
                "the interpreter panicked ({message}) and the compiled `{}` faulted with {}, not {}",
                self.name,
                fault_name(code),
                fault_name(c)
            )),
            None => Err(format!(
                "the interpreter panicked ({message}) and the compiled `{}` faulted with {}",
                self.name,
                fault_name(code)
            )),
        }
    }

    fn fn_name(&self, id: u32) -> &str {
        self.fn_names.get(id as usize).map_or("?", String::as_str)
    }

    /// The result, bit for bit. With `loose` (a call given buffers, which may have run a bulk
    /// kernel: see [`same_buffer`]) a NaN equals any NaN, as the differential runner compares the
    /// programs that run one.
    fn same_result(&self, interp: &Value, raw: u64, loose: bool) -> Result<(), String> {
        let (same, got) = match (&self.ret, interp) {
            (Ty::Unit, Value::Unit) => (true, "()".to_string()),
            (Ty::Int(IntTy::I64), Value::Int(i)) => (*i as u64 == raw, (raw as i64).to_string()),
            (Ty::Float, Value::Float(f)) => {
                let theirs = f64::from_bits(raw);
                (
                    f.to_bits() == raw || (loose && f.is_nan() && theirs.is_nan()),
                    format!("{theirs:?} [{raw:#018x}]"),
                )
            }
            (Ty::Bool, Value::Bool(b)) => {
                (u64::from(*b) == raw & 0xff, (raw & 0xff != 0).to_string())
            }
            (_, other) => {
                return Err(format!(
                    "the interpreter returned {}, which is not a `{}`",
                    show_value(other),
                    show(&self.ret)
                ));
            }
        };
        if same {
            Ok(())
        } else {
            Err(format!(
                "the result differs: the interpreter returned {}, the compiled `{}` returned {got}",
                match interp {
                    Value::Float(f) => format!("{f:?} [{:#018x}]", f.to_bits()),
                    other => show_value(other),
                },
                self.name
            ))
        }
    }

    /// Whether this is the function it was built for (a guard against a stale cache).
    pub fn is(&self, f: FnId) -> bool {
        self.root == f
    }
}

/// Why a parameter of this type cannot be copied for a second run, if it cannot.
fn unsupported(ty: &Ty) -> Option<String> {
    match ty {
        Ty::Int(IntTy::I64) | Ty::Float | Ty::Bool => None,
        Ty::Adt(id, _) if is_buffer_family(*id) => None,
        other => Some(format!(
            "a parameter is an object or handle (`{}`): only an `int`, a `float`, a `bool` and a `Buffer` can be copied for the second run without the activation of design 8.3",
            show(other)
        )),
    }
}

/// A type as a word for a message: the compiler's type ids mean nothing to a reader of a test
/// report, so the kind is named.
fn show(ty: &Ty) -> String {
    match ty {
        Ty::Unit => "unit".to_string(),
        Ty::Int(_) => "int".to_string(),
        Ty::Float => "float".to_string(),
        Ty::Bool => "bool".to_string(),
        Ty::Adt(id, _) if is_buffer_family(*id) => "Buffer".to_string(),
        Ty::Adt(..) => "object".to_string(),
        other => format!("{other:?}")
            .split(['(', ' ', '{'])
            .next()
            .unwrap_or("value")
            .to_ascii_lowercase(),
    }
}

fn show_value(v: &Value) -> String {
    match v {
        Value::Unit => "()".to_string(),
        Value::Int(i) => i.to_string(),
        Value::Float(f) => format!("{f:?}"),
        Value::Bool(b) => b.to_string(),
        other => format!("{other:?}"),
    }
}

/// The element of a buffer as text, for a message.
fn element(b: &BufObj, i: usize) -> String {
    b.get(i as i64)
        .map_or_else(|_| "?".to_string(), |v| show_value(&v))
}

/// The first element where the two buffers differ as bits, with a NaN equal to any NaN of its
/// kind: which payload a bulk kernel (`scale`, `add_from`) leaves in an element it was given a
/// NaN for is the choice of the Rust code, and the two tiers need not agree (the differential
/// runner says so too).
fn same_buffer(a: &BufObj, b: &BufObj) -> Result<(), usize> {
    if a.len() != b.len() || a.elem() != b.elem() {
        return Err(0);
    }
    let (x, y) = (a.to_bytes(), b.to_bytes());
    let size = a.elem().size();
    for i in 0..a.len() {
        let (p, q) = (&x[i * size..(i + 1) * size], &y[i * size..(i + 1) * size]);
        if p == q {
            continue;
        }
        let nan = match a.elem() {
            ElemKind::F32 => {
                f32::from_le_bytes(p.try_into().expect("4 bytes")).is_nan()
                    && f32::from_le_bytes(q.try_into().expect("4 bytes")).is_nan()
            }
            ElemKind::F64 => {
                f64::from_le_bytes(p.try_into().expect("8 bytes")).is_nan()
                    && f64::from_le_bytes(q.try_into().expect("8 bytes")).is_nan()
            }
            _ => false,
        };
        if !nan {
            return Err(i);
        }
    }
    Ok(())
}

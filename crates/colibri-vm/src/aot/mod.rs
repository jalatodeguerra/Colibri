//! The ahead-of-time compiler for `@realtime` code, core (real-time design 7; plan rows 7 and 11).
//!
//! It compiles the register bytecode of a call graph into standalone Cranelift functions:
//! `extern "C"`, `io: *mut IoBlock` first, no `Machine`, no frame, no helper into the Vm and no
//! reference-count update. It is a library for build time, behind the feature `aot`; the
//! `colibri` binary does not have it.
//!
//! * [`kinds`] derives the kind of every register at every instruction (a flow-sensitive
//!   dataflow, 7.2) and refuses what it cannot type: [`Refusal`] names the function, the line,
//!   the pc and the instruction. There is no fallback to an interpreter on the audio thread.
//! * [`lower`] emits the functions, scalars and control flow, checked integer arithmetic,
//!   direct calls, faults with function and line (7.4.3) and, through the layout contract
//!   ([`contract`]), class fields (a write refuses a frozen object, 7.4.2) and list elements
//!   (a write checks the guard).
//! * [`compile`] is generic over `cranelift_module::Module`. The tests use an in-process JIT
//!   module; the row that emits objects (11) passes an object module to the same function, and
//!   what its gate checks is that the object has no undefined symbol (`compile` declares nothing
//!   but the compiled functions).
//! * [`compile`] also refuses a cycle in the call graph (the stack bound of 7.4.8 needs an
//!   acyclic one), and an `Unsupported` instruction that the analysis reaches is a refusal too:
//!   nothing of the subset compiles to a run-time stand-in for a form it does not have.
//!
//! Not yet (later rows): the loop budget (9), buffers and slices (8), `Convert`, `NumMethod` and
//! the math ops (9), the `RtTable` and host shims (7b), `Dyn` calls, `defer`, `f32` and the narrow
//! integer types (M2), `const` folding and the const table, the object itself with its entry
//! table, line tables and layout record (11).

pub mod contract;
mod kinds;
mod lower;
#[cfg(test)]
#[allow(unsafe_code)]
mod tests;

use std::collections::{BTreeMap, HashMap};
use std::fmt;
use std::rc::Rc;

use cranelift_codegen::ir::types::I64;
use cranelift_codegen::ir::{AbiParam, Signature, UserFuncName};
use cranelift_frontend::{FunctionBuilder, FunctionBuilderContext};
use cranelift_module::{FuncId, Linkage, Module};

use colibri_check::hir::{FnId, Program};
use colibri_syntax::Span;

pub use contract::{Contract, contract_layout};
use kinds::FnInfo;
pub use kinds::Refusal;

use crate::compile::{CompileEnv, compile_body};

/// Why a call graph did not compile.
#[derive(Debug)]
pub enum Error {
    /// A form with no compiled form: function, line, pc and instruction are in it.
    Refused(Refusal),
    /// The layout contract does not have a number the compiler needs, or disagrees with
    /// `colibri-rt-abi`.
    Layout(String),
    /// The bytecode compiler or Cranelift failed.
    Backend(String),
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Error::Refused(r) => write!(f, "not compilable: {r}"),
            Error::Layout(m) => write!(f, "layout contract: {m}"),
            Error::Backend(m) => write!(f, "backend: {m}"),
        }
    }
}

impl std::error::Error for Error {}

impl From<Refusal> for Error {
    fn from(r: Refusal) -> Error {
        Error::Refused(r)
    }
}

/// One compiled function.
#[derive(Clone, Debug)]
pub struct Lowered {
    pub fn_id: FnId,
    pub name: String,
    /// The symbol of the function in the module.
    pub symbol: String,
    pub func: FuncId,
}

/// What [`compile`] made.
#[derive(Debug)]
pub struct Compiled {
    /// Every function of the call graph, in `FnId` order.
    pub functions: Vec<Lowered>,
    /// The line of every fault site compiled, as `(fn_id, line)`: what a `line` table of the
    /// object (row 11) is made from.
    pub fault_lines: Vec<(u32, u32)>,
}

/// The symbol of function `id`: `colibri_f<id>_<name>` with every non-alphanumeric byte of the
/// name replaced by `_`.
pub fn symbol_of(id: FnId, name: &str) -> String {
    let clean: String = name
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() { c } else { '_' })
        .collect();
    format!("colibri_f{}_{clean}", id.0)
}

fn signature(module: &dyn Module, an: &FnInfo) -> Signature {
    let mut sig = module.make_signature();
    sig.params.push(AbiParam::new(I64));
    for p in &an.params {
        if let Some(t) = lower::cl_type(p) {
            sig.params.push(AbiParam::new(t));
        }
    }
    if let Some(t) = lower::cl_type(&an.ret) {
        sig.returns.push(AbiParam::new(t));
    }
    sig
}

/// Refuses a cycle in the call graph, mutual recursion included: the stack bound of compiled code
/// is the deepest path through an acyclic graph (7.4.8). The `@realtime` pass refuses recursion
/// too; this is the compiler's own check, because the bound depends on it. The refusal is at the
/// call that closes the cycle.
fn refuse_recursion(ans: &BTreeMap<FnId, FnInfo>) -> Result<(), Refusal> {
    #[derive(Clone, Copy, PartialEq, Eq)]
    enum Mark {
        /// On the path of the search.
        Open,
        /// Every function under it has been searched.
        Done,
    }
    let callees = |f: &FnId| -> Vec<FnId> { ans[f].calls.iter().rev().copied().collect() };
    let mut marks: HashMap<FnId, Mark> = HashMap::new();
    for root in ans.keys() {
        if marks.contains_key(root) {
            continue;
        }
        // The path from `root`, each function with the callees it has left to search.
        let mut path = vec![(*root, callees(root))];
        marks.insert(*root, Mark::Open);
        while let Some((f, rest)) = path.last_mut() {
            let f = *f;
            let Some(g) = rest.pop() else {
                marks.insert(f, Mark::Done);
                path.pop();
                continue;
            };
            match marks.get(&g) {
                Some(Mark::Done) => {}
                Some(Mark::Open) => {
                    let from = path
                        .iter()
                        .position(|(h, _)| *h == g)
                        .expect("an open function is on the path");
                    let cycle: Vec<&str> = path[from..]
                        .iter()
                        .map(|(h, _)| ans[h].name.as_str())
                        .chain([ans[&g].name.as_str()])
                        .collect();
                    let an = &ans[&f];
                    return Err(an.refusal(
                        an.call_pc(g),
                        format!(
                            "recursion ({}): compiled code needs an acyclic call graph for its \
                             stack bound",
                            cycle.join(" -> ")
                        ),
                    ));
                }
                None => {
                    marks.insert(g, Mark::Open);
                    path.push((g, callees(&g)));
                }
            }
        }
    }
    Ok(())
}

/// Compiles `roots` and everything they call into `module`.
///
/// `line_of` maps a span of the program to its 1-based source line (0 for a span of no file the
/// caller knows), for the refusals and the fault records. A form outside the subset is
/// [`Error::Refused`] and nothing is defined in the module for it.
pub fn compile<M: Module>(
    module: &mut M,
    prog: &Program,
    roots: &[FnId],
    line_of: &dyn Fn(Span) -> u32,
) -> Result<Compiled, Error> {
    let ct = Contract::running().map_err(Error::Layout)?;
    let env = CompileEnv::for_program(prog);
    // 1. Analyse the call graph from the roots.
    let mut ans: BTreeMap<FnId, FnInfo> = BTreeMap::new();
    let mut queue: Vec<FnId> = roots.to_vec();
    while let Some(f) = queue.pop() {
        if ans.contains_key(&f) {
            continue;
        }
        let def = prog
            .fns
            .get(f.0 as usize)
            .ok_or_else(|| Error::Backend(format!("function {} does not exist", f.0)))?;
        let chunk = compile_body(&def.body, Some(f), &env)
            .map_err(|m| Error::Backend(format!("{}: {m}", def.name)))?;
        let mut an = FnInfo::new(prog, f, Rc::new(chunk), line_of)?;
        an.analyse()?;
        queue.extend(an.calls.iter().copied());
        ans.insert(f, an);
    }
    refuse_recursion(&ans)?;
    // 2. Declare every function, so that calls can name each other.
    let mut ids: HashMap<FnId, FuncId> = HashMap::new();
    let mut functions = Vec::new();
    for (f, an) in &ans {
        let sig = signature(module, an);
        let symbol = symbol_of(*f, &an.name);
        let id = module
            .declare_function(&symbol, Linkage::Export, &sig)
            .map_err(|e| Error::Backend(e.to_string()))?;
        ids.insert(*f, id);
        functions.push(Lowered {
            fn_id: *f,
            name: an.name.clone(),
            symbol,
            func: id,
        });
    }
    // 3. Emit.
    let frontend = module.target_config();
    let mut cctx = module.make_context();
    let mut fctx = FunctionBuilderContext::new();
    let mut fault_lines = Vec::new();
    for (f, an) in &ans {
        cctx.clear();
        cctx.func.signature = signature(module, an);
        cctx.func.name = UserFuncName::user(0, f.0);
        let mut funcs = HashMap::new();
        for c in &an.calls {
            funcs.insert(*c, module.declare_func_in_func(ids[c], &mut cctx.func));
        }
        {
            let mut b = FunctionBuilder::new(&mut cctx.func, &mut fctx);
            let entry = b.create_block();
            b.append_block_params_for_function_params(entry);
            b.switch_to_block(entry);
            let params: Vec<_> = b.block_params(entry).to_vec();
            let fault_ret = b.create_block();
            let mut em = lower::Em::new(b, an, ct, params[0], fault_ret, &funcs);
            let mut pi = 1;
            for (i, p) in an.params.iter().enumerate() {
                if lower::cl_type(p).is_some() {
                    em.bind_param(i as u16, p, params[pi]);
                    pi += 1;
                }
            }
            em.make_blocks();
            em.emit_all()?;
            fault_lines.extend(em.finish_faults().into_iter().map(|l| (f.0, l)));
            em.b.seal_all_blocks();
            em.b.finalize(frontend);
        }
        module
            .define_function(ids[f], &mut cctx)
            .map_err(|e| Error::Backend(format!("{}: {e:?}", an.name)))?;
        module.clear_context(&mut cctx);
    }
    fault_lines.sort_unstable();
    fault_lines.dedup();
    Ok(Compiled {
        functions,
        fault_lines,
    })
}

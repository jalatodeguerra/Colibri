//! The kind analysis: for every instruction of a chunk reachable from its entry, the kind of
//! every register before it (real-time design 7.2).
//!
//! The types of 6.2 make the kind of every value static, but the bytecode reuses registers: one
//! register can be a list reference and, a few instructions later, an `int`. So the kinds are a
//! flow-sensitive forward dataflow over the instructions: a register is unset, has one kind, or has
//! two different kinds on different paths (`Conflict`), which is an error only if it is read.
//! Each instruction has an effect ([`Eff`]): the kinds it needs, the registers it sets and its
//! successors. An instruction the analysis does not know, a kind it cannot name or a register that
//! is read without a kind is a [`Refusal`] that names the function, the line, the pc and the op:
//! there is no fallback to anything (7.2).

use std::collections::BTreeSet;
use std::fmt;
use std::rc::Rc;

use colibri_check::hir::{BinOp, CmpOp, FnId, HostFnId, Lit, Operand, Program, TypeDefKind};
use colibri_check::types::{IntTy, Ty, TypeId};
use colibri_core::value::Value as CoValue;

use crate::bytecode::{AnchorKind, Chunk, Op, Site};

pub(super) type Reg = u16;

/// What a register holds: the kinds compiled code has a machine representation for.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) enum Kind {
    /// `()`: no value, no machine representation.
    Unit,
    /// `int`: an `i64`.
    Int,
    /// `float`: an `f64`.
    Float,
    /// `bool`: one byte, 0 or 1.
    Bool,
    /// A reference to a class object of this type: the address of the `ClassObj`.
    Obj(TypeId),
    /// A reference to a list of this element kind: the address of the `ListObj`.
    List(Box<Kind>),
}

impl fmt::Display for Kind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Kind::Unit => f.write_str("()"),
            Kind::Int => f.write_str("int"),
            Kind::Float => f.write_str("float"),
            Kind::Bool => f.write_str("bool"),
            Kind::Obj(t) => write!(f, "a class object (type {})", t.0),
            Kind::List(e) => write!(f, "a list of {e}"),
        }
    }
}

/// The kind of a value of type `ty`, or why compiled code has none for it.
pub(super) fn kind_of(p: &Program, ty: &Ty) -> Result<Kind, String> {
    Ok(match ty {
        Ty::Int(IntTy::I64) => Kind::Int,
        Ty::Float => Kind::Float,
        Ty::Bool => Kind::Bool,
        Ty::Unit => Kind::Unit,
        Ty::Adt(id, _) if colibri_check::types::is_buffer_family(*id) => {
            return Err(format!(
                "`{}` has no compiled form yet: buffers, and the `(ptr, len)` pair of a view, \
                 are row 8 of the plan",
                ty.render(&p.types)
            ));
        }
        Ty::Adt(id, args) if args.is_empty() => match &p.types[id.0 as usize].kind {
            TypeDefKind::Class { .. } => Kind::Obj(*id),
            TypeDefKind::HostClass => {
                let name = &p.types[id.0 as usize].name;
                return Err(
                    if matches!(name.as_str(), "AudioIO" | "Events" | "Transport") {
                        format!(
                            "`{name}` has no compiled form yet: its accessors lower to loads from \
                         the `IoBlock` (design 3.6), which come with the compiled buffers (row \
                         8) and the `clap` package that declares the class; not yet built"
                        )
                    } else {
                        format!(
                            "`{name}` is a host class: a `Value::Host` is never an argument, a \
                         receiver or a node of the graph of compiled code (design 8.3); take the \
                         numbers it needs"
                        )
                    },
                );
            }
            _ => {
                return Err(format!(
                    "no compiled form for the type {}",
                    ty.render(&p.types)
                ));
            }
        },
        Ty::List(inner) => Kind::List(Box::new(kind_of(p, inner)?)),
        other => {
            return Err(format!(
                "no compiled form for the type {}",
                other.render(&p.types)
            ));
        }
    })
}

/// The kind of field `idx` of class `t`.
pub(super) fn field_kind(p: &Program, t: TypeId, idx: usize) -> Result<Kind, String> {
    let TypeDefKind::Class { fields } = &p.types[t.0 as usize].kind else {
        return Err("not a class".into());
    };
    let f = fields.get(idx).ok_or("field index out of range")?;
    if f.weak {
        return Err("a weak field".into());
    }
    kind_of(p, &f.ty)
}

/// What a register may hold at one point, on every path that reaches it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) enum Slot {
    /// No path has written the register (the start of the function, for every register that is
    /// not a parameter).
    Unset,
    Is(Kind),
    /// A `bool` that is this value on every path: a `match` arm's literal test that failed says
    /// what the scrutinee is. It lets the analysis see that the last arm of an exhaustive `match`
    /// on a `bool` always matches, so the `Unsupported` that follows it (no arm matched) is not
    /// reached.
    Known(bool),
    /// Not one kind on every path: two kinds, or a value on one path and none on another. Fine
    /// until it is read.
    Conflict,
}

const BOOL: &Kind = &Kind::Bool;

impl Slot {
    /// The kind of the register, when it has one on every path.
    pub fn kind(&self) -> Option<&Kind> {
        match self {
            Slot::Is(k) => Some(k),
            Slot::Known(_) => Some(BOOL),
            Slot::Unset | Slot::Conflict => None,
        }
    }

    /// What the register may hold where paths with `self` and `other` meet.
    fn join(&self, other: &Slot) -> Slot {
        match (self, other) {
            (a, b) if a == b => a.clone(),
            // Two booleans that are not the same known value: a boolean.
            (Slot::Known(_) | Slot::Is(Kind::Bool), Slot::Known(_) | Slot::Is(Kind::Bool)) => {
                Slot::Is(Kind::Bool)
            }
            // `Unset` with a value is not that value: on the path where it was never written,
            // compiled code would read whatever its variable holds there (zero: a null pointer
            // for a reference).
            _ => Slot::Conflict,
        }
    }
}

/// A form that cannot be compiled, with where it is (a build error, never a fallback).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Refusal {
    /// The function's name.
    pub function: String,
    pub fn_id: FnId,
    /// The 1-based source line of the instruction (0 when it has none).
    pub line: u32,
    pub pc: usize,
    /// The instruction, as the disassembler prints it.
    pub op: String,
    pub reason: String,
}

impl fmt::Display for Refusal {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}: ", self.function)?;
        if self.line > 0 {
            write!(f, "line {}: ", self.line)?;
        }
        write!(f, "pc {} ({}): {}", self.pc, self.op, self.reason)
    }
}

impl std::error::Error for Refusal {}

/// An instruction's effect on the analysis.
pub(super) struct Eff {
    /// The registers it sets, with their new kind.
    pub defs: Vec<(Reg, Kind)>,
    /// The pcs control can continue at (none after a return).
    pub succs: Vec<usize>,
    /// What an edge says about a `bool` register: `(successor, register, value)`, after `defs`.
    pub known: Vec<(usize, Reg, bool)>,
}

/// One function: its bytecode, signature and the result of the analysis.
pub(super) struct FnInfo<'a> {
    pub prog: &'a Program,
    pub id: FnId,
    pub chunk: Rc<Chunk>,
    pub code: Vec<Op>,
    pub name: String,
    pub params: Vec<Kind>,
    pub ret: Kind,
    /// The kinds before each instruction; `None` for an unreachable one.
    pub states: Vec<Option<Vec<Slot>>>,
    pub effs: Vec<Option<Eff>>,
    /// The functions it calls.
    pub calls: BTreeSet<FnId>,
    /// The host functions it calls through a shim (a slot of the table numbered from
    /// `slot::HOST`).
    pub shims: BTreeSet<HostFnId>,
    /// Whether it calls anything through the `RtTable` (a wrapper or a shim): the stack bound
    /// adds the run-time functions' documented maximum below such a function.
    pub uses_table: bool,
    /// The line of each instruction (0: none).
    pub lines: Vec<u32>,
}

fn rd(st: &[Slot], r: Reg) -> Result<&Kind, String> {
    match st.get(usize::from(r)) {
        Some(Slot::Unset) => Err(format!("r{r} is read before it holds a value")),
        Some(Slot::Conflict) => Err(format!(
            "r{r} does not hold one kind on every path that reaches the read"
        )),
        Some(slot) => Ok(slot.kind().expect("a slot with a kind")),
        None => Err(format!("r{r} is not a register of the function")),
    }
}

fn need(st: &[Slot], r: Reg, k: &Kind) -> Result<(), String> {
    let got = rd(st, r)?;
    if got == k {
        Ok(())
    } else {
        Err(format!("r{r} is {got}, {k} is needed"))
    }
}

impl<'a> FnInfo<'a> {
    /// Reads the signature of `id` and its chunk. A function that has no compiled form (a host
    /// function, a generic one, `mut self`, a `defer`) is refused here.
    pub fn new(
        prog: &'a Program,
        id: FnId,
        chunk: Rc<Chunk>,
        line_of: &dyn Fn(colibri_syntax::Span) -> u32,
    ) -> Result<FnInfo<'a>, Refusal> {
        let def = &prog.fns[id.0 as usize];
        let refuse = |reason: String| Refusal {
            function: def.name.clone(),
            fn_id: id,
            line: line_of(def.span),
            pc: 0,
            op: "entry".to_string(),
            reason,
        };
        if def.host.is_some() {
            return Err(refuse("a host function has no compiled form".into()));
        }
        if def.type_params > 0 {
            return Err(refuse(
                "a generic function (no `Bound` calls or generic code in phase 1)".into(),
            ));
        }
        if def.body.mutates_self {
            return Err(refuse(
                "a `mut self` method (the receiver is handed back)".into(),
            ));
        }
        if !def.body.captures.is_empty() {
            return Err(refuse("a closure body".into()));
        }
        if !chunk.defers.is_empty() {
            return Err(refuse(
                "`defer` (not yet supported by the compiler, since M2)".into(),
            ));
        }
        let mut params = Vec::new();
        for (i, p) in def.sig.params.iter().enumerate() {
            params.push(kind_of(prog, p).map_err(|e| refuse(format!("parameter {i}: {e}")))?);
        }
        let ret = kind_of(prog, &def.sig.ret).map_err(|e| refuse(format!("return type: {e}")))?;
        let code: Vec<Op> = chunk.real_code().iter().map(std::cell::Cell::get).collect();
        let lines = (0..code.len())
            .map(|pc| chunk.spans.get(pc).map_or(0, |s| line_of(*s)))
            .collect();
        Ok(FnInfo {
            prog,
            id,
            chunk,
            code,
            name: def.name.clone(),
            params,
            ret,
            states: Vec::new(),
            effs: Vec::new(),
            calls: BTreeSet::new(),
            shims: BTreeSet::new(),
            uses_table: false,
            lines,
        })
    }

    pub fn refusal(&self, pc: usize, reason: String) -> Refusal {
        Refusal {
            function: self.name.clone(),
            fn_id: self.id,
            line: self.lines.get(pc).copied().unwrap_or(0),
            pc,
            op: self
                .code
                .get(pc)
                .map_or_else(|| "end".to_string(), |o| format!("{o:?}")),
            reason,
        }
    }

    /// The site word that follows the instruction at `pc` (`Site` of the places and `Binary`).
    fn site_after(&self, pc: usize) -> Result<&Site, String> {
        match self.code.get(pc + 1) {
            Some(Op::Site { site }) => self
                .chunk
                .sites
                .get(usize::from(*site))
                .ok_or_else(|| "site out of range".to_string()),
            _ => Err("the site word is missing".into()),
        }
    }

    /// The field that the place after `pc` names, for a field of a class with an empty path.
    pub fn field_place(&self, pc: usize) -> Result<usize, String> {
        match self.site_after(pc)? {
            Site::Place(ps) => match (&ps.anchor, ps.path.is_empty()) {
                (AnchorKind::Field(i), true) => Ok(usize::from(*i)),
                _ => Err(format!(
                    "a place that is not a field of a class ({:?})",
                    ps.anchor
                )),
            },
            _ => Err("a place instruction without a place site".into()),
        }
    }

    /// The comparison of the `Binary` at `pc`, which must be one of two `bool`s: the bytecode
    /// compiler emits a typed instruction for every comparison of `int`s and `float`s
    /// (`binary_regs`), and the other operators and operand kinds (strings, bit operations,
    /// narrow integers, user operators) have no compiled form.
    pub fn bool_compare(&self, pc: usize) -> Result<CmpOp, String> {
        match self.site_after(pc)? {
            Site::Binary(BinOp::Cmp(op, Operand::Bool)) => Ok(*op),
            Site::Binary(other) => Err(format!("the operator {other:?}")),
            _ => Err("an operator instruction without its operator".into()),
        }
    }

    pub fn call_site(&self, site: u16) -> Result<FnId, String> {
        match self.chunk.sites.get(usize::from(site)) {
            Some(Site::Call(f)) => Ok(*f),
            Some(Site::Host(..)) => Err("a host function is called through `CallHost`".into()),
            Some(other) => Err(format!(
                "a call that is not a direct call of a function: {other:?}"
            )),
            None => Err("site out of range".into()),
        }
    }

    /// The pc of the first reachable call of `callee` (0 when there is none).
    pub fn call_pc(&self, callee: FnId) -> usize {
        (0..self.code.len())
            .find(|&pc| {
                self.states[pc].is_some()
                    && matches!(self.code[pc], Op::Call { site, .. }
                        if self.call_site(site).ok() == Some(callee))
            })
            .unwrap_or(0)
    }

    /// The literal a `TestLit` tests against.
    pub fn test_lit(&self, site: u16) -> Result<&Lit, String> {
        match self.chunk.sites.get(usize::from(site)) {
            Some(Site::Lit(l)) => Ok(l),
            _ => Err("a literal test without its literal".into()),
        }
    }

    /// The element kind of a list register, for `ListGetAt` and `ListSetAt`.
    fn element(st: &[Slot], l: Reg) -> Result<Kind, String> {
        match rd(st, l)? {
            Kind::List(e) => Ok((**e).clone()),
            other => Err(format!("an element access of {other}")),
        }
    }

    fn effect(&self, pc: usize, st: &[Slot]) -> Result<Eff, String> {
        use Kind::{Bool, Float, Int, Unit};
        let op = self.code[pc];
        let next = pc + 1;
        let jt = |off: i64| (pc as i64 + 1 + off) as usize;
        let mut defs: Vec<(Reg, Kind)> = Vec::new();
        let mut succs = vec![next];
        let mut known = Vec::new();
        macro_rules! bin {
            ($d:expr, $a:expr, $b:expr, $k:expr, $r:expr) => {{
                need(st, $a, &$k)?;
                need(st, $b, &$k)?;
                defs.push(($d, $r));
            }};
        }
        match op {
            Op::Step { .. } | Op::Mark | Op::CheckHooks | Op::FoldHooks => {}
            // A back edge: the budget is not charged yet (row 9).
            Op::Loop { off, .. } => succs = vec![jt(i64::from(off))],
            Op::DropCheck { r } | Op::Drop { r } | Op::DropInert { r } => defs.push((r, Unit)),
            Op::DropN { r, n } => {
                for i in 0..n {
                    defs.push((r + i, Unit));
                }
            }
            Op::LoadUnit { d } => defs.push((d, Unit)),
            Op::LoadBool { d, .. } => defs.push((d, Bool)),
            Op::LoadInt { d, .. } => defs.push((d, Int)),
            Op::LoadK { d, k } => match self.chunk.consts.get(k as usize) {
                Some(CoValue::Int(_)) => defs.push((d, Int)),
                Some(CoValue::Float(_)) => defs.push((d, Float)),
                Some(CoValue::Bool(_)) => defs.push((d, Bool)),
                Some(other) => {
                    return Err(format!(
                        "a constant of a kind with no compiled form: {other:?}"
                    ));
                }
                None => return Err("constant out of range".into()),
            },
            Op::Copy { d, s } => defs.push((d, rd(st, s)?.clone())),
            Op::Move { d, s } => {
                let k = rd(st, s)?.clone();
                defs.push((s, Unit));
                defs.push((d, k));
            }
            Op::StoreLocal { l, s } => {
                let k = rd(st, s)?.clone();
                defs.push((s, Unit));
                defs.push((l, k));
            }
            Op::AddI { d, a, b } | Op::SubI { d, a, b } | Op::MulI { d, a, b } => {
                bin!(d, a, b, Int, Int)
            }
            Op::DivI { d, a, b } | Op::RemI { d, a, b } => bin!(d, a, b, Int, Int),
            Op::AddIK { d, a, .. }
            | Op::MulIK { d, a, .. }
            | Op::DivIK { d, a, .. }
            | Op::RemIK { d, a, .. }
            | Op::NegI { d, a } => {
                need(st, a, &Int)?;
                defs.push((d, Int));
            }
            Op::EqIK { d, a, .. } | Op::NeIK { d, a, .. } => {
                need(st, a, &Int)?;
                defs.push((d, Bool));
            }
            Op::LtI { d, a, b }
            | Op::LeI { d, a, b }
            | Op::EqI { d, a, b }
            | Op::NeI { d, a, b } => {
                bin!(d, a, b, Int, Bool)
            }
            Op::AddF { d, a, b }
            | Op::SubF { d, a, b }
            | Op::MulF { d, a, b }
            | Op::DivF { d, a, b } => {
                bin!(d, a, b, Float, Float)
            }
            Op::NegF { d, a } => {
                need(st, a, &Float)?;
                defs.push((d, Float));
            }
            Op::LtF { d, a, b }
            | Op::LeF { d, a, b }
            | Op::EqF { d, a, b }
            | Op::NeF { d, a, b } => {
                bin!(d, a, b, Float, Bool)
            }
            Op::Not { d, a } => {
                need(st, a, &Bool)?;
                defs.push((d, Bool));
            }
            Op::Binary { d, a, b } => {
                self.bool_compare(pc)?;
                need(st, a, &Bool)?;
                need(st, b, &Bool)?;
                defs.push((d, Bool));
                succs = vec![pc + 2];
            }
            Op::Jmp { off } => succs = vec![jt(i64::from(off))],
            Op::JmpIf { r, off } | Op::JmpIfNot { r, off } => {
                need(st, r, &Bool)?;
                succs = vec![next, jt(i64::from(off))];
            }
            Op::JmpNotLtI { a, b, off }
            | Op::JmpNotLeI { a, b, off }
            | Op::JmpNotEqI { a, b, off }
            | Op::JmpNotNeI { a, b, off } => {
                need(st, a, &Int)?;
                need(st, b, &Int)?;
                succs = vec![next, jt(i64::from(off))];
            }
            Op::JmpNotLtIK { a, off, .. }
            | Op::JmpNotLeIK { a, off, .. }
            | Op::JmpNotGtIK { a, off, .. }
            | Op::JmpNotGeIK { a, off, .. }
            | Op::JmpNotEqIK { a, off, .. }
            | Op::JmpNotNeIK { a, off, .. } => {
                need(st, a, &Int)?;
                succs = vec![next, jt(i64::from(off))];
            }
            Op::ForRangeNext { i, end, off, .. } | Op::ForRangeNextIncl { i, end, off, .. } => {
                need(st, i, &Int)?;
                need(st, end, &Int)?;
                succs = vec![next, jt(i64::from(off))];
            }
            // A test is followed by a `Jmp` to where a failed test goes; one that holds skips it.
            Op::TestInt { r, .. } => {
                need(st, r, &Int)?;
                succs = vec![pc + 2, next];
            }
            Op::TestLit { r, site } => match self.test_lit(site)? {
                Lit::Bool(b) => {
                    need(st, r, &Bool)?;
                    // A test of a value already known has one outcome; otherwise each edge
                    // knows the value.
                    succs = match st[usize::from(r)] {
                        Slot::Known(v) if v == *b => vec![pc + 2],
                        Slot::Known(_) => vec![next],
                        _ => {
                            known = vec![(pc + 2, r, *b), (next, r, !*b)];
                            vec![pc + 2, next]
                        }
                    };
                }
                Lit::Int(_) => {
                    need(st, r, &Int)?;
                    succs = vec![pc + 2, next];
                }
                other => return Err(format!("a pattern on the literal {other:?}")),
            },
            // What the bytecode compiler could not compile, or the end of a `match` or a
            // pattern that the checker proved cannot be reached. Reached here, it is a build
            // error: compiled code has no fallback (7.2), and a fault would stand for a form
            // the compiler does not have.
            Op::Unsupported { site } => {
                return Err(match self.chunk.sites.get(usize::from(site)) {
                    Some(Site::Unsupported(what)) => format!("{what} (reachable here)"),
                    _ => "an unsupported form".into(),
                });
            }
            Op::Call { d, base, site } => {
                let f = self.call_site(site)?;
                let callee = &self.prog.fns[f.0 as usize];
                if callee.host.is_some() {
                    return Err(format!("a call of the host function {}", callee.name));
                }
                for (k, pty) in callee.sig.params.iter().enumerate() {
                    let want =
                        kind_of(self.prog, pty).map_err(|e| format!("{}: {e}", callee.name))?;
                    let got = rd(st, base + k as u16)?;
                    if *got != want {
                        return Err(format!(
                            "argument {k} of the call to {} is {got}, {want} is needed",
                            callee.name
                        ));
                    }
                }
                // The call window and every register above it belong to the callee: none of
                // them holds a value of this function afterwards (the native tier's analysis
                // says the same, `defs_from`).
                for r in base..self.chunk.nregs {
                    defs.push((r, Unit));
                }
                defs.push((d, kind_of(self.prog, &callee.sig.ret)?));
            }
            Op::Math { f, d, a, b } => {
                need(st, a, &Float)?;
                if f.arity() == 2 {
                    need(st, b, &Float)?;
                }
                defs.push((d, Float));
            }
            Op::CallHost { d, base, site } => {
                let call = super::host::host_call(self.prog, &self.chunk, site)?;
                for (k, want) in call.params.iter().enumerate() {
                    need(st, base + k as u16, want)
                        .map_err(|e| format!("argument {k} of {}: {e}", call.name))?;
                }
                defs.push((d, call.ret));
            }
            Op::Intrinsic { d, base, site } => {
                let call = super::host::num_call(&self.chunk, site)?;
                for (k, want) in call.params.iter().enumerate() {
                    need(st, base + k as u16, want)?;
                }
                // The intrinsic consumes its arguments (scalars: nothing to release).
                for k in 0..call.params.len() as u16 {
                    defs.push((base + k, Unit));
                }
                defs.push((d, call.ret));
            }
            Op::Return { s } | Op::ReturnCopy { s } => {
                let got = rd(st, s)?;
                if *got != self.ret {
                    return Err(format!("returns {got}, declared {}", self.ret));
                }
                succs = vec![];
            }
            Op::ReturnUnit => {
                if self.ret != Unit {
                    return Err(format!("returns `()`, declared {}", self.ret));
                }
                succs = vec![];
            }
            Op::ListLen { d, l } => {
                Self::element(st, l)?;
                defs.push((d, Int));
            }
            Op::ListGetAt { d, l, i } => {
                need(st, i, &Int)?;
                defs.push((d, Self::element(st, l)?));
            }
            Op::ListSetAt { l, i, v } => {
                need(st, i, &Int)?;
                let el = Self::element(st, l)?;
                if !matches!(el, Int | Float | Bool) {
                    return Err(format!(
                        "a write of {el} into a list (a reference write may free)"
                    ));
                }
                need(st, v, &el)?;
                defs.push((v, Unit));
            }
            Op::ObjGet { d, o, idx } => {
                let Kind::Obj(t) = rd(st, o)? else {
                    return Err(format!("a field read of {}", rd(st, o)?));
                };
                defs.push((d, field_kind(self.prog, *t, usize::from(idx))?));
            }
            Op::PlaceGet { d, a, .. } => {
                let idx = self.field_place(pc)?;
                let Kind::Obj(t) = rd(st, a)? else {
                    return Err(format!("a field read of {}", rd(st, a)?));
                };
                defs.push((d, field_kind(self.prog, *t, idx)?));
                succs = vec![pc + 2];
            }
            Op::PlaceSet { a, v, .. } => {
                let idx = self.field_place(pc)?;
                let Kind::Obj(t) = rd(st, a)? else {
                    return Err(format!("a field write of {}", rd(st, a)?));
                };
                let want = field_kind(self.prog, *t, idx)?;
                if !matches!(want, Int | Float | Bool) {
                    return Err(format!(
                        "a write of a {want} field (a reference write may free)"
                    ));
                }
                need(st, v, &want)?;
                defs.push((v, Unit));
                succs = vec![pc + 2];
            }
            other => return Err(format!("this instruction has no compiled form: {other:?}")),
        }
        Ok(Eff { defs, succs, known })
    }

    /// Runs the dataflow to a fixed point, fills `states`, `effs` and `calls`.
    pub fn analyse(&mut self) -> Result<(), Refusal> {
        let nregs = usize::from(self.chunk.nregs);
        if self.params.len() > nregs {
            return Err(self.refusal(0, "more parameters than registers".into()));
        }
        let mut entry = vec![Slot::Unset; nregs];
        for (i, p) in self.params.iter().enumerate() {
            entry[i] = Slot::Is(p.clone());
        }
        self.states = vec![None; self.code.len()];
        self.effs = (0..self.code.len()).map(|_| None).collect();
        if self.code.is_empty() {
            return Err(self.refusal(0, "an empty body".into()));
        }
        self.states[0] = Some(entry);
        let mut work = vec![0usize];
        while let Some(pc) = work.pop() {
            let st = self.states[pc].clone().expect("a reached pc has a state");
            let eff = self.effect(pc, &st).map_err(|e| self.refusal(pc, e))?;
            let mut out = st;
            for (r, k) in &eff.defs {
                out[usize::from(*r)] = Slot::Is(k.clone());
            }
            for &s in &eff.succs {
                if s >= self.code.len() {
                    return Err(self.refusal(pc, "control runs off the end of the code".into()));
                }
                let mut edge = out.clone();
                for &(to, r, v) in &eff.known {
                    if to == s {
                        edge[usize::from(r)] = Slot::Known(v);
                    }
                }
                match &mut self.states[s] {
                    None => {
                        self.states[s] = Some(edge);
                        work.push(s);
                    }
                    Some(old) => {
                        let mut changed = false;
                        for (o, n) in old.iter_mut().zip(&edge) {
                            let joined = o.join(n);
                            if *o != joined {
                                *o = joined;
                                changed = true;
                            }
                        }
                        if changed {
                            work.push(s);
                        }
                    }
                }
            }
            self.effs[pc] = Some(eff);
        }
        for pc in 0..self.code.len() {
            if self.states[pc].is_none() {
                continue;
            }
            match self.code[pc] {
                Op::Call { site, .. } => {
                    let f = self.call_site(site).map_err(|e| self.refusal(pc, e))?;
                    self.calls.insert(f);
                }
                Op::CallHost { site, .. } => {
                    let call = super::host::host_call(self.prog, &self.chunk, site)
                        .map_err(|e| self.refusal(pc, e))?;
                    match call.lowering {
                        super::host::Lowering::Shim => {
                            self.shims.insert(call.id);
                            self.uses_table = true;
                        }
                        super::host::Lowering::Math(m) => {
                            self.uses_table |= super::lower::math_host_uses_table(m);
                        }
                    }
                }
                Op::Math { .. } => self.uses_table = true,
                Op::Intrinsic { site, .. } => {
                    let call = super::host::num_call(&self.chunk, site)
                        .map_err(|e| self.refusal(pc, e))?;
                    self.uses_table |= super::lower::num_method_uses_table(call.m, call.num);
                }
                _ => {}
            }
        }
        Ok(())
    }
}

//! Literal constant folding (real-time design 6.2 and 7.3): which module-level `const`s are known
//! at build time, and their values.
//!
//! Colibri runs a `const` initialiser at load, and it may call anything (`const T = time.now()`
//! differs on every run), so build-time folding is sound only for **literal constant
//! expressions**: a literal, or an expression over literals and other foldable `const`s, decided
//! on the HIR by [`fold`]. Every other module value that `@realtime` code reads goes through the
//! const table that `activate` fills.
//!
//! The values are computed with the interpreter's own operations (`colibri_core::ops` and
//! `num`, not a second implementation), so a folded value is bit for bit the value the
//! interpreter computes. An expression that errors in the interpreter (integer overflow,
//! division by zero) is **not foldable**: it is left to the load, where it fails as in any
//! program, and `@realtime` code that reads it reads the table (which `activate` fills only if
//! the load succeeded). Nor is a float operation whose result is a `nan`: the bits of a `nan`
//! that an operation makes are the hardware's (x86 gives a negative one, Arm a positive one), the
//! fold runs on the build machine and the interpreter on the target, so such a value is read
//! through the table, which holds the interpreter's own bits. Every other float result (`-0.0`
//! and the infinities included) is exact IEEE arithmetic, the same on every target.
//!
//! The foldable forms, over `int`, `float` and `bool`: a literal, `-x` and `not x`, the four
//! arithmetic operators and `%`, the six comparisons, `and` and `or`, and a read of another
//! foldable `const`. Anything else (a call, a conversion, a field, an index, a string, an `f32`)
//! is not foldable and goes through the table. A mutable or an immutable `let` is never folded.

use colibri_check::hir::{
    Anchor, BinOp, Block, Expr, ExprKind, GlobalId, Lit, Num, Operand, Program, UnOp,
};
use colibri_check::types::IntTy;
use colibri_core::num::float_arith;
use colibri_core::ops::{compare, int_arith};
use colibri_core::value::Value;

/// The value of a foldable `const`.
#[derive(Clone, Copy, Debug)]
pub enum Folded {
    Int(i64),
    Float(f64),
    Bool(bool),
}

impl PartialEq for Folded {
    /// Floats by their bits: a folded `nan` equals itself.
    fn eq(&self, other: &Folded) -> bool {
        match (self, other) {
            (Folded::Int(a), Folded::Int(b)) => a == b,
            (Folded::Float(a), Folded::Float(b)) => a.to_bits() == b.to_bits(),
            (Folded::Bool(a), Folded::Bool(b)) => a == b,
            _ => false,
        }
    }
}

impl Folded {
    fn value(self) -> Value {
        match self {
            Folded::Int(i) => Value::Int(i),
            Folded::Float(f) => Value::Float(f),
            Folded::Bool(b) => Value::Bool(b),
        }
    }
}

/// How many `const`s may be read through one another: far beyond a program, and a bound for a
/// cycle the checker would have refused.
const MAX_DEPTH: usize = 64;

/// The value of module value `g` if it is a `const` whose initialiser is a literal constant
/// expression, else `None` (see the module documentation).
pub fn fold(prog: &Program, g: GlobalId) -> Option<Folded> {
    fold_global(prog, g, 0)
}

/// The length of module value `g` if it is a `const` list written as a literal (`[a, b, c]`, or
/// another `const` that is one): known at build time because a `const` is never written, and a
/// list has the length its literal gives. `None` for any other initialiser (a call, a `push`ed
/// list) and for a `let`.
pub fn list_len(prog: &Program, g: GlobalId) -> Option<u64> {
    let mut g = g;
    for _ in 0..MAX_DEPTH {
        let def = prog.globals.get(g.0 as usize)?;
        if !def.constant || def.mutable {
            return None;
        }
        let b = &def.init.block;
        if !b.stmts.is_empty() || !b.locals.is_empty() {
            return None;
        }
        let mut e = b.tail.as_deref()?;
        // Blocks that are only a tail expression.
        while let ExprKind::Block(inner) = &e.kind {
            if !inner.stmts.is_empty() || !inner.locals.is_empty() {
                return None;
            }
            e = inner.tail.as_deref()?;
        }
        match &e.kind {
            ExprKind::ListLit(elems) => return Some(elems.len() as u64),
            ExprKind::Read(p) => match (&p.anchor, p.path.is_empty()) {
                (Anchor::Global(next), true) => g = *next,
                _ => return None,
            },
            _ => return None,
        }
    }
    None
}

fn fold_global(prog: &Program, g: GlobalId, depth: usize) -> Option<Folded> {
    let def = prog.globals.get(g.0 as usize)?;
    if !def.constant || def.mutable || depth > MAX_DEPTH {
        return None;
    }
    block(prog, &def.init.block, depth)
}

/// A block that is only its tail expression.
fn block(prog: &Program, b: &Block, depth: usize) -> Option<Folded> {
    if !b.stmts.is_empty() || !b.locals.is_empty() {
        return None;
    }
    expr(prog, b.tail.as_deref()?, depth)
}

fn expr(prog: &Program, e: &Expr, depth: usize) -> Option<Folded> {
    match &e.kind {
        ExprKind::Lit(Lit::Int(i)) => Some(Folded::Int(*i)),
        ExprKind::Lit(Lit::Float(f)) => Some(Folded::Float(*f)),
        ExprKind::Lit(Lit::Bool(b)) => Some(Folded::Bool(*b)),
        ExprKind::Block(b) => block(prog, b, depth),
        ExprKind::Read(p) => match (&p.anchor, p.path.is_empty()) {
            (Anchor::Global(g), true) => fold_global(prog, *g, depth + 1),
            _ => None,
        },
        ExprKind::Unary(op, a) => {
            let a = expr(prog, a, depth)?;
            match (op, a) {
                (UnOp::Neg(Num::Int(IntTy::I64)), Folded::Int(i)) => {
                    i.checked_neg().map(Folded::Int)
                }
                (UnOp::Neg(Num::Float), Folded::Float(x)) => Some(Folded::Float(-x)),
                (UnOp::Not, Folded::Bool(b)) => Some(Folded::Bool(!b)),
                _ => None,
            }
        }
        ExprKind::And(a, b) => match (expr(prog, a, depth)?, expr(prog, b, depth)?) {
            (Folded::Bool(a), Folded::Bool(b)) => Some(Folded::Bool(a && b)),
            _ => None,
        },
        ExprKind::Or(a, b) => match (expr(prog, a, depth)?, expr(prog, b, depth)?) {
            (Folded::Bool(a), Folded::Bool(b)) => Some(Folded::Bool(a || b)),
            _ => None,
        },
        ExprKind::Binary(op, a, b) => {
            let (a, b) = (expr(prog, a, depth)?, expr(prog, b, depth)?);
            match (op, a, b) {
                (BinOp::Arith(op, Num::Int(IntTy::I64)), Folded::Int(a), Folded::Int(b)) => {
                    int_arith(*op, a, b).ok().map(Folded::Int)
                }
                // Not a `nan` the build machine made (see the module documentation).
                (BinOp::Arith(op, Num::Float), Folded::Float(a), Folded::Float(b)) => {
                    Some(float_arith(*op, a, b))
                        .filter(|x| !x.is_nan())
                        .map(Folded::Float)
                }
                (
                    BinOp::Cmp(
                        op,
                        operand @ (Operand::Int(IntTy::I64) | Operand::Float | Operand::Bool),
                    ),
                    a,
                    b,
                ) => compare(*op, *operand, &a.value(), &b.value()).map(Folded::Bool),
                _ => None,
            }
        }
        _ => None,
    }
}

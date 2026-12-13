//! Calls of host functions in compiled code (real-time design 6.2 and 7.4.5): which host function
//! a `CallHost` site names, and how it is lowered.
//!
//! A realtime host function is reached in one of two ways:
//!
//! * **A function of the standard `math` module** ([`MATH_HOST_FNS`], the 21 that are marked
//!   realtime) is lowered by the compiler: inline Cranelift where the operation is exact and has
//!   no libm in it (`sqrt`, `min`, `max`, `is_nan`, `lerp`, ...), and through a slot of the
//!   `RtTable` where it needs the `libm` crate or a rounding that Cranelift would make a libcall
//!   of (`floor`, `ceil`, `round`, `log`, `gcd`). The functions that check their arguments
//!   (`clampf`, `clamp`, `abs`, `floor_div`, `floor_mod`, `gcd`) write the fault the interpreter's
//!   panic stands for (design 7.4.3: `INTRINSIC`, `OVERFLOW`, `DIV_ZERO`). They are identified by
//!   the reserved module name `std.math` (no program can declare a module with it) and checked
//!   against the signature the standard library registers.
//! * **Any other realtime host function** is a *shim*: a C-ABI function `extern "C" fn(io: *mut
//!   IoBlock, params..) -> ret` that the host provides ([`colibri_rt_abi::RtShim`]) and that
//!   compiled code calls through a slot of the table the compiler numbers from `slot::HOST` (the
//!   order of `HostFnId`, recorded in [`super::Compiled::shims`]). Its parameters and result are
//!   `int`, `float` and `bool`; the `(ptr, len)` pairs of the views come with the buffers (row 8).
//!   A receiver or parameter that needs a `Value::Host` is refused (design 8.3: no `Value::Host`
//!   is ever an argument or a graph node), and so are the `AudioIO`, `Events` and `Transport`
//!   classes, whose accessors lower to `IoBlock` loads (design 3.6) in the row that builds them.

use colibri_check::hir::{HostFnId, Intrinsic, MathFn, Num, NumMethod, Program, TypeDefKind};
use colibri_check::host::STD_PREFIX;
use colibri_check::types::{IntTy, Ty, is_buffer_family};

use colibri_rt_abi::ShimTy;

use super::kinds::{Kind, kind_of};
use crate::bytecode::{Chunk, Site};

/// The functions of the standard `math` module that are marked realtime and are not VM
/// operations (`Op::Math`): the 21 the compiler lowers. A test of `colibri-std` pins that the
/// module registers exactly these as realtime.
pub const MATH_HOST_FNS: [&str; 21] = [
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

/// One of the [`MATH_HOST_FNS`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum MathHost {
    Sqrt,
    Floor,
    Ceil,
    Round,
    Fract,
    Radians,
    Degrees,
    Signf,
    Log,
    Lerp,
    IsNan,
    IsFinite,
    Clampf,
    IMin,
    IMax,
    IClamp,
    IAbs,
    ISign,
    FloorDiv,
    FloorMod,
    Gcd,
}

impl MathHost {
    pub const ALL: [MathHost; 21] = [
        MathHost::Sqrt,
        MathHost::Floor,
        MathHost::Ceil,
        MathHost::Round,
        MathHost::Fract,
        MathHost::Radians,
        MathHost::Degrees,
        MathHost::Signf,
        MathHost::Log,
        MathHost::Lerp,
        MathHost::IsNan,
        MathHost::IsFinite,
        MathHost::Clampf,
        MathHost::IMin,
        MathHost::IMax,
        MathHost::IClamp,
        MathHost::IAbs,
        MathHost::ISign,
        MathHost::FloorDiv,
        MathHost::FloorMod,
        MathHost::Gcd,
    ];

    /// The name in the module: the entry of [`MATH_HOST_FNS`] at the same position of `ALL`.
    pub fn name(self) -> &'static str {
        MATH_HOST_FNS[MathHost::ALL
            .iter()
            .position(|m| *m == self)
            .expect("every function is in ALL")]
    }

    pub fn from_name(name: &str) -> Option<MathHost> {
        MathHost::ALL.into_iter().find(|m| m.name() == name)
    }

    /// The parameter kinds and the result kind the standard library registers.
    pub fn signature(self) -> (Vec<Kind>, Kind) {
        use Kind::{Bool, Float, Int};
        match self {
            MathHost::Sqrt
            | MathHost::Floor
            | MathHost::Ceil
            | MathHost::Round
            | MathHost::Fract
            | MathHost::Radians
            | MathHost::Degrees
            | MathHost::Signf => (vec![Float], Float),
            MathHost::Log => (vec![Float, Float], Float),
            MathHost::Lerp | MathHost::Clampf => (vec![Float, Float, Float], Float),
            MathHost::IsNan | MathHost::IsFinite => (vec![Float], Bool),
            MathHost::IMin
            | MathHost::IMax
            | MathHost::FloorDiv
            | MathHost::FloorMod
            | MathHost::Gcd => (vec![Int, Int], Int),
            MathHost::IClamp => (vec![Int, Int, Int], Int),
            MathHost::IAbs | MathHost::ISign => (vec![Int], Int),
        }
    }
}

/// How a host call is lowered.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Lowering {
    Math(MathHost),
    /// Through the table, at the slot `slot::HOST + index` of the shim numbering of the program.
    Shim,
}

/// The host function a `CallHost` site names, checked.
#[derive(Clone, Debug)]
pub(super) struct HostCall {
    pub id: HostFnId,
    /// `module.name`, for messages and the shim record.
    pub name: String,
    pub lowering: Lowering,
    pub params: Vec<Kind>,
    pub ret: Kind,
}

fn host_class_problem(prog: &Program, ty: &Ty, what: &str, f: &str) -> Option<String> {
    match ty {
        Ty::Adt(id, _) => {
            let def = &prog.types[id.0 as usize];
            if is_buffer_family(*id) {
                return Some(format!(
                    "{what} of `{f}` is a `{}`: the `(ptr, len)` pair of a view has no compiled \
                     form yet (row 8, compiled buffers)",
                    ty.render(&prog.types)
                ));
            }
            if !matches!(def.kind, TypeDefKind::HostClass) {
                return None;
            }
            Some(
                if matches!(def.name.as_str(), "AudioIO" | "Events" | "Transport") {
                    format!(
                        "{what} of `{f}` is a `{}`: its accessors lower to loads from the `IoBlock` \
                     (design 3.6), which come with the compiled buffers (row 8) and the `clap` \
                     package that declares the class; not yet built",
                        def.name
                    )
                } else {
                    format!(
                        "{what} of `{f}` is a host object (`{}`): that is a `Value::Host`, which \
                     compiled code never holds (design 8.3); take the numbers it needs",
                        def.name
                    )
                },
            )
        }
        _ => None,
    }
}

/// The host call of site `site` of `chunk`, or why compiled code cannot make it.
pub(super) fn host_call(prog: &Program, chunk: &Chunk, site: u16) -> Result<HostCall, String> {
    let Some(Site::Host(id, _, type_args)) = chunk.sites.get(usize::from(site)) else {
        return Err("a host call without its function".into());
    };
    let hf = prog
        .host_fns
        .get(id.0 as usize)
        .ok_or("a host function that the program does not declare")?;
    let name = format!("{}.{}", hf.module, hf.name);
    if !type_args.is_empty() || !hf.type_params.is_empty() {
        return Err(format!("`{name}` is generic: no compiled form"));
    }
    if hf.ext.is_some() {
        return Err(format!("`{name}` is a function of an `extern` block"));
    }
    if !hf.realtime {
        return Err(format!(
            "`{name}` is not marked realtime: only a function whose host promised that it \
             neither allocates nor blocks can be called from compiled code"
        ));
    }
    let def = &prog.fns[hf.f.0 as usize];
    // The refusals that name the reason come before the generic "no compiled form".
    for (i, p) in def.sig.params.iter().enumerate() {
        let what = if i == 0 && def.name.contains('.') {
            "the receiver".to_string()
        } else {
            format!("parameter {i}")
        };
        if let Some(why) = host_class_problem(prog, p, &what, &name) {
            return Err(why);
        }
    }
    if let Some(why) = host_class_problem(prog, &def.sig.ret, "the result", &name) {
        return Err(why);
    }
    let mut params = Vec::new();
    for (i, p) in def.sig.params.iter().enumerate() {
        let k = kind_of(prog, p).map_err(|e| format!("parameter {i} of `{name}`: {e}"))?;
        params.push(k);
    }
    let ret = kind_of(prog, &def.sig.ret).map_err(|e| format!("the result of `{name}`: {e}"))?;
    let math = (hf.module == format!("{STD_PREFIX}math"))
        .then(|| MathHost::from_name(&hf.name))
        .flatten();
    let lowering = match math {
        Some(m) => {
            let (want_params, want_ret) = m.signature();
            if params != want_params || ret != want_ret {
                return Err(format!(
                    "`{name}` does not have the signature of the standard library's"
                ));
            }
            Lowering::Math(m)
        }
        None => {
            if params
                .iter()
                .any(|k| !matches!(k, Kind::Int | Kind::Float | Kind::Bool))
                || !matches!(ret, Kind::Unit | Kind::Int | Kind::Float | Kind::Bool)
            {
                return Err(format!(
                    "`{name}` takes or returns a kind a shim cannot: a shim has `int`, `float` \
                     and `bool` parameters and an `int`, `float`, `bool` or `()` result"
                ));
            }
            Lowering::Shim
        }
    };
    Ok(HostCall {
        id: *id,
        name,
        lowering,
        params,
        ret,
    })
}

/// The function that stands for a `MathFn` operation: its slot, by position in `MathFn::ALL`.
pub(super) fn math_fn_index(f: MathFn) -> usize {
    MathFn::ALL
        .iter()
        .position(|g| *g == f)
        .expect("every MathFn is in ALL")
}

/// A numeric method (`x.floor()`, `a.min(b)`) that compiled code lowers, with the kinds of its
/// operands (the receiver first) and of its result. The methods of a `float` and of an `int`
/// that need no allocation and no panic message beyond a fault code: the rest (`checked_*`,
/// `saturating_*`, `pow`, the narrow integer types and `f32`) wait for their own rows.
#[derive(Clone, Debug)]
pub(super) struct NumCall {
    pub m: NumMethod,
    pub num: Num,
    pub params: Vec<Kind>,
    pub ret: Kind,
}

/// The numeric method of the `Intrinsic` site `site` of `chunk`.
pub(super) fn num_call(chunk: &Chunk, site: u16) -> Result<NumCall, String> {
    let Some(Site::Intrinsic { which, argc }) = chunk.sites.get(usize::from(site)) else {
        return Err("an intrinsic call without its site".into());
    };
    let Intrinsic::NumMethod(m, num) = which else {
        return Err(format!("the intrinsic {which:?} has no compiled form yet"));
    };
    let (m, num) = (*m, *num);
    use Kind::{Bool, Float, Int};
    use NumMethod as M;
    let (params, ret) = match (num, m) {
        (Num::Float, M::Abs | M::Sqrt | M::Floor | M::Ceil | M::Round) => (vec![Float], Float),
        (Num::Float, M::IsNan) => (vec![Float], Bool),
        (Num::Float, M::Min | M::Max) => (vec![Float, Float], Float),
        (Num::Float, M::Clamp) => (vec![Float, Float, Float], Float),
        (Num::Int(IntTy::I64), M::Abs) => (vec![Int], Int),
        (
            Num::Int(IntTy::I64),
            M::Min | M::Max | M::WrappingAdd | M::WrappingSub | M::WrappingMul,
        ) => (vec![Int, Int], Int),
        (Num::Int(IntTy::I64), M::Clamp) => (vec![Int, Int, Int], Int),
        _ => {
            return Err(format!(
                "the method {m:?} on {num:?} has no compiled form yet (row 9: `NumMethod`)"
            ));
        }
    };
    if usize::from(*argc) != params.len() {
        return Err(format!("{m:?} with {argc} arguments"));
    }
    Ok(NumCall {
        m,
        num,
        params,
        ret,
    })
}

/// The record of the shim of host function `id` at `slot` (the function passed [`host_call`]).
pub(super) fn shim_use(prog: &Program, id: HostFnId, slot: u32) -> super::ShimUse {
    let hf = &prog.host_fns[id.0 as usize];
    let def = &prog.fns[hf.f.0 as usize];
    let ty = |t: &Ty| match kind_of(prog, t) {
        Ok(Kind::Int) => ShimTy::Int,
        Ok(Kind::Float) => ShimTy::Float,
        Ok(Kind::Bool) => ShimTy::Bool,
        _ => ShimTy::Unit,
    };
    super::ShimUse {
        host_fn: id,
        name: format!("{}.{}", hf.module, hf.name),
        slot,
        params: def.sig.params.iter().map(ty).collect(),
        ret: ty(&def.sig.ret),
    }
}

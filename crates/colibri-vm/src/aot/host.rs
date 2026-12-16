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
//!   the interface name `std.math` and checked against the signature the standard library
//!   registers. The name cannot be spoofed: no program declares a host module, `Vm::module` and
//!   `#[colibri::module]` bindings refuse `std` names, a binding's `.cbi` must describe its own key,
//!   and a second registration of a function is refused, so `std.math.floor` is `colibri-std`'s
//!   (a host module that is also called `math` is `math`, called through shims). An embedder that
//!   registers `std.math` itself with `Vm::std_module` stands in for the standard library and must
//!   keep the meaning of its functions, as it must for the `@op` ones.
//! * **Any other realtime host function** is a *shim*: a C-ABI function `extern "C" fn(io: *mut
//!   IoBlock, params..) -> ret` that the host provides ([`colibri_rt_abi::RtShim`]) and that
//!   compiled code calls through a slot of the table the compiler numbers from `slot::HOST` (the
//!   order of `HostFnId`, recorded in [`super::Compiled::shims`]). Its parameters and result are
//!   `int`, `float` and `bool`; the `(ptr, len)` pairs of the views come with the bindings that
//!   need them (the host package).
//!   A receiver or parameter that needs a `Value::Host` is refused (design 8.3: no `Value::Host`
//!   is ever an argument or a graph node), and so are the `AudioIO`, `Events` and `Transport`
//!   classes, whose accessors lower to `IoBlock` loads (design 3.6) in the row that builds them.

use colibri_check::hir::{Builtin, HostFnId, Intrinsic, MathFn, Num, NumMethod, Program};
use colibri_check::host::STD_PREFIX;
use colibri_check::types::{IntTy, Ty};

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
    let mut params = Vec::new();
    for (i, p) in def.sig.params.iter().enumerate() {
        let what = if i == 0 && def.name.contains('.') {
            "the receiver".to_string()
        } else {
            format!("parameter {i}")
        };
        let k = kind_of(prog, p).map_err(|e| format!("{what} of `{name}`: {e}"))?;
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
                     and `bool` parameters and an `int`, `float`, `bool` or `()` result (a buffer \
                     or a view is three machine values, whose C signature comes with the \
                     bindings of a plug-in host package, not yet built)"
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
/// operands (the receiver first) and of its result: every method of a `float` and of an `int` that
/// the `@realtime` pass admits (design 6.2: all but `checked_*`, whose success is a boxed
/// `Option`). The narrow integer types and `f32` as values of their own are M2.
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
        (Num::Int(IntTy::I64), M::SaturatingAdd | M::SaturatingSub | M::SaturatingMul | M::Pow) => {
            (vec![Int, Int], Int)
        }
        _ => {
            return Err(format!(
                "the method {m:?} on {num:?} has no compiled form: `checked_*` is refused by the \
                 `@realtime` pass, and `f32` and the narrow integer types as values of their own \
                 are M2"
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

/// What an `Intrinsic` instruction is, for the compiler: a numeric method, a conversion, or the
/// two that end in a fault record: `panic("literal")` and `assert(cond, "literal")` (the message
/// is the string literal in the argument window).
#[derive(Clone, Debug)]
pub(super) enum IntrinsicCall {
    Num(NumCall),
    Convert(ConvCall),
    Panic,
    Assert,
}

impl IntrinsicCall {
    /// The kinds of the arguments and of the result.
    pub fn signature(&self) -> (Vec<Kind>, Kind) {
        match self {
            IntrinsicCall::Num(n) => (n.params.clone(), n.ret.clone()),
            IntrinsicCall::Convert(c) => (vec![c.param.clone()], c.ret.clone()),
            IntrinsicCall::Panic => (vec![Kind::Lit(0)], Kind::Unit),
            IntrinsicCall::Assert => (vec![Kind::Bool, Kind::Lit(0)], Kind::Unit),
        }
    }
}

/// The intrinsic of the `Intrinsic` site `site` of `chunk`.
pub(super) fn intrinsic_call(chunk: &Chunk, site: u16) -> Result<IntrinsicCall, String> {
    match chunk.sites.get(usize::from(site)) {
        Some(Site::Intrinsic {
            which: Intrinsic::Convert { from, to },
            argc,
        }) => {
            if *argc != 1 {
                return Err(format!("a conversion with {argc} arguments"));
            }
            convert_call(*from, *to).map(IntrinsicCall::Convert)
        }
        Some(Site::Intrinsic {
            which: Intrinsic::Panic,
            argc,
        }) => {
            if *argc != 1 {
                return Err(format!("a `panic` with {argc} arguments"));
            }
            Ok(IntrinsicCall::Panic)
        }
        Some(Site::Intrinsic {
            which: Intrinsic::Assert,
            argc,
        }) => {
            if *argc != 2 {
                return Err(format!("an `assert` with {argc} arguments"));
            }
            Ok(IntrinsicCall::Assert)
        }
        _ => num_call(chunk, site).map(IntrinsicCall::Num),
    }
}

/// How a conversion `to(x)` is lowered: every one the allow-list admits (design 6.2: `Convert`),
/// between `int`, `float`, `f32` and the integer types that are not `u64`. Every integer is an
/// `i64` in a register (a narrow one holds its value, sign- or zero-extended: the element of a
/// buffer of `i32` or `u8`), so a conversion to an integer type is a range check and no
/// instruction. `u64` has its own `Value` and no kind of its own: it waits for the narrow types
/// as values (M2).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Conv {
    /// The same value (`int(x)` of an `int`, `float(x)` of a `float`, `f32(x)` of an `f32`, an
    /// integer to a type that holds all of its range).
    Same,
    /// An `f32` becomes a `float` (exact: `fpromote`).
    F32ToFloat,
    /// A `float` is rounded to an `f32` (`fdemote`, round to nearest even, as `as f32`).
    FloatToF32,
    /// An integer becomes the nearest `float` (`fcvt_from_sint`, as `as f64`).
    IntToFloat,
    /// An integer becomes the nearest `f32` (`fcvt_from_sint`, one rounding, as `as f32`).
    IntToF32,
    /// An integer is checked to fit the type (the value stays an `i64` in a register): the
    /// `CONVERT` fault otherwise.
    IntToInt(IntTy),
    /// A `float` is truncated toward zero into the type; `nan` and a value outside it are the
    /// `CONVERT` fault.
    FloatToInt(IntTy),
    /// The same from an `f32` (widened first, exactly).
    F32ToInt(IntTy),
}

/// A conversion that compiled code lowers.
#[derive(Clone, Debug)]
pub(super) struct ConvCall {
    pub how: Conv,
    pub param: Kind,
    pub ret: Kind,
}

/// Whether integer type `ty` has a value in a register (every one but `u64`).
fn int_in_register(ty: IntTy) -> bool {
    ty != IntTy::U64
}

fn convert_call(from: Num, to: Num) -> Result<ConvCall, String> {
    use Kind::{Float, Int};
    let (how, param, ret) = match (from, to) {
        (Num::Float, Num::Float) => (Conv::Same, Float, Float),
        (Num::F32, Num::F32) => (Conv::Same, Kind::F32, Kind::F32),
        (Num::F32, Num::Float) => (Conv::F32ToFloat, Kind::F32, Float),
        (Num::Float, Num::F32) => (Conv::FloatToF32, Float, Kind::F32),
        (Num::Int(a), Num::Float) if int_in_register(a) => (Conv::IntToFloat, Int, Float),
        (Num::Int(a), Num::F32) if int_in_register(a) => (Conv::IntToF32, Int, Kind::F32),
        (Num::Int(a), Num::Int(b)) if int_in_register(a) && int_in_register(b) => {
            // Every value of `a` is a value of `b`: nothing to check.
            let how = if a.min() >= b.min() && a.max() <= b.max() {
                Conv::Same
            } else {
                Conv::IntToInt(b)
            };
            (how, Int, Int)
        }
        (Num::Float, Num::Int(b)) if int_in_register(b) => (Conv::FloatToInt(b), Float, Int),
        (Num::F32, Num::Int(b)) if int_in_register(b) => (Conv::F32ToInt(b), Kind::F32, Int),
        _ => {
            return Err(format!(
                "the conversion from `{}` to `{}` has no compiled form: `u64` has no kind of its \
                 own yet (M2)",
                from.name(),
                to.name()
            ));
        }
    };
    Ok(ConvCall { how, param, ret })
}

/// The built-in of the `Builtin` site `site` of `chunk` and the number of its arguments.
pub(super) fn builtin_site(chunk: &Chunk, site: u16) -> Result<(Builtin, u16), String> {
    match chunk.sites.get(usize::from(site)) {
        Some(Site::Intrinsic {
            which: Intrinsic::Builtin(b),
            argc,
        }) => Ok((*b, *argc)),
        _ => Err("a built-in call without its site".into()),
    }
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

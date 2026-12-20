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
//!   IoBlock, [out: *mut RtView,] params..) -> ret` that the host provides
//!   ([`colibri_rt_abi::RtShim`]) and that compiled code calls through a slot of the table the
//!   compiler numbers from `slot::HOST` (the order of `HostFnId`, recorded in
//!   [`super::Compiled::shims`]). Its parameters may be any scalar (`int`, `float`, `bool`, `f32`,
//!   `i8`..`u64`), a view (`Slice[T]`, `SliceMut[T]`, or `Buffer[T]`, passed as `(ptr, len)`), or a
//!   `Value::Sync` handle (`Atomic[T]`, `ParamValues`, `Ring[T]`, `BufferSlot[T]`, passed as its
//!   payload pointer); its result may be any scalar, `()`, a view (written to `out: *mut RtView`),
//!   or an existing `Value::Sync` handle.
//!   A receiver or parameter that needs a `Value::Host` is refused (design 8.3: no `Value::Host`
//!   is ever an argument or a graph node).
//!
//! An **io class** (`@io @host class` in a host interface, core row 21) is the one host class that
//! has a compiled form: a value of it is the hidden `io` pointer, so it takes no slot of its own
//! ([`Kind::Io`]). Its methods are lowered in one of two ways:
//!
//! * a method marked `@io(accessor)` ([`IoAccessor`]) is **inline loads** from the `IoBlock`
//!   ([`Lowering::Io`]): the argument-free ones are a plain load (a `u32` field is zero-extended
//!   to `int`), the indexed ones compare the index with the count they are bounded by and fault
//!   with `BOUNDS` otherwise, and the views are `(pointer, frames)`;
//! * any other `@realtime` method is a shim with the receiver dropped: `extern "C" fn(io,
//!   [out: *mut RtView,] args..) -> ret` ([`Lowering::Shim`]).

use colibri_check::hir::{
    Builtin, HostFnDef, HostFnId, Intrinsic, IoAccessor, MathFn, Num, NumMethod, Program,
};
use colibri_check::host::STD_PREFIX;
use colibri_check::types::{
    ATOMIC_TYPE, BUFFER_SLOT_TYPE, BUFFER_TYPE, IntTy, PARAM_VALUES_TYPE, RING_TYPE,
    SLICE_MUT_TYPE, SLICE_TYPE, Ty, buffer_elem_code,
};
use colibri_core::buf::ElemKind;

use colibri_rt_abi::ShimTy;

use colibri_check::hir::IoTy;

use super::kinds::{IO_NOT_STORED, Kind, kind_of};
use crate::bytecode::{Chunk, Site};

/// The functions of the standard `math` module that are marked realtime and are not VM
/// operations (`Op::Math`): the 25 the compiler lowers. A test of `colibri-std` pins that the
/// module registers exactly these as realtime.
pub const MATH_HOST_FNS: [&str; 25] = [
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
    "to_bits",
    "from_bits",
    "f32_to_bits",
    "f32_from_bits",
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
    ToBits,
    FromBits,
    F32ToBits,
    F32FromBits,
}

impl MathHost {
    pub const ALL: [MathHost; 25] = [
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
        MathHost::ToBits,
        MathHost::FromBits,
        MathHost::F32ToBits,
        MathHost::F32FromBits,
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
        use Kind::{Bool, F32, Float, Int};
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
            MathHost::ToBits => (vec![Float], Int),
            MathHost::FromBits => (vec![Int], Float),
            MathHost::F32ToBits => (vec![F32], Int),
            MathHost::F32FromBits => (vec![Int], F32),
        }
    }
}

/// How a host call is lowered.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Lowering {
    Math(MathHost),
    /// Inline loads from the `IoBlock`: the method of an io class marked `@io(accessor)`.
    Io(IoAccessor),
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
    /// Shim parameter types (excluding any leading `@io` receiver); empty for `Math`/`Io`.
    pub shim_params: Vec<ShimTy>,
    /// Shim return type; `Unit` for `Math`/`Io`.
    pub shim_ret: ShimTy,
}

/// Maps a Colibri type allowed at a realtime host shim boundary to its [`ShimTy`].
pub(super) fn shim_ty_of(prog: &Program, ty: &Ty, is_return: bool) -> Result<ShimTy, String> {
    let elem = |args: &[Ty]| -> Result<ElemKind, String> {
        args.first()
            .and_then(buffer_elem_code)
            .and_then(ElemKind::from_u8)
            .ok_or_else(|| {
                format!(
                    "`{}` has an element type a shim cannot carry",
                    ty.render(&prog.types)
                )
            })
    };
    match ty {
        Ty::Unit if is_return => Ok(ShimTy::Unit),
        Ty::Bool => Ok(ShimTy::Bool),
        Ty::Float => Ok(ShimTy::Float),
        Ty::F32 => Ok(ShimTy::F32),
        Ty::Int(IntTy::I64) => Ok(ShimTy::Int),
        Ty::Int(IntTy::I8) => Ok(ShimTy::I8),
        Ty::Int(IntTy::I16) => Ok(ShimTy::I16),
        Ty::Int(IntTy::I32) => Ok(ShimTy::I32),
        Ty::Int(IntTy::U8) => Ok(ShimTy::U8),
        Ty::Int(IntTy::U16) => Ok(ShimTy::U16),
        Ty::Int(IntTy::U32) => Ok(ShimTy::U32),
        Ty::Int(IntTy::U64) => Ok(ShimTy::U64),
        Ty::Adt(id, args) if *id == SLICE_TYPE => Ok(match elem(args)? {
            ElemKind::F32 => ShimTy::SliceF32,
            ElemKind::F64 => ShimTy::SliceF64,
            ElemKind::I32 => ShimTy::SliceI32,
            ElemKind::I64 => ShimTy::SliceI64,
            ElemKind::U8 => ShimTy::SliceU8,
        }),
        Ty::Adt(id, args) if *id == SLICE_MUT_TYPE || (!is_return && *id == BUFFER_TYPE) => {
            Ok(match elem(args)? {
                ElemKind::F32 => ShimTy::SliceMutF32,
                ElemKind::F64 => ShimTy::SliceMutF64,
                ElemKind::I32 => ShimTy::SliceMutI32,
                ElemKind::I64 => ShimTy::SliceMutI64,
                ElemKind::U8 => ShimTy::SliceMutU8,
            })
        }
        Ty::Adt(id, _) if is_return && *id == BUFFER_TYPE => {
            Err("a shim cannot return a `Buffer` (return a `Slice` or `SliceMut`)".into())
        }
        Ty::Adt(id, args) if *id == ATOMIC_TYPE => match args.as_slice() {
            [Ty::Bool] => Ok(ShimTy::AtomicBool),
            [Ty::Int(IntTy::I64)] => Ok(ShimTy::AtomicInt),
            [Ty::Float] => Ok(ShimTy::AtomicFloat),
            _ => Err(format!(
                "`{}` has no compiled shim form",
                ty.render(&prog.types)
            )),
        },
        Ty::Adt(id, _) if *id == PARAM_VALUES_TYPE => Ok(ShimTy::ParamValues),
        Ty::Adt(id, _) if *id == RING_TYPE => {
            let _ = kind_of(prog, ty)?;
            Ok(ShimTy::Ring)
        }
        Ty::Adt(id, args) if *id == BUFFER_SLOT_TYPE => {
            let _ = kind_of(prog, ty)?;
            Ok(match elem(args)? {
                ElemKind::F32 => ShimTy::SlotF32,
                ElemKind::F64 => ShimTy::SlotF64,
                ElemKind::I32 => ShimTy::SlotI32,
                ElemKind::I64 => ShimTy::SlotI64,
                ElemKind::U8 => ShimTy::SlotU8,
            })
        }
        _ => Err(format!(
            "`{}` cannot cross a realtime host shim",
            ty.render(&prog.types)
        )),
    }
}

/// Whether parameter `i`, of kind `k`, is the `self` of a method of the io class that `k` names.
fn io_receiver(hf: &HostFnDef, i: usize, k: &Kind) -> bool {
    matches!(k, Kind::Io(t) if i == 0 && hf.receiver == Some(*t))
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
        let is_receiver = i == 0 && hf.receiver.is_some();
        let what = if is_receiver {
            "the receiver".to_string()
        } else {
            format!("parameter {i}")
        };
        let k = kind_of(prog, p).map_err(|e| format!("{what} of `{name}`: {e}"))?;
        // An io value is passed to the methods of its own class (the receiver) and nowhere else:
        // a function that takes one as an argument could keep it.
        if matches!(k, Kind::Io(_)) && !io_receiver(hf, i, &k) {
            return Err(format!(
                "{what} of `{name}` is an `@io` value: only the methods of an `@io` class take \
                 one, as their `self`"
            ));
        }
        params.push(k);
    }
    let ret = kind_of(prog, &def.sig.ret).map_err(|e| format!("the result of `{name}`: {e}"))?;
    if matches!(ret, Kind::Io(_)) {
        return Err(format!("the result of `{name}`: {IO_NOT_STORED}"));
    }
    let math = (hf.module == format!("{STD_PREFIX}math"))
        .then(|| MathHost::from_name(&hf.name))
        .flatten();
    let mut shim_params = Vec::new();
    let mut shim_ret = ShimTy::Unit;
    let lowering = match (math, hf.io) {
        (_, Some(acc)) => {
            // The checker validated the signature against the accessor; the compiler lowers
            // loads of fixed types and so checks it again, whoever built the program.
            let index = acc.index().map(|_| Kind::Int);
            // The exact type, not its kind: a `Buffer[f32]` has the kind of a `Slice[f32]` but is
            // not the lent view the accessor gives.
            let want_ty = match acc.result() {
                IoTy::Int => Ty::Int(IntTy::I64),
                IoTy::Float => Ty::Float,
                IoTy::Bool => Ty::Bool,
                IoTy::Slice => Ty::Adt(SLICE_TYPE, vec![Ty::F32]),
                IoTy::SliceMut => Ty::Adt(SLICE_MUT_TYPE, vec![Ty::F32]),
            };
            let ok = matches!(params.first(), Some(Kind::Io(_)))
                && params[1..].iter().cloned().eq(index)
                && def.sig.ret == want_ty;
            if !ok {
                return Err(format!(
                    "`{name}` is `@io({})` and does not have its signature `{}`",
                    acc.name(),
                    acc.signature_text()
                ));
            }
            Lowering::Io(acc)
        }
        (Some(m), None) => {
            let (want_params, want_ret) = m.signature();
            if params != want_params || ret != want_ret {
                return Err(format!(
                    "`{name}` does not have the signature of the standard library's"
                ));
            }
            Lowering::Math(m)
        }
        (None, None) => {
            // The receiver of a method of an io class is no parameter of the shim: the block is
            // the first argument of every one.
            let has_io_receiver = matches!(params.first(), Some(Kind::Io(_)));
            let skip = usize::from(has_io_receiver);
            for (i, t) in def.sig.params.iter().enumerate().skip(skip) {
                let sty = shim_ty_of(prog, t, false).map_err(|e| {
                    format!("`{name}` parameter {i} cannot be passed to a shim: {e}")
                })?;
                shim_params.push(sty);
            }
            shim_ret = shim_ty_of(prog, &def.sig.ret, true)
                .map_err(|e| format!("`{name}` result cannot be returned by a shim: {e}"))?;
            Lowering::Shim
        }
    };
    Ok(HostCall {
        id: *id,
        name,
        lowering,
        params,
        ret,
        shim_params,
        shim_ret,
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
/// operands (the receiver first) and of its result: every method of a `float`, an `f32` and an
/// integer type that the `@realtime` pass admits (design 6.2: all but `checked_*`, whose success
/// is a boxed `Option`).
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
        (Num::F32, M::Abs | M::Sqrt | M::Floor | M::Ceil | M::Round) => {
            (vec![Kind::F32], Kind::F32)
        }
        (Num::F32, M::IsNan) => (vec![Kind::F32], Bool),
        (Num::F32, M::Min | M::Max) => (vec![Kind::F32, Kind::F32], Kind::F32),
        (Num::F32, M::Clamp) => (vec![Kind::F32, Kind::F32, Kind::F32], Kind::F32),
        (Num::Int(_), M::Abs) => (vec![Int], Int),
        (Num::Int(_), M::Min | M::Max | M::WrappingAdd | M::WrappingSub | M::WrappingMul) => {
            (vec![Int, Int], Int)
        }
        (Num::Int(_), M::Clamp) => (vec![Int, Int, Int], Int),
        (Num::Int(_), M::SaturatingAdd | M::SaturatingSub | M::SaturatingMul | M::Pow) => {
            (vec![Int, Int], Int)
        }
        _ => {
            return Err(format!(
                "the method {m:?} on {num:?} has no compiled form: `checked_*` is refused by the \
                 `@realtime` pass"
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
            IntrinsicCall::Panic => (vec![Kind::Str(Some(0))], Kind::Unit),
            IntrinsicCall::Assert => (vec![Kind::Bool, Kind::Str(Some(0))], Kind::Unit),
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
/// between `int`, `float`, `f32` and every integer type. Every integer is an `i64` in a register
/// (a narrow one holds its value, sign- or zero-extended: the element of a buffer of `i32` or
/// `u8`; a `u64` its 64 bits), so a conversion to an integer type is a range check and no
/// instruction.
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
    /// A signed integer of a type that has negative values becomes a `u64`: negative is the
    /// `CONVERT` fault.
    IntToU64,
    /// A `u64` becomes an integer type that does not hold all of it (as an unsigned number it
    /// must not exceed the type's maximum): the `CONVERT` fault otherwise.
    U64ToInt(IntTy),
    /// A `u64` becomes the nearest `float` (`fcvt_from_uint`).
    U64ToFloat,
    /// A `u64` becomes the nearest `f32` (one rounding).
    U64ToF32,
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

fn convert_call(from: Num, to: Num) -> Result<ConvCall, String> {
    use Kind::{Float, Int};
    let (how, param, ret) = match (from, to) {
        (Num::Float, Num::Float) => (Conv::Same, Float, Float),
        (Num::F32, Num::F32) => (Conv::Same, Kind::F32, Kind::F32),
        (Num::F32, Num::Float) => (Conv::F32ToFloat, Kind::F32, Float),
        (Num::Float, Num::F32) => (Conv::FloatToF32, Float, Kind::F32),
        (Num::Int(IntTy::U64), Num::Float) => (Conv::U64ToFloat, Int, Float),
        (Num::Int(IntTy::U64), Num::F32) => (Conv::U64ToF32, Int, Kind::F32),
        (Num::Int(_), Num::Float) => (Conv::IntToFloat, Int, Float),
        (Num::Int(_), Num::F32) => (Conv::IntToF32, Int, Kind::F32),
        (Num::Int(a), Num::Int(b)) => {
            // Every value of `a` is a value of `b`: nothing to check.
            let how = if a.min() >= b.min() && a.max() <= b.max() {
                Conv::Same
            } else if b == IntTy::U64 {
                Conv::IntToU64
            } else if a == IntTy::U64 {
                Conv::U64ToInt(b)
            } else {
                Conv::IntToInt(b)
            };
            (how, Int, Int)
        }
        (Num::Float, Num::Int(b)) => (Conv::FloatToInt(b), Float, Int),
        (Num::F32, Num::Int(b)) => (Conv::F32ToInt(b), Kind::F32, Int),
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
    // The receiver of a method of an io class is the block, which every shim is given first.
    let io_receiver = def
        .sig
        .params
        .first()
        .and_then(|t| kind_of(prog, t).ok())
        .is_some_and(|k| io_receiver(hf, 0, &k));
    super::ShimUse {
        host_fn: id,
        name: format!("{}.{}", hf.module, hf.name),
        slot,
        params: def
            .sig
            .params
            .iter()
            .skip(usize::from(io_receiver))
            .map(|t| shim_ty_of(prog, t, false).expect("host_call validated shim params"))
            .collect(),
        ret: shim_ty_of(prog, &def.sig.ret, true).expect("host_call validated shim return"),
    }
}

//! The machine-code signatures of the functions that compiled code calls, derived from their Rust
//! types.
//!
//! Compiled code calls the helpers of `helpers.rs` (and, for a call through the scalar entry,
//! another compiled chunk) through a pointer, with a Cranelift signature that says how the
//! arguments travel. Nothing checks that signature against the function: a wrong one is an
//! undefined call, silent on the machine where the two happen to agree. So no signature of a call
//! is written by hand. [`host1`] to [`host7`] take the function itself (as an `unsafe extern "C"
//! fn` pointer: a function item of a different type is a compile error) and make the signature
//! from its parameter and return types, by [`AbiTy`]. The same goes for the entry point of a
//! compiled chunk ([`AbiFn::shape`] of `NativeFn`) and of a leaf loop (`LeafFn`).
//!
//! Only the types that the helpers take are [`AbiTy`]: pointers, `u32`, `i32`, `u64`, `i64`,
//! `usize`. A `bool`, `u8` or `u16` has no impl: how a caller extends a narrow argument is the
//! platform's business, and nothing here needs it.
//!
//! The fields of Rust structs that compiled code loads and stores (`NativeCtx`, `FastSlot`,
//! `NativeRec`, `LeafArgs`) are typed the same way: [`Field`], made by `field!` (in `native/mod.rs`)
//! from `offset_of!` and the field's exact Rust type, carries the offset and the Cranelift type of
//! the access, so the width of a load or store is never a literal at the site.

use cranelift_codegen::ir::types::{I32, I64};
use cranelift_codegen::ir::{AbiParam, InstBuilder, MemFlagsData, Signature, Type, Value};
use cranelift_codegen::isa::CallConv;
use cranelift_frontend::FunctionBuilder;

/// The most parameters of a function that compiled code calls.
const MAX_PARAMS: usize = 8;

// Pointers are passed as `I64`.
const _: () = assert!(std::mem::size_of::<usize>() == 8);

/// A Rust type that travels as a Cranelift integer type.
pub(super) trait AbiTy {
    const TY: Type;
}

impl<T> AbiTy for *const T {
    const TY: Type = I64;
}
impl<T> AbiTy for *mut T {
    const TY: Type = I64;
}
impl AbiTy for u32 {
    const TY: Type = I32;
}
impl AbiTy for i32 {
    const TY: Type = I32;
}
impl AbiTy for u64 {
    const TY: Type = I64;
}
impl AbiTy for i64 {
    const TY: Type = I64;
}
impl AbiTy for usize {
    const TY: Type = I64;
}

/// A field of a Rust struct that compiled code loads or stores: its offset in the struct and the
/// Cranelift type of the access, which is the [`AbiTy`] of the field's Rust type (so its size).
/// Made by `field!`, which checks the field's exact type; the access goes through [`Field::load`]
/// and [`Field::store`], which take the width from here.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct Field {
    pub off: i32,
    pub ty: Type,
}

impl Field {
    /// The field of the struct at `base`.
    pub(super) fn load(
        self,
        b: &mut FunctionBuilder<'_>,
        flags: MemFlagsData,
        base: Value,
    ) -> Value {
        b.ins().load(self.ty, flags, base, self.off)
    }

    /// Writes `v`, which must be of the field's type (a narrower or wider value would write
    /// fewer or more bytes than the field has), into the field of the struct at `base`.
    pub(super) fn store(
        self,
        b: &mut FunctionBuilder<'_>,
        flags: MemFlagsData,
        v: Value,
        base: Value,
    ) {
        assert_eq!(
            b.func.dfg.value_type(v),
            self.ty,
            "the width of a store to a field"
        );
        b.ins().store(flags, v, base, self.off);
    }

    /// The same field of the struct `delta` bytes from `base` (`NativeRec`: the record below the
    /// top).
    pub(super) const fn shifted(self, delta: i32) -> Field {
        Field {
            off: self.off + delta,
            ty: self.ty,
        }
    }
}

/// The parameter and return types of a function, as Cranelift has them.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(super) struct Shape {
    params: [Type; MAX_PARAMS],
    n: u8,
    ret: Type,
}

impl Shape {
    pub(super) fn params(&self) -> &[Type] {
        &self.params[..usize::from(self.n)]
    }

    /// The signature, in the calling convention of the module.
    pub(super) fn signature(&self, call_conv: CallConv) -> Signature {
        let mut s = Signature::new(call_conv);
        s.params
            .extend(self.params().iter().map(|t| AbiParam::new(*t)));
        s.returns.push(AbiParam::new(self.ret));
        s
    }
}

/// An `unsafe extern "C" fn` pointer type, which knows its [`Shape`].
pub(super) trait AbiFn {
    fn shape() -> Shape;
}

/// A function that compiled code calls: its address, and what its signature is.
#[derive(Clone, Copy, Debug)]
pub(super) struct Host {
    pub addr: usize,
    pub shape: Shape,
}

macro_rules! abi_fns {
    ($($host:ident($($a:ident),*);)*) => {$(
        impl<R: AbiTy, $($a: AbiTy),*> AbiFn for unsafe extern "C" fn($($a),*) -> R {
            fn shape() -> Shape {
                #[allow(unused_mut)]
                let mut params = [R::TY; MAX_PARAMS];
                #[allow(unused_mut)]
                let mut n = 0u8;
                $( params[usize::from(n)] = $a::TY; n += 1; )*
                let _ = n;
                Shape { params, n, ret: R::TY }
            }
        }

        /// The function `f`, called with this many arguments.
        #[allow(clippy::too_many_arguments)]
        pub(super) fn $host<R: AbiTy, $($a: AbiTy),*>(
            f: unsafe extern "C" fn($($a),*) -> R,
        ) -> Host {
            Host {
                addr: f as usize,
                shape: <unsafe extern "C" fn($($a),*) -> R as AbiFn>::shape(),
            }
        }
    )*};
}

abi_fns! {
    host1(A);
    host2(A, B);
    host3(A, B, C);
    host4(A, B, C, D);
    host5(A, B, C, D, E);
    host6(A, B, C, D, E, F);
    host7(A, B, C, D, E, F, G);
}

// `AbiFn` for the entry point of a compiled chunk and of a leaf loop is `host*`'s same impl: the
// arity-5 and arity-1 ones above. (There is no arity-8 impl: `MAX_PARAMS` is the room of
// `Shape`, one more than any function here takes.)

#[cfg(test)]
mod tests {
    use super::*;

    unsafe extern "C" fn two(_: *mut u8, _: u32) -> u32 {
        0
    }
    unsafe extern "C" fn mixed(_: *const u8, _: i64, _: u64, _: i32, _: usize) -> usize {
        0
    }

    #[test]
    fn a_signature_is_made_from_the_types_of_the_function() {
        let h = host2(two);
        assert_eq!(h.shape.params(), &[I64, I32]);
        assert_eq!(
            h.shape.signature(CallConv::SystemV).returns[0].value_type,
            I32
        );
        assert_eq!(h.addr, two as *const () as usize);
        let m = host5(mixed);
        assert_eq!(m.shape.params(), &[I64, I64, I64, I32, I64]);
        let s = m.shape.signature(CallConv::SystemV);
        assert_eq!(s.params.len(), 5);
        assert_eq!(s.returns.len(), 1);
        assert_eq!(s.returns[0].value_type, I64);
    }

    #[test]
    fn each_abi_type_is_as_wide_as_its_rust_type() {
        fn width<T: AbiTy>() -> (u32, usize) {
            (T::TY.bytes(), std::mem::size_of::<T>())
        }
        for (ty, rust) in [
            width::<*const u8>(),
            width::<*mut u8>(),
            width::<u32>(),
            width::<i32>(),
            width::<u64>(),
            width::<i64>(),
            width::<usize>(),
        ] {
            assert_eq!(ty as usize, rust);
        }
    }

    fn builder_test(f: impl FnOnce(&mut FunctionBuilder<'_>, Value)) {
        use cranelift_codegen::ir::{Function, UserFuncName};
        use cranelift_frontend::FunctionBuilderContext;
        let mut func = Function::with_name_signature(
            UserFuncName::default(),
            Signature::new(CallConv::SystemV),
        );
        let mut fctx = FunctionBuilderContext::new();
        let mut b = FunctionBuilder::new(&mut func, &mut fctx);
        let block = b.create_block();
        b.switch_to_block(block);
        let base = b.ins().iconst(I64, 0);
        f(&mut b, base);
    }

    #[test]
    fn a_field_is_accessed_with_the_width_of_its_rust_type() {
        use crate::native::{FastSlot, NativeCtx, NativeRec, SCRATCH};
        let nregs = field!(FastSlot, nregs: u32);
        assert_eq!(nregs.off as usize, std::mem::offset_of!(FastSlot, nregs));
        assert_eq!(nregs.ty, I32);
        assert_eq!(field!(FastSlot, steps: i64).ty, I64);
        assert_eq!(field!(NativeRec, base: usize).ty, I64);
        assert_eq!(field!(NativeCtx, rec_top: *mut NativeRec).ty, I64);
        assert_eq!(field!(NativeCtx, scratch: [i64; SCRATCH]).ty, I64);
        builder_test(|b, base| {
            let v = nregs.load(b, MemFlagsData::trusted(), base);
            assert_eq!(b.func.dfg.value_type(v), I32);
            nregs.store(b, MemFlagsData::trusted(), v, base);
        });
    }

    #[test]
    #[should_panic(expected = "the width of a store to a field")]
    fn a_store_of_another_width_than_the_field_is_refused() {
        let steps = field!(crate::native::FastSlot, steps: i64);
        builder_test(|b, base| {
            let narrow = b.ins().iconst(I32, 1);
            steps.store(b, MemFlagsData::trusted(), narrow, base);
        });
    }

    #[test]
    fn the_entry_points_have_the_signature_the_lowering_assumes() {
        use crate::native::{MAX_FAST_PARAMS, NativeFn};
        let s = <NativeFn as AbiFn>::shape();
        // The context, the entry index, then the scalar entry's arguments (raw payloads).
        let mut want = vec![I64, I32];
        want.extend(std::iter::repeat_n(I64, MAX_FAST_PARAMS));
        assert_eq!(s.params(), want.as_slice());
        assert_eq!(s.signature(CallConv::SystemV).returns[0].value_type, I32);
    }
}

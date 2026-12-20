//! The `repr(C)` types that compiled real-time code and the code that calls it share (real-time
//! design 3.6 and 7.4): the [`IoBlock`] that every compiled function takes as its first argument,
//! and the [`Fault`] record it writes into the block.
//!
//! The crate has no dependencies and is `no_std`: the Rust layer of a plugin and the compiler
//! (`colibri-vm`, feature `aot`) use the same definition, so a layout change is one edit. The whole
//! block of the design is defined here, so the offset of every field (the fault record is the
//! last, after `budget`) is final: the row that fills the block in (7b) adds constructors and the
//! slots of [`RtTable`], not fields in the middle. Anything that changes the layout bumps
//! [`IOBLOCK_ABI`], and the compiler records `abi`, `size` and the offsets it uses in the layout
//! contract of `colibri-core` (the `io.*` entries), so a stale object is refused.
//!
//! The [`slot`] module fixes the numbers of the [`RtTable`] (7.4.5): the table is the only way
//! compiled code reaches the runtime (the math wrappers, the host shims), so these numbers are
//! part of [`IOBLOCK_ABI`] and of the layout contract (`io.rt.slot.*`). With the feature `rt` the
//! crate also has the other side: the wrappers themselves (over the `libm` crate, never the
//! platform's), the shim guard that turns a panic into the `SHIM_PANIC` fault, and the builder
//! that fills a table (module [`rt`]). Without it the crate has no dependencies.
//!
//! Only 64-bit targets are supported, like the rest of the layout contract.
#![no_std]

#[cfg(feature = "rt")]
extern crate alloc;
#[cfg(feature = "rt")]
extern crate std;

pub mod hash;
pub mod object;
#[cfg(feature = "rt")]
pub mod rt;

use core::mem::{offset_of, size_of};

/// The version of the [`IoBlock`] layout. Bumped on any change to a type of this crate that
/// compiled code reads or writes. The object carries the number it was compiled against.
///
/// 4: compiled code reads `consts` (the [`ConstEntry`] table of module values, row 12 part 2),
/// and its offset and the entry's size and offsets (`io.consts`, `io.const.*`) joined the layout
/// numbers.
///
/// 5: the TSan hook slots of the table (`slot::TSAN_*`, 192..204, row 14) are named in the layout
/// numbers (`io.rt.slot.tsan_*`); a hook-mode object reaches the sanitizer's functions through
/// them, a production table has them null.
///
/// 6: two more TSan hook slots (`slot::TSAN_ACQUIRE`, `slot::TSAN_RELEASE`, row 10): the
/// release and acquire annotations (`__tsan_release(addr)`, `__tsan_acquire(addr)`) that a
/// hook-mode object calls around the index accesses of a `Ring`, which are atomic instructions
/// TSan cannot see. The Rust side of the ring uses real atomics, so the annotations pair with them.
///
/// 7: one more math slot (`slot::FMOD`, row 9 part 3): `x % y` of two `float`s and of two `f32`s
/// (widened), the `libm` crate's `fmod`. The integer types other than `int` and `f32` as values of
/// compiled code add no field and no other slot.
///
/// 8: one more slot (`slot::STR_EQ`, row 3.1 b), the first of the string range `224..256`:
/// `colibri_rt_str_eq(a_ptr, a_len, b_ptr, b_len)`, the byte comparison of two `str` values of
/// compiled code. A `str` is a `(ptr, len)` pair there (design 7.4.6); the layout numbers it is read
/// with (`str.ptr`, `str.len`, `str.data`) were already in the contract. The const table has a new
/// kind, [`CONST_STR`](crate::CONST_STR), whose payload is the address of the `Value::Str` that
/// the instance's table holds.
pub const IOBLOCK_ABI: u32 = 8;

/// The loop budget of one call, as the compiler derives it for an entry (design 7.4.4):
/// `base + per_frame * frames + per_event * events`, at most `max`. The object record holds one
/// for each entry; the Rust layer applies it before every call and stores the result in
/// [`IoBlock::budget`]. `base` covers the fixed work of a call (channel loops, the setup of an
/// event loop), `per_frame` the work for each frame and `per_event` the work for each event, so
/// that an event-only part (`frames == 0`) still gets `base + per_event * events`.
///
/// `max` is the cap of the build (`--budget-max`): no call is given more, whatever its counts, so
/// that a runaway loop always faults in bounded time even where the estimate is huge (nested
/// loops whose counts the build cannot read). A build with the budget on records a `max` below
/// `i64::MAX` and no other number above it; one with the budget switched off records
/// [`BudgetHint::UNLIMITED`], which gives `i64::MAX` for any counts.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct BudgetHint {
    pub base: u64,
    pub per_frame: u64,
    pub per_event: u64,
    /// The most any call is given.
    pub max: u64,
}

impl BudgetHint {
    /// What an object built without the budget records: no limit.
    pub const UNLIMITED: BudgetHint = BudgetHint {
        base: i64::MAX as u64,
        per_frame: 0,
        per_event: 0,
        max: i64::MAX as u64,
    };

    /// The value for [`IoBlock::budget`] of a call with `frames` frames and `events` events:
    /// saturating, at most `max` (and at most `i64::MAX`), never negative, and at least `base`
    /// when `base` is within `max` (a record always has it so).
    pub fn for_call(&self, frames: u32, events: u32) -> i64 {
        let total = self
            .base
            .saturating_add(self.per_frame.saturating_mul(u64::from(frames)))
            .saturating_add(self.per_event.saturating_mul(u64::from(events)))
            .min(self.max);
        i64::try_from(total).unwrap_or(i64::MAX)
    }
}

/// `Fault::code` of a call that did not fault.
pub const FAULT_NONE: u32 = 0;
/// Integer overflow (every build, DESIGN 5.1), including `MIN / -1`.
pub const FAULT_OVERFLOW: u32 = 1;
/// Division or remainder by zero.
pub const FAULT_DIV_ZERO: u32 = 2;
/// An index out of range (lists, buffers and their views, `IoBlock` accessors). `aux` packs the length in its high 32
/// bits (at most `u32::MAX`) and the index in its low 32 bits as an `i32`, saturated: an index
/// beyond the `i32` range reads as `i32::MIN` or `i32::MAX`, never as an index in range.
pub const FAULT_BOUNDS: u32 = 3;
/// A write to a list under iteration.
pub const FAULT_HELD_LIST: u32 = 4;
/// A write to a frozen (`const` or `Shared`) object, list or buffer (an element store or a bulk
/// operation).
pub const FAULT_FROZEN_WRITE: u32 = 5;
/// `panic("literal")`; `aux` is the index of the literal.
pub const FAULT_PANIC: u32 = 6;
/// A failed `assert(cond, "literal")`; `aux` is the index of the message, in the same table as a
/// panic's.
pub const FAULT_ASSERT: u32 = 7;
/// The loop budget ran out (design 7.4.4): `io.budget` could not pay the back edge of a `while`
/// or the trip count of a counted `for`.
pub const FAULT_BUDGET: u32 = 8;
/// A failed conversion (`int(NaN)`, out of range, a failing narrowing).
pub const FAULT_CONVERT: u32 = 9;
/// An intrinsic's refusal: an empty `clamp` range, a negative exponent of `pow`, or a bulk operation of buffers (`copy_from`,
/// `add_from`, `scale_from`) whose two lengths differ; then `aux` packs the destination's length
/// in its high 32 bits and the source's in its low 32 bits, each saturated at `u32::MAX`.
pub const FAULT_INTRINSIC: u32 = 10;
/// A panic caught inside a runtime shim.
pub const FAULT_SHIM_PANIC: u32 = 11;
/// A `Dyn` call whose receiver's class is none of the implementations compiled into the object (design 7.3,
/// 8.3): `aux` is the receiver's class id. The activate-time walk makes it unreachable for a graph
/// it accepted; it is the defined answer where an interpreter would have looked the method up.
pub const FAULT_DISPATCH: u32 = 12;
/// One past the last code of this version of the block.
pub const FAULT_CODES: u32 = 13;

/// The name of a fault code, for logs and tests.
pub const fn fault_name(code: u32) -> &'static str {
    match code {
        FAULT_NONE => "none",
        FAULT_OVERFLOW => "overflow",
        FAULT_DIV_ZERO => "division by zero",
        FAULT_BOUNDS => "bounds",
        FAULT_HELD_LIST => "held list",
        FAULT_FROZEN_WRITE => "frozen write",
        FAULT_PANIC => "panic",
        FAULT_ASSERT => "assert",
        FAULT_BUDGET => "budget",
        FAULT_CONVERT => "convert",
        FAULT_INTRINSIC => "intrinsic",
        FAULT_SHIM_PANIC => "shim panic",
        FAULT_DISPATCH => "dispatch",
        _ => "unknown",
    }
}

/// The element kinds of a buffer, as the buffer kernels take them (`elem`). They are the numbers of
/// `colibri_core::buf::ElemKind`, the `buf.kind.*` entries of the layout contract; the compiler
/// refuses to compile when the two disagree. Element `i` is at `ptr + i * size`, `size` being 4,
/// 8, 4, 8 and 1 bytes.
pub const ELEM_F32: u32 = 0;
/// `float` (an `f64`), see [`ELEM_F32`].
pub const ELEM_F64: u32 = 1;
/// `i32`, see [`ELEM_F32`].
pub const ELEM_I32: u32 = 2;
/// `int` (an `i64`), see [`ELEM_F32`].
pub const ELEM_I64: u32 = 3;
/// `u8`, see [`ELEM_F32`].
pub const ELEM_U8: u32 = 4;

/// What compiled code writes when it faults, then returns (design 6.6, 7.4.3). Code `0` means no
/// fault. Nothing is allocated: the record is four words, and a name and a source position are
/// made from `fn_id` and `line` later, on the main thread.
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Fault {
    /// One of the `FAULT_*` codes.
    pub code: u32,
    /// The `FnId` of the function that faulted (not a chunk index: chunks compile lazily).
    pub fn_id: u32,
    /// The 1-based source line of the faulting operation, `0` when the compiler had none.
    pub line: u32,
    /// What the code adds: the length and the index of a bounds fault (see [`FAULT_BOUNDS`]),
    /// the two lengths of a bulk operation (see [`FAULT_INTRINSIC`]), the index of the message of
    /// a panic or an assert in the object's table of literals (`object::ObjectView::literal`).
    /// `0` otherwise.
    pub aux: i64,
}

/// The input events of one call, as structure of arrays (read-only for compiled code).
#[repr(C)]
#[derive(Clone, Copy, Debug)]
pub struct EventBlock {
    pub count: u32,
    pub kind: *const u8,
    pub time: *const u32,
    pub id: *const i32,
    pub chan: *const i32,
    pub value: *const f64,
}

/// One event that compiled code appends to [`OutEventBlock`].
#[repr(C)]
#[derive(Clone, Copy, Debug)]
pub struct OutEvent {
    pub kind: u8,
    pub time: u32,
    pub id: i32,
    pub value: f64,
}

/// The output events of one call, appended to by compiled code and drained by the Rust layer.
#[repr(C)]
#[derive(Clone, Copy, Debug)]
pub struct OutEventBlock {
    pub cap: u32,
    pub len: u32,
    pub dropped: u32,
    pub open: u32,
    pub open_flags: *mut u8,
    pub items: *mut OutEvent,
}

/// The host's transport state of this call.
#[repr(C)]
#[derive(Clone, Copy, Debug, Default)]
pub struct TransportBlock {
    pub valid: u32,
    pub tempo: f64,
    pub beat_position: f64,
    pub bar_start: f64,
    pub sig_num: u32,
    pub sig_den: u32,
}

/// One entry of the table of module values that are not literal-foldable (design 3.6, 7.3, 8.3):
/// `IoBlock::consts` points at an array of these, one per value the compiled call graph reads
/// through the table, numbered in the order of the object's const table (the activation plan).
/// Compiled code reads only `payload`, at the offset the layout contract gives (`io.const.payload`,
/// at index `i`: `consts + i * io.const.size`), as the type the checker gave the value; `kind` is
/// for the Rust layer and for tools.
#[repr(C)]
#[derive(Clone, Copy, Debug, Default)]
pub struct ConstEntry {
    /// [`CONST_INT`], [`CONST_FLOAT`], [`CONST_BOOL`], [`CONST_OBJ`], [`CONST_F32`],
    /// [`CONST_U64`] or [`CONST_STR`].
    pub kind: u32,
    /// The value's bits (`int`: the `i64`; `float`: `f64::to_bits`; `bool`: 0 or 1), or the
    /// address of an object or list of the instance's private frozen copies (which the instance
    /// owns: the entry holds no reference), or of the `Value::Str` of a string.
    pub payload: u64,
}

/// [`ConstEntry::kind`] of an `int`.
pub const CONST_INT: u32 = 0;
/// [`ConstEntry::kind`] of a `float`.
pub const CONST_FLOAT: u32 = 1;
/// [`ConstEntry::kind`] of a `bool`.
pub const CONST_BOOL: u32 = 2;
/// [`ConstEntry::kind`] of a class object or a list (a private frozen copy).
pub const CONST_OBJ: u32 = 3;
/// [`ConstEntry::kind`] of an `f32`: its bits in the low 4 bytes of the payload.
pub const CONST_F32: u32 = 4;
/// [`ConstEntry::kind`] of a `u64`: its 64 bits (the other integer types are [`CONST_INT`]).
pub const CONST_U64: u32 = 5;
/// [`ConstEntry::kind`] of a `str`: the payload is the address of the `Value::Str` (24 bytes, read
/// at the layout's `str.ptr` and `str.len`) in the instance's const table, which the instance
/// owns; the entry holds no reference.
pub const CONST_STR: u32 = 6;

/// The function-pointer table of the runtime functions compiled code may call (7.4.5): `fns[slot]`
/// for the slot numbers of [`slot`], which [`IOBLOCK_ABI`] fixes, and `n` entries in all. Compiled
/// code does not test `n` or the entry: the Rust layer must fill every slot the object uses before
/// the first call. A hand-built table is not checked, and a null slot the code calls is a null
/// call on the audio thread; [`rt::RtTableBuilder::with_object_shims`] (and
/// [`rt::RtTableBuilder::check_slots`]) refuse a table with such a slot.
#[repr(C)]
#[derive(Clone, Copy, Debug)]
pub struct RtTable {
    pub n: u32,
    pub fns: *const *const (),
}

/// Everything the Rust layer hands to compiled code for one call (design 3.6).
#[repr(C)]
#[derive(Clone, Copy, Debug)]
pub struct IoBlock {
    /// [`IOBLOCK_ABI`] of the layer that filled the block.
    pub abi: u32,
    /// `size_of::<IoBlock>()`.
    pub size: u32,
    /// Frames of this call (may be 0: an event-only part).
    pub frames: u32,
    /// Input channels. Only the first 64 can be marked constant ([`IoBlock::constant_in`] has one
    /// bit each): channel 64 and up are never constant, whatever the mask.
    pub in_channels: u32,
    pub out_channels: u32,
    pub side_channels: u32,
    /// Bit `c` set: input channel `c` is constant. Only channels 0 to 63 have a bit: a channel
    /// from 64 up is not constant (`is_constant` is false for it), whatever the mask holds.
    pub constant_in: u64,
    pub inputs: *const *const f32,
    pub outputs: *const *mut f32,
    pub sidechain: *const *const f32,
    pub events: EventBlock,
    pub out_events: OutEventBlock,
    pub transport: TransportBlock,
    pub consts: *const ConstEntry,
    pub rt: *const RtTable,
    /// The loop budget of this call.
    pub budget: i64,
    /// Written by compiled code; code `0` means no fault.
    pub fault: Fault,
}

impl IoBlock {
    /// A block with no channels, events or tables, for a call of scalar code (and for tests):
    /// every pointer is null, `abi` and `size` are set, and the budget is unlimited.
    pub const fn empty() -> IoBlock {
        IoBlock {
            abi: IOBLOCK_ABI,
            size: size_of::<IoBlock>() as u32,
            frames: 0,
            in_channels: 0,
            out_channels: 0,
            side_channels: 0,
            constant_in: 0,
            inputs: core::ptr::null(),
            outputs: core::ptr::null(),
            sidechain: core::ptr::null(),
            events: EventBlock {
                count: 0,
                kind: core::ptr::null(),
                time: core::ptr::null(),
                id: core::ptr::null(),
                chan: core::ptr::null(),
                value: core::ptr::null(),
            },
            out_events: OutEventBlock {
                cap: 0,
                len: 0,
                dropped: 0,
                open: 0,
                open_flags: core::ptr::null_mut(),
                items: core::ptr::null_mut(),
            },
            transport: TransportBlock {
                valid: 0,
                tempo: 0.0,
                beat_position: 0.0,
                bar_start: 0.0,
                sig_num: 0,
                sig_den: 0,
            },
            consts: core::ptr::null(),
            rt: core::ptr::null(),
            budget: i64::MAX,
            fault: Fault {
                code: FAULT_NONE,
                fn_id: 0,
                line: 0,
                aux: 0,
            },
        }
    }
}

/// The slot numbers of the [`RtTable`] (design 7.4.5), fixed by [`IOBLOCK_ABI`]: a change to a
/// number, or a new slot, is a new `abi`. Ranges are reserved for the rows that come later, so
/// that they add slots without moving one:
///
/// | slots | what | row |
/// |---|---|---|
/// | `0..64` | math and rounding wrappers, below | 7b |
/// | `64..128` | the buffer kernels (`fill`, `copy_from`, `scale`, `add_from`, `scale_from`), `64..69` | 8 |
/// | `128..192` | the `Sync` helpers (atomics, `ParamValues`, `Ring`, `BufferSlot`) | 7c, 10 |
/// | `192..224` | the TSan hooks (`__tsan_func_entry/exit`, `read1..8`, `unaligned_read16`, the writes, `acquire` and `release`: `192..206`), null in production | 14 |
/// | `224..256` | `str` values: `224` is [`STR_EQ`](slot::STR_EQ) (the rest is spare) | 3.1 b |
/// | `256..` | the realtime host shims of one program, numbered from [`HOST`] in the order the compiler first meets them | 7b |
///
/// The signatures: a unary or binary math slot is `extern "C" fn(f64[, f64]) -> f64` and cannot
/// fail (no `io`: nothing to write); [`GCD`] is `extern "C" fn(io, i64, i64) -> i64` and may
/// fault; a host shim is `extern "C" fn(io, args..) -> ret` for scalar arguments and results. The
/// buffer kernels are `extern "C" fn(io, dst, dst_len, [src, src_len,] elem, ..)` over the
/// `(ptr, len)` of the views (see [`BUF_FILL`](slot::BUF_FILL) and [`ELEM_F32`]); they fault with
/// `INTRINSIC` when the lengths differ, and a frozen destination is refused by the compiled caller
/// before the call.
/// A function that can fault writes the fault `code` (and `aux`) into `io.fault` and returns a
/// neutral value; the compiled caller tests the code after the call and completes the record
/// with its own `fn_id` and `line` (see `colibri-vm`, `aot`).
pub mod slot {
    pub const SIN: u32 = 0;
    pub const COS: u32 = 1;
    pub const TAN: u32 = 2;
    pub const ASIN: u32 = 3;
    pub const ACOS: u32 = 4;
    pub const ATAN: u32 = 5;
    pub const ATAN2: u32 = 6;
    pub const SINH: u32 = 7;
    pub const COSH: u32 = 8;
    pub const TANH: u32 = 9;
    pub const EXP: u32 = 10;
    pub const EXP2: u32 = 11;
    pub const LN: u32 = 12;
    pub const LOG2: u32 = 13;
    pub const LOG10: u32 = 14;
    pub const POW: u32 = 15;
    pub const HYPOT: u32 = 16;
    pub const CBRT: u32 = 17;
    pub const TRUNC: u32 = 18;
    /// `f64::floor`, exact (the `libm` function): Cranelift's own is a libcall on the SSE2
    /// baseline.
    pub const FLOOR: u32 = 19;
    pub const CEIL: u32 = 20;
    /// Round half to even, exact. No source form needs it yet.
    pub const NEAREST: u32 = 21;
    /// Round half away from zero (`f64::round`).
    pub const ROUND: u32 = 22;
    /// The smaller of two, a NaN operand ignored, `-0.0` for equal zeros (binary).
    pub const FMIN: u32 = 23;
    /// The larger of two, a NaN operand ignored, `+0.0` for equal zeros (binary).
    pub const FMAX: u32 = 24;
    /// `math.log(x, base)`: `ln(x) / ln(base)` (binary).
    pub const LOG: u32 = 25;
    /// `math.gcd(a, b)`: may fault with `OVERFLOW` (`extern "C" fn(io, i64, i64) -> i64`).
    pub const GCD: u32 = 26;
    /// `x % y` of two `float`s, the remainder of the division truncated toward zero (binary):
    /// exact, with the sign of `x`; an `f32` operator widens both operands and narrows the result.
    pub const FMOD: u32 = 27;
    /// One past the last slot the math range uses.
    pub const MATH_END: u32 = 28;

    /// The first slot of the buffer kernels (row 8), and of each range after it.
    pub const BUFFER: u32 = 64;
    /// `fill`: `extern "C" fn(io, dst: *mut u8, len: u64, elem: u32, bits: u64)`. `bits` is the
    /// value: an `f32` in the low 32 bits, an `f64` as it is, an integer truncated to the
    /// element's width.
    pub const BUF_FILL: u32 = BUFFER;
    /// `copy_from` (a `memmove`): `extern "C" fn(io, dst: *mut u8, dst_len: u64, src: *const u8,
    /// src_len: u64, elem: u32)`. Faults with `INTRINSIC` when the lengths differ.
    pub const BUF_COPY: u32 = BUFFER + 1;
    /// `scale`: `extern "C" fn(io, dst: *mut u8, len: u64, elem: u32, k: f64)`. Floating-point
    /// elements only.
    pub const BUF_SCALE: u32 = BUFFER + 2;
    /// `add_from`: `extern "C" fn(io, dst: *mut u8, dst_len: u64, src: *const u8, src_len: u64,
    /// elem: u32, k: f64)`: `dst[i] += src[i] * k`.
    pub const BUF_ADD_FROM: u32 = BUFFER + 3;
    /// `scale_from`: the signature of [`BUF_ADD_FROM`]: `dst[i] = src[i] * k`.
    pub const BUF_SCALE_FROM: u32 = BUFFER + 4;
    /// One past the last slot the buffer range uses.
    pub const BUFFER_END: u32 = BUFFER + 5;
    pub const SYNC: u32 = 128;
    /// The first slot of the TSan hooks (row 14; design 7.6): the range `192..224` is reserved,
    /// the fourteen slots below are used. Compiled code reaches them only when the object was made in
    /// hook mode (`Options::tsan`); a production table has them all null and a production object
    /// has no call through them.
    pub const TSAN: u32 = 192;
    /// `__tsan_func_entry(return_address: *const u8)`.
    pub const TSAN_FUNC_ENTRY: u32 = TSAN;
    /// `__tsan_func_exit()`.
    pub const TSAN_FUNC_EXIT: u32 = TSAN + 1;
    /// `__tsan_read1(addr: *const u8)`, a read of 1 byte, and likewise the next three. These
    /// four (and `write1..8`) are the sanitizer's *aligned* entry points: compiled code calls them
    /// only for an access at an address that is a multiple of its size.
    pub const TSAN_READ1: u32 = TSAN + 2;
    pub const TSAN_READ2: u32 = TSAN + 3;
    pub const TSAN_READ4: u32 = TSAN + 4;
    pub const TSAN_READ8: u32 = TSAN + 5;
    /// `__tsan_unaligned_read16(addr)`: one 128-bit vector load of the idiom vectorizer. **Not**
    /// `__tsan_read16`: a vector access is aligned to its element only (4 bytes for `f32`), and
    /// the aligned entry point rounds the address down to 8 bytes, so for an `f32` vector at an
    /// address that is 4 more than a multiple of 8 it would name the 4 bytes before the access and
    /// miss its last element.
    pub const TSAN_UNALIGNED_READ16: u32 = TSAN + 6;
    /// `__tsan_write1(addr: *mut u8)`, a write of 1 byte, and likewise the next four.
    pub const TSAN_WRITE1: u32 = TSAN + 7;
    pub const TSAN_WRITE2: u32 = TSAN + 8;
    pub const TSAN_WRITE4: u32 = TSAN + 9;
    pub const TSAN_WRITE8: u32 = TSAN + 10;
    /// `__tsan_unaligned_write16(addr)`: one 128-bit vector store (see
    /// [`TSAN_UNALIGNED_READ16`]).
    pub const TSAN_UNALIGNED_WRITE16: u32 = TSAN + 11;
    /// `__tsan_acquire(addr)`: an acquire of the synchronisation object at `addr`, called after
    /// the (invisible to TSan) atomic load of a `Ring` index in hook mode.
    pub const TSAN_ACQUIRE: u32 = TSAN + 12;
    /// `__tsan_release(addr)`: a release on the synchronisation object at `addr`, called before
    /// the atomic store of a `Ring` index in hook mode.
    pub const TSAN_RELEASE: u32 = TSAN + 13;
    /// One past the last slot the TSan range uses.
    pub const TSAN_END: u32 = TSAN + 14;
    /// The first slot of the `str` range (`224..256`).
    pub const STR: u32 = 224;
    /// `str_eq`: `extern "C" fn(a: *const u8, a_len: u64, b: *const u8, b_len: u64) -> u64`, 1 when
    /// the two byte strings are equal (a `==` of two `str`s), else 0. It reads the bytes and nothing
    /// else, allocates nothing, cannot fault and cannot panic (design 7.4.7).
    pub const STR_EQ: u32 = STR;
    /// One past the last slot the `str` range uses.
    pub const STR_END: u32 = STR + 1;
    /// The first slot of the host shims of a program.
    pub const HOST: u32 = 256;

    /// Every named slot, `(layout name without the `io.` prefix, number)`, in slot order; the
    /// range starts follow. The names are what the layout contract records.
    pub const NAMED: [(&str, u32); 50] = [
        ("rt.slot.sin", SIN),
        ("rt.slot.cos", COS),
        ("rt.slot.tan", TAN),
        ("rt.slot.asin", ASIN),
        ("rt.slot.acos", ACOS),
        ("rt.slot.atan", ATAN),
        ("rt.slot.atan2", ATAN2),
        ("rt.slot.sinh", SINH),
        ("rt.slot.cosh", COSH),
        ("rt.slot.tanh", TANH),
        ("rt.slot.exp", EXP),
        ("rt.slot.exp2", EXP2),
        ("rt.slot.ln", LN),
        ("rt.slot.log2", LOG2),
        ("rt.slot.log10", LOG10),
        ("rt.slot.pow", POW),
        ("rt.slot.hypot", HYPOT),
        ("rt.slot.cbrt", CBRT),
        ("rt.slot.trunc", TRUNC),
        ("rt.slot.floor", FLOOR),
        ("rt.slot.ceil", CEIL),
        ("rt.slot.nearest", NEAREST),
        ("rt.slot.round", ROUND),
        ("rt.slot.fmin", FMIN),
        ("rt.slot.fmax", FMAX),
        ("rt.slot.log", LOG),
        ("rt.slot.gcd", GCD),
        ("rt.slot.fmod", FMOD),
        ("rt.slot.buf_fill", BUF_FILL),
        ("rt.slot.buf_copy", BUF_COPY),
        ("rt.slot.buf_scale", BUF_SCALE),
        ("rt.slot.buf_add_from", BUF_ADD_FROM),
        ("rt.slot.buf_scale_from", BUF_SCALE_FROM),
        ("rt.slot.sync", SYNC),
        ("rt.slot.tsan_func_entry", TSAN_FUNC_ENTRY),
        ("rt.slot.tsan_func_exit", TSAN_FUNC_EXIT),
        ("rt.slot.tsan_read1", TSAN_READ1),
        ("rt.slot.tsan_read2", TSAN_READ2),
        ("rt.slot.tsan_read4", TSAN_READ4),
        ("rt.slot.tsan_read8", TSAN_READ8),
        ("rt.slot.tsan_unaligned_read16", TSAN_UNALIGNED_READ16),
        ("rt.slot.tsan_write1", TSAN_WRITE1),
        ("rt.slot.tsan_write2", TSAN_WRITE2),
        ("rt.slot.tsan_write4", TSAN_WRITE4),
        ("rt.slot.tsan_write8", TSAN_WRITE8),
        ("rt.slot.tsan_unaligned_write16", TSAN_UNALIGNED_WRITE16),
        ("rt.slot.tsan_acquire", TSAN_ACQUIRE),
        ("rt.slot.tsan_release", TSAN_RELEASE),
        ("rt.slot.str_eq", STR_EQ),
        ("rt.slot.host", HOST),
    ];

    /// The name of a slot of the math range, for logs and tests.
    pub fn name(slot: u32) -> Option<&'static str> {
        NAMED
            .iter()
            .take_while(|(_, n)| *n < MATH_END)
            .find(|(_, n)| *n == slot)
            .map(|(name, _)| name.strip_prefix("rt.slot.").unwrap_or(name))
    }
}

/// The parameter and result kinds of a realtime host function shim.
///
/// Portable C ABI of `extern "C" fn(io: *mut IoBlock, [out: *mut RtView,] params..) -> ret`:
/// - Parameter 0 is always `io: *mut IoBlock`.
/// - When `ret.is_view()`, parameter 1 is `out: *mut RtView` and the C return type is `()`.
///   Returning a two-word view through an out-pointer avoids ABI divergence between Windows x64
///   (`sret`) and SysV/AAPCS64 (two-register struct return).
/// - Each `Slice*` parameter expands to two C parameters `(ptr: *const T, len: u64)`; each
///   `SliceMut*` parameter expands to `(ptr: *mut T, len: u64)`.
/// - Narrow integers and floats use their exact C scalar types (`f32`, `i8`, `i16`, `i32`, `u8`,
///   `u16`, `u32`, `u64`).
/// - Sync handles pass and return their payload pointer (`*const u8`: `AtomicCell`, `AtomicArray`,
///   `RingBuf`, `SlotBuf`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ShimTy {
    /// No value.
    Unit,
    /// `int`: an `i64`.
    Int,
    /// `float`: an `f64`.
    Float,
    /// `bool`: one byte, 0 or 1.
    Bool,
    /// `f32`.
    F32,
    /// `i8`.
    I8,
    /// `i16`.
    I16,
    /// `i32`.
    I32,
    /// `u8`.
    U8,
    /// `u16`.
    U16,
    /// `u32`.
    U32,
    /// `u64`.
    U64,
    /// `Slice[f32]`: `(ptr: *const f32, len: u64)` (or `out: *mut RtView` when returned).
    SliceF32,
    /// `Slice[float]`.
    SliceF64,
    /// `Slice[i32]`.
    SliceI32,
    /// `Slice[int]`.
    SliceI64,
    /// `Slice[u8]`.
    SliceU8,
    /// `SliceMut[f32]` (or `Buffer[f32]` parameter): `(ptr: *mut f32, len: u64)`.
    SliceMutF32,
    /// `SliceMut[float]`.
    SliceMutF64,
    /// `SliceMut[i32]`.
    SliceMutI32,
    /// `SliceMut[int]`.
    SliceMutI64,
    /// `SliceMut[u8]`.
    SliceMutU8,
    /// `Atomic[bool]`: payload pointer (`*const u8` to `AtomicCell`).
    AtomicBool,
    /// `Atomic[int]`: payload pointer (`*const u8` to `AtomicCell`).
    AtomicInt,
    /// `Atomic[float]`: payload pointer (`*const u8` to `AtomicCell`).
    AtomicFloat,
    /// `ParamValues`: payload pointer (`*const u8` to `AtomicArray`).
    ParamValues,
    /// `Ring[T]`: payload pointer (`*const u8` to `RingBuf`).
    Ring,
    /// `BufferSlot[f32]`: payload pointer (`*const u8` to `SlotBuf`).
    SlotF32,
    /// `BufferSlot[float]`: payload pointer (`*const u8` to `SlotBuf`).
    SlotF64,
    /// `BufferSlot[i32]`: payload pointer (`*const u8` to `SlotBuf`).
    SlotI32,
    /// `BufferSlot[int]`: payload pointer (`*const u8` to `SlotBuf`).
    SlotI64,
    /// `BufferSlot[u8]`: payload pointer (`*const u8` to `SlotBuf`).
    SlotU8,
}

impl ShimTy {
    /// The byte that stands for the kind in an object's shim table
    /// ([`object`](crate::object)): existing scalar codes `0..=3` are unchanged, new codes are
    /// `4..=31`.
    pub const fn code(self) -> u8 {
        match self {
            ShimTy::Unit => 0,
            ShimTy::Int => 1,
            ShimTy::Float => 2,
            ShimTy::Bool => 3,
            ShimTy::F32 => 4,
            ShimTy::I8 => 5,
            ShimTy::I16 => 6,
            ShimTy::I32 => 7,
            ShimTy::U8 => 8,
            ShimTy::U16 => 9,
            ShimTy::U32 => 10,
            ShimTy::U64 => 11,
            ShimTy::SliceF32 => 12,
            ShimTy::SliceF64 => 13,
            ShimTy::SliceI32 => 14,
            ShimTy::SliceI64 => 15,
            ShimTy::SliceU8 => 16,
            ShimTy::SliceMutF32 => 17,
            ShimTy::SliceMutF64 => 18,
            ShimTy::SliceMutI32 => 19,
            ShimTy::SliceMutI64 => 20,
            ShimTy::SliceMutU8 => 21,
            ShimTy::AtomicBool => 22,
            ShimTy::AtomicInt => 23,
            ShimTy::AtomicFloat => 24,
            ShimTy::ParamValues => 25,
            ShimTy::Ring => 26,
            ShimTy::SlotF32 => 27,
            ShimTy::SlotF64 => 28,
            ShimTy::SlotI32 => 29,
            ShimTy::SlotI64 => 30,
            ShimTy::SlotU8 => 31,
        }
    }

    /// The kind of a byte of a shim table, `None` for a byte that stands for none.
    pub const fn from_code(code: u8) -> Option<ShimTy> {
        match code {
            0 => Some(ShimTy::Unit),
            1 => Some(ShimTy::Int),
            2 => Some(ShimTy::Float),
            3 => Some(ShimTy::Bool),
            4 => Some(ShimTy::F32),
            5 => Some(ShimTy::I8),
            6 => Some(ShimTy::I16),
            7 => Some(ShimTy::I32),
            8 => Some(ShimTy::U8),
            9 => Some(ShimTy::U16),
            10 => Some(ShimTy::U32),
            11 => Some(ShimTy::U64),
            12 => Some(ShimTy::SliceF32),
            13 => Some(ShimTy::SliceF64),
            14 => Some(ShimTy::SliceI32),
            15 => Some(ShimTy::SliceI64),
            16 => Some(ShimTy::SliceU8),
            17 => Some(ShimTy::SliceMutF32),
            18 => Some(ShimTy::SliceMutF64),
            19 => Some(ShimTy::SliceMutI32),
            20 => Some(ShimTy::SliceMutI64),
            21 => Some(ShimTy::SliceMutU8),
            22 => Some(ShimTy::AtomicBool),
            23 => Some(ShimTy::AtomicInt),
            24 => Some(ShimTy::AtomicFloat),
            25 => Some(ShimTy::ParamValues),
            26 => Some(ShimTy::Ring),
            27 => Some(ShimTy::SlotF32),
            28 => Some(ShimTy::SlotF64),
            29 => Some(ShimTy::SlotI32),
            30 => Some(ShimTy::SlotI64),
            31 => Some(ShimTy::SlotU8),
            _ => None,
        }
    }

    /// Whether this kind is a `Slice` or `SliceMut` view.
    pub const fn is_view(self) -> bool {
        matches!(
            self,
            ShimTy::SliceF32
                | ShimTy::SliceF64
                | ShimTy::SliceI32
                | ShimTy::SliceI64
                | ShimTy::SliceU8
                | ShimTy::SliceMutF32
                | ShimTy::SliceMutF64
                | ShimTy::SliceMutI32
                | ShimTy::SliceMutI64
                | ShimTy::SliceMutU8
        )
    }

    /// Whether this kind is a mutable view (`SliceMut`).
    pub const fn is_mut_view(self) -> bool {
        matches!(
            self,
            ShimTy::SliceMutF32
                | ShimTy::SliceMutF64
                | ShimTy::SliceMutI32
                | ShimTy::SliceMutI64
                | ShimTy::SliceMutU8
        )
    }

    /// Whether this kind is a `Value::Sync` handle passed/returned by payload pointer.
    pub const fn is_handle(self) -> bool {
        matches!(
            self,
            ShimTy::AtomicBool
                | ShimTy::AtomicInt
                | ShimTy::AtomicFloat
                | ShimTy::ParamValues
                | ShimTy::Ring
                | ShimTy::SlotF32
                | ShimTy::SlotF64
                | ShimTy::SlotI32
                | ShimTy::SlotI64
                | ShimTy::SlotU8
        )
    }
}

/// Output view written by a shim whose return type is `Slice[T]` or `SliceMut[T]` (passed as
/// parameter 1: `out: *mut RtView`, right after `io: *mut IoBlock`).
#[repr(C)]
#[derive(Clone, Copy, Debug)]
pub struct RtView {
    /// Address of the first element (may be null only when `len == 0`).
    pub ptr: *mut u8,
    /// Number of elements (not bytes).
    pub len: u64,
}

impl RtView {
    /// An empty view (null pointer, zero length).
    pub const EMPTY: RtView = RtView {
        ptr: core::ptr::null_mut(),
        len: 0,
    };

    /// Creates a view descriptor from an immutable slice.
    pub fn from_slice<T>(s: &[T]) -> RtView {
        RtView {
            ptr: s.as_ptr().cast_mut().cast::<u8>(),
            len: s.len() as u64,
        }
    }

    /// Creates a view descriptor from a mutable slice.
    pub fn from_mut_slice<T>(s: &mut [T]) -> RtView {
        RtView {
            ptr: s.as_mut_ptr().cast::<u8>(),
            len: s.len() as u64,
        }
    }
}

impl Default for RtView {
    fn default() -> Self {
        Self::EMPTY
    }
}

const _: () = {
    assert!(size_of::<RtView>() == 16);
    assert!(offset_of!(RtView, ptr) == 0);
    assert!(offset_of!(RtView, len) == 8);
};

/// Payload pointer wrapper for `Atomic[bool]` in realtime host shims (`AtomicCell`).
#[repr(transparent)]
#[derive(Clone, Copy, Debug)]
pub struct RtAtomicBool(pub *const u8);
impl Default for RtAtomicBool {
    fn default() -> Self {
        Self(core::ptr::null())
    }
}

/// Payload pointer wrapper for `Atomic[int]` in realtime host shims (`AtomicCell`).
#[repr(transparent)]
#[derive(Clone, Copy, Debug)]
pub struct RtAtomicInt(pub *const u8);
impl Default for RtAtomicInt {
    fn default() -> Self {
        Self(core::ptr::null())
    }
}

/// Payload pointer wrapper for `Atomic[float]` in realtime host shims (`AtomicCell`).
#[repr(transparent)]
#[derive(Clone, Copy, Debug)]
pub struct RtAtomicFloat(pub *const u8);
impl Default for RtAtomicFloat {
    fn default() -> Self {
        Self(core::ptr::null())
    }
}

/// Payload pointer wrapper for `ParamValues` in realtime host shims (`AtomicArray`).
#[repr(transparent)]
#[derive(Clone, Copy, Debug)]
pub struct RtParamValues(pub *const u8);
impl Default for RtParamValues {
    fn default() -> Self {
        Self(core::ptr::null())
    }
}

/// Payload pointer wrapper for `Ring[T]` in realtime host shims (`RingBuf`).
#[repr(transparent)]
#[derive(Clone, Copy, Debug)]
pub struct RtRing(pub *const u8);
impl Default for RtRing {
    fn default() -> Self {
        Self(core::ptr::null())
    }
}

/// Payload pointer wrapper for `BufferSlot[T]` in realtime host shims (`SlotBuf`).
#[repr(transparent)]
#[derive(Clone, Copy, Debug)]
pub struct RtSlot<T>(pub *const u8, core::marker::PhantomData<*const T>);

impl<T> RtSlot<T> {
    pub const fn new(ptr: *const u8) -> Self {
        Self(ptr, core::marker::PhantomData)
    }

    pub const fn as_ptr(self) -> *const u8 {
        self.0
    }
}

impl<T> Default for RtSlot<T> {
    fn default() -> Self {
        Self::new(core::ptr::null())
    }
}

/// What the host gives the builder for one realtime host function: the function pointer of its
/// C-ABI shim, `extern "C" fn(io: *mut IoBlock, [out: *mut RtView,] params..) -> ret`, and the
/// signature the shim was written for, which the builder compares with the one the compiler used.
#[derive(Clone, Copy, Debug)]
pub struct RtShim {
    pub ptr: *const (),
    pub params: &'static [ShimTy],
    pub ret: ShimTy,
}

/// How many entries of [`layout_numbers`] name the fields that the io accessors load.
const IO_NUMBERS: usize = 20;

/// The offsets and size that the compiler records in the layout contract (`io.*`) and that
/// compiled code uses, then the slot numbers: `(name, value)` in a fixed order. The names are the
/// part after `io.`.
pub fn layout_numbers() -> impl Iterator<Item = (&'static str, u64)> {
    let base: [(&'static str, u64); 15 + IO_NUMBERS] = [
        ("abi", IOBLOCK_ABI as u64),
        ("size", size_of::<IoBlock>() as u64),
        ("budget", offset_of!(IoBlock, budget) as u64),
        ("rt", offset_of!(IoBlock, rt) as u64),
        ("rt.fns", offset_of!(RtTable, fns) as u64),
        ("fault", offset_of!(IoBlock, fault) as u64),
        ("fault.code", offset_of!(Fault, code) as u64),
        ("fault.fn_id", offset_of!(Fault, fn_id) as u64),
        ("fault.line", offset_of!(Fault, line) as u64),
        ("fault.aux", offset_of!(Fault, aux) as u64),
        ("rt.size", size_of::<RtTable>() as u64),
        ("consts", offset_of!(IoBlock, consts) as u64),
        ("const.size", size_of::<ConstEntry>() as u64),
        ("const.kind", offset_of!(ConstEntry, kind) as u64),
        ("const.payload", offset_of!(ConstEntry, payload) as u64),
        // What the io accessors of a host interface load (`@io(accessor)`, core row 21): offsets
        // from the start of the block, in the order of `IO_ACCESSOR_NUMBERS`.
        ("frames", offset_of!(IoBlock, frames) as u64),
        ("in_channels", offset_of!(IoBlock, in_channels) as u64),
        ("out_channels", offset_of!(IoBlock, out_channels) as u64),
        ("side_channels", offset_of!(IoBlock, side_channels) as u64),
        ("constant_in", offset_of!(IoBlock, constant_in) as u64),
        ("inputs", offset_of!(IoBlock, inputs) as u64),
        ("outputs", offset_of!(IoBlock, outputs) as u64),
        ("sidechain", offset_of!(IoBlock, sidechain) as u64),
        (
            "events.count",
            (offset_of!(IoBlock, events) + offset_of!(EventBlock, count)) as u64,
        ),
        (
            "events.kind",
            (offset_of!(IoBlock, events) + offset_of!(EventBlock, kind)) as u64,
        ),
        (
            "events.time",
            (offset_of!(IoBlock, events) + offset_of!(EventBlock, time)) as u64,
        ),
        (
            "events.id",
            (offset_of!(IoBlock, events) + offset_of!(EventBlock, id)) as u64,
        ),
        (
            "events.chan",
            (offset_of!(IoBlock, events) + offset_of!(EventBlock, chan)) as u64,
        ),
        (
            "events.value",
            (offset_of!(IoBlock, events) + offset_of!(EventBlock, value)) as u64,
        ),
        (
            "transport.valid",
            (offset_of!(IoBlock, transport) + offset_of!(TransportBlock, valid)) as u64,
        ),
        (
            "transport.tempo",
            (offset_of!(IoBlock, transport) + offset_of!(TransportBlock, tempo)) as u64,
        ),
        (
            "transport.beat_position",
            (offset_of!(IoBlock, transport) + offset_of!(TransportBlock, beat_position)) as u64,
        ),
        (
            "transport.bar_start",
            (offset_of!(IoBlock, transport) + offset_of!(TransportBlock, bar_start)) as u64,
        ),
        (
            "transport.sig_num",
            (offset_of!(IoBlock, transport) + offset_of!(TransportBlock, sig_num)) as u64,
        ),
        (
            "transport.sig_den",
            (offset_of!(IoBlock, transport) + offset_of!(TransportBlock, sig_den)) as u64,
        ),
    ];
    base.into_iter()
        .chain(slot::NAMED.iter().map(|(n, v)| (*n, u64::from(*v))))
}

// The sizes the design's 64-bit layout has; a change here is a change of `IOBLOCK_ABI`. On a
// 32-bit target (the web build of the runtime, which reads the object record to refuse it) the
// block has other sizes and nothing compiled runs: `activate` compares the layout numbers and
// refuses.
#[cfg(target_pointer_width = "64")]
const _: () = {
    assert!(size_of::<Fault>() == 24);
    assert!(offset_of!(Fault, aux) == 16);
    assert!(size_of::<usize>() == 8);
    assert!(offset_of!(IoBlock, abi) == 0);
    assert!(size_of::<ConstEntry>() == 16);
    assert!(offset_of!(ConstEntry, payload) == 8);
    assert!(offset_of!(IoBlock, fault) + size_of::<Fault>() == size_of::<IoBlock>());
};

#[cfg(test)]
mod tests {
    extern crate std;
    use super::*;

    #[test]
    fn the_empty_block_has_its_abi_and_size() {
        let b = IoBlock::empty();
        assert_eq!(b.abi, IOBLOCK_ABI);
        assert_eq!(b.size as usize, size_of::<IoBlock>());
        assert_eq!(b.fault, Fault::default());
        assert_eq!(b.budget, i64::MAX);
    }

    #[test]
    fn the_fault_is_the_last_field_and_24_bytes() {
        assert_eq!(
            offset_of!(IoBlock, fault) + size_of::<Fault>(),
            size_of::<IoBlock>()
        );
        assert_eq!(offset_of!(Fault, code), 0);
        assert_eq!(offset_of!(Fault, fn_id), 4);
        assert_eq!(offset_of!(Fault, line), 8);
    }

    /// The slot numbers are the table's ABI: a new slot or a moved one is a new `IOBLOCK_ABI`.
    /// Every named slot is where the table above says, once, and the names fit the layout's.
    #[test]
    fn the_slot_numbers_are_fixed_and_do_not_overlap() {
        let mut seen = std::collections::BTreeSet::new();
        for (name, n) in slot::NAMED {
            assert!(name.starts_with("rt.slot."), "{name}");
            assert!(("io.".len() + name.len()) <= 64, "{name}");
            assert!(seen.insert(n), "{name} shares slot {n}");
        }
        // The math range is dense from 0, in the order of `MathFn::ALL`, then the wrappers.
        for (i, (name, n)) in slot::NAMED.iter().take(slot::MATH_END as usize).enumerate() {
            assert_eq!(*n as usize, i, "{name}");
        }
        assert_eq!(slot::NAMED[slot::MATH_END as usize].1, slot::BUFFER);
        // The reserved ranges are ordered, aligned and leave the math range room.
        const { assert!(slot::MATH_END < slot::BUFFER) };
        assert_eq!(
            [slot::BUFFER, slot::SYNC, slot::TSAN, slot::STR, slot::HOST],
            [64, 128, 192, 224, 256]
        );
        // The string range holds `str_eq` at its start, and ends before the host shims.
        assert_eq!([slot::STR_EQ, slot::STR_END], [224, 225]);
        const { assert!(slot::STR_END <= slot::HOST) };
        // The numbers of this version, written out: a change here is a change of `abi`.
        assert_eq!(
            [
                slot::SIN,
                slot::TRUNC,
                slot::FLOOR,
                slot::ROUND,
                slot::FMIN,
                slot::FMAX,
                slot::LOG,
                slot::GCD,
                slot::FMOD
            ],
            [0, 18, 19, 22, 23, 24, 25, 26, 27]
        );
        assert_eq!(
            [
                slot::BUF_FILL,
                slot::BUF_COPY,
                slot::BUF_SCALE,
                slot::BUF_ADD_FROM,
                slot::BUF_SCALE_FROM,
                slot::BUFFER_END
            ],
            [64, 65, 66, 67, 68, 69]
        );
        // The TSan range: fourteen hooks from 192, in the order of the sanitizer's own names (the last
        // two are the acquire and release annotations of the ring's indices).
        assert_eq!(
            [
                slot::TSAN_FUNC_ENTRY,
                slot::TSAN_FUNC_EXIT,
                slot::TSAN_READ1,
                slot::TSAN_READ8,
                slot::TSAN_UNALIGNED_READ16,
                slot::TSAN_WRITE1,
                slot::TSAN_WRITE8,
                slot::TSAN_UNALIGNED_WRITE16,
                slot::TSAN_ACQUIRE,
                slot::TSAN_RELEASE,
                slot::TSAN_END
            ],
            [192, 193, 194, 197, 198, 199, 202, 203, 204, 205, 206]
        );
        const { assert!(slot::TSAN_END <= slot::STR) };
        assert_eq!(IOBLOCK_ABI, 8);
        assert_eq!(slot::name(slot::POW), Some("pow"));
        assert_eq!(slot::name(slot::HOST), None);
    }

    #[test]
    fn the_layout_numbers_name_the_block_and_every_slot() {
        let all: std::vec::Vec<_> = layout_numbers().collect();
        assert_eq!(all.len(), 15 + IO_NUMBERS + slot::NAMED.len());
        let get = |n: &str| all.iter().find(|(m, _)| *m == n).map(|(_, v)| *v);
        assert_eq!(get("rt"), Some(offset_of!(IoBlock, rt) as u64));
        assert_eq!(get("rt.fns"), Some(offset_of!(RtTable, fns) as u64));
        assert_eq!(get("consts"), Some(offset_of!(IoBlock, consts) as u64));
        assert_eq!(
            (get("const.size"), get("const.payload")),
            (Some(16), Some(8))
        );
        assert_eq!(get("rt.slot.gcd"), Some(26));
        assert_eq!(get("rt.slot.host"), Some(256));
    }

    #[test]
    fn every_code_has_a_name() {
        for c in 0..FAULT_CODES {
            assert_ne!(fault_name(c), "unknown", "{c}");
        }
        assert_eq!(fault_name(FAULT_CODES), "unknown");
    }

    #[test]
    fn shim_ty_codes_round_trip_and_classify() {
        for code in 0..=31u8 {
            let ty = ShimTy::from_code(code).expect("valid ShimTy code");
            assert_eq!(ty.code(), code);
            assert_eq!(ty.is_view(), (12..=21).contains(&code));
            assert_eq!(ty.is_mut_view(), (17..=21).contains(&code));
            assert_eq!(ty.is_handle(), (22..=31).contains(&code));
        }
        for code in 32..=255u8 {
            assert_eq!(ShimTy::from_code(code), None, "code {code}");
        }
        let data = [1.0f32, 2.0, 3.0];
        let v = RtView::from_slice(&data);
        assert_eq!((v.ptr as *const f32, v.len), (data.as_ptr(), 3));
        let mut mut_data = [4i32, 5];
        let mv = RtView::from_mut_slice(&mut mut_data);
        assert_eq!((mv.ptr as *mut i32, mv.len), (mut_data.as_mut_ptr(), 2));
        assert!(RtView::default().ptr.is_null());
        assert_eq!(RtView::default().len, 0);
    }
}

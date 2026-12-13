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
//! Only 64-bit targets are supported, like the rest of the layout contract.
#![no_std]

use core::mem::{offset_of, size_of};

/// The version of the [`IoBlock`] layout. Bumped on any change to a type of this crate that
/// compiled code reads or writes. The object carries the number it was compiled against.
pub const IOBLOCK_ABI: u32 = 1;

/// `Fault::code` of a call that did not fault.
pub const FAULT_NONE: u32 = 0;
/// Integer overflow (every build, DESIGN 5.1), including `MIN / -1`.
pub const FAULT_OVERFLOW: u32 = 1;
/// Division or remainder by zero.
pub const FAULT_DIV_ZERO: u32 = 2;
/// An index out of range (lists and `IoBlock` accessors). `aux` packs the length in its high 32
/// bits (at most `u32::MAX`) and the index in its low 32 bits as an `i32`, saturated: an index
/// beyond the `i32` range reads as `i32::MIN` or `i32::MAX`, never as an index in range.
pub const FAULT_BOUNDS: u32 = 3;
/// A write to a list under iteration.
pub const FAULT_HELD_LIST: u32 = 4;
/// A write to a frozen (`const` or `Shared`) object or list.
pub const FAULT_FROZEN_WRITE: u32 = 5;
/// `panic("literal")`; `aux` is the index of the literal.
pub const FAULT_PANIC: u32 = 6;
/// A failed `assert`.
pub const FAULT_ASSERT: u32 = 7;
/// The loop budget ran out.
pub const FAULT_BUDGET: u32 = 8;
/// A failed conversion (`int(NaN)`, out of range, a failing narrowing).
pub const FAULT_CONVERT: u32 = 9;
/// An intrinsic's refusal (an empty `clamp` range).
pub const FAULT_INTRINSIC: u32 = 10;
/// A panic caught inside a runtime shim.
pub const FAULT_SHIM_PANIC: u32 = 11;
/// One past the last code this version of the compiler writes.
pub const FAULT_CODES: u32 = 12;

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
        _ => "unknown",
    }
}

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
    /// the literal of a panic. `0` otherwise.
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

/// One entry of the table of module values that are not literal-foldable.
#[repr(C)]
#[derive(Clone, Copy, Debug, Default)]
pub struct ConstEntry {
    /// INT, FLOAT, BOOL or OBJ.
    pub kind: u32,
    /// The value's bits, or the pointer of a graph-owned frozen object.
    pub payload: u64,
}

/// The function-pointer table of the runtime functions compiled code may call (7.4.5). The slot
/// numbers are fixed by [`IOBLOCK_ABI`]; row 7b fills them.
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
    pub in_channels: u32,
    pub out_channels: u32,
    pub side_channels: u32,
    /// Bit `c` set: input channel `c` is constant.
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

/// The offsets and size that the compiler records in the layout contract (`io.*`) and that
/// compiled code uses: `(name, value)` in a fixed order. The names are the part after `io.`.
pub fn layout_numbers() -> [(&'static str, u64); 8] {
    [
        ("abi", IOBLOCK_ABI as u64),
        ("size", size_of::<IoBlock>() as u64),
        ("budget", offset_of!(IoBlock, budget) as u64),
        ("fault", offset_of!(IoBlock, fault) as u64),
        ("fault.code", offset_of!(Fault, code) as u64),
        ("fault.fn_id", offset_of!(Fault, fn_id) as u64),
        ("fault.line", offset_of!(Fault, line) as u64),
        ("fault.aux", offset_of!(Fault, aux) as u64),
    ]
}

// The sizes the design's 64-bit layout has; a change here is a change of `IOBLOCK_ABI`.
const _: () = {
    assert!(size_of::<Fault>() == 24);
    assert!(offset_of!(Fault, aux) == 16);
    assert!(size_of::<usize>() == 8);
    assert!(offset_of!(IoBlock, abi) == 0);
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

    #[test]
    fn every_code_has_a_name() {
        for c in 0..FAULT_CODES {
            assert_ne!(fault_name(c), "unknown", "{c}");
        }
        assert_eq!(fault_name(FAULT_CODES), "unknown");
    }
}

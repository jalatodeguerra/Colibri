//! The numbers that compiled code bakes in, read from the layout contract of `colibri-core`
//! (`colibri_core::layout`) and from the `IoBlock` of `colibri-rt-abi`, never written down here
//! (real-time design 7.4.6).
//!
//! [`contract_layout`] is the running layout plus the `io.*` entries of this crate's block, which is
//! what an object records (`colibri_layout`) and what `activate` compares. [`Contract`] is the same
//! numbers, picked out by name for the lowering.

use colibri_core::layout::Layout;
use colibri_rt_abi::layout_numbers;

/// The layout of the running binary with the `io.*` entries of [`colibri_rt_abi`]: what an object
/// records (`colibri_layout`) and what `activate` compares (it lives in [`crate::activate`], which
/// the runner has without the compiler).
pub use crate::activate::contract_layout;

/// The numbers the lowering uses, as `i32` offsets and sizes (all of them are small).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Contract {
    /// `value.size`: the size of one `Value` (a field, a list element).
    pub value_size: i32,
    /// `value.word`: the payload word of an `Int`, a `Float`, or the pointer of a boxed value.
    pub value_word: i32,
    /// `value.byte`: the payload of a `Bool`.
    pub value_byte: i32,
    /// `value.narrow`: the 4 bytes of the payload of an `F32`.
    pub value_narrow: i32,
    /// `value.tag`: the byte that says which variant of `Value` a field or an element holds (the
    /// only tag compiled code reads is that of an `Option[C]`: `some` or not).
    pub value_tag: i32,
    /// `tag.some_obj`: the tag of `some(obj)`, the one form of `Option[C]` that holds an object
    /// (the walk of `activate` rewrote the boxed form into it); any other tag an `Option[C]` field
    /// has is `none` (design 7.4.6).
    pub tag_some_obj: u8,
    /// `rc.data`: from the pointer a `Value` holds to the object.
    pub rc_data: i32,
    /// `str.ptr`: the word of a `Value::Str` that holds the `Rc<str>` pointer (the data pointer is
    /// that plus `str.data`).
    pub str_ptr: i32,
    /// `str.len`: the length in bytes of a `Value::Str`.
    pub str_len: i32,
    /// `str.data`: from the `Rc<str>` pointer to the first byte.
    pub str_data: i32,
    /// `class.fields`: where the fields (inline) or the pointer to their block are.
    pub class_fields: i32,
    /// `class.inline`: the most fields an object keeps inline.
    pub class_inline: u32,
    /// `class.frozen`: the byte that is set on an object of a `Shared` copy or a `const`.
    pub class_frozen: i32,
    /// `class.ty`: the object's `TypeId` (a `u32`), what a `Dyn` call dispatches on.
    pub class_ty: i32,
    /// `dyn.val`: the `Value` an interface value (a `DynVal`) wraps, at this offset of the
    /// object its `Rc` points to.
    pub dyn_val: i32,
    pub list_len: i32,
    pub list_ptr: i32,
    /// `list.guard`: the word of the list that points at its guard (an `Rc<Guard>`).
    pub list_guard: i32,
    /// `guard.iterations`: the 8-byte word that is zero when the list may be written. It is the
    /// `u32` count of iterations (with the frozen bit) in its low half and, in its high half,
    /// the `u32` count of places (`guard.places`, checked to be 4 bytes further on; every
    /// target of the compiler is little-endian).
    pub guard_iterations: i32,
    /// `guard.frozen_mask`: the bit of `iterations` that says the list is frozen.
    pub guard_frozen_mask: u32,
    /// `buf.ptr`: the word of a `BufObj` that points at its first element.
    pub buf_ptr: i32,
    /// `buf.len`: the word of a `BufObj` that holds its length in elements.
    pub buf_len: i32,
    /// `buf.frozen`: the byte that is set on a `const` buffer and on the copy a `Shared` gives.
    pub buf_frozen: i32,
    /// `sync.handle.payload`: the word of a `SyncHandle` that holds the address of its payload (an
    /// `AtomicCell` or an `AtomicArray`, `Arc::as_ptr`, not the `ArcInner`). Fixed for the life
    /// of the handle.
    pub sync_payload: i32,
    /// `sync.atomic_cell.bits`: the 8-byte atomic word of an `AtomicCell`.
    pub sync_cell_bits: i32,
    /// `sync.atomic_array.len`: the 8-byte number of cells of an `AtomicArray` (never written
    /// after the array is made).
    pub sync_array_len: i32,
    /// `sync.atomic_array.cells`: the word of an `AtomicArray` that points at its first cell (an
    /// 8-byte atomic word; the cells never move).
    pub sync_array_cells: i32,
    /// `sync.ring.*` (row 10): the fields of the `Ring` payload compiled code reads, the capacity
    /// and its mask, the slot block, and the two indices.
    pub ring_cap: i32,
    pub ring_mask: i32,
    pub ring_slots: i32,
    pub ring_tail: i32,
    pub ring_head: i32,
    /// `sync.buffer_slot.*` (row 10): the `BufferSlot` words compiled code reads (`current()`
    /// and `swapped()`): the current buffer's address, its length and the `swapped` flag, which
    /// the host's latch wrote.
    pub slot_cur_ptr: i32,
    pub slot_cur_len: i32,
    pub slot_swapped: i32,
    /// `io.budget`: the loop budget of the call (an `i64`).
    pub io_budget: i32,
    pub io_fault: i32,
    pub io_fault_code: i32,
    pub io_fault_fn_id: i32,
    pub io_fault_line: i32,
    pub io_fault_aux: i32,
    /// `io.consts`: the word of the block that points at the first [`colibri_rt_abi::ConstEntry`]
    /// (colibri_rt_abi::ConstEntry) of the const table.
    pub io_consts: i32,
    /// `io.const.size`: the size of one entry of the const table.
    pub const_size: i32,
    /// `io.const.payload`: where the value's bits (or the object's address) are in an entry.
    pub const_payload: i32,
    /// The fields of the block that an io accessor loads (`io.frames` ... `io.transport.sig_den`,
    /// core row 21): offsets from the start of the block.
    pub io_in: IoFields,
    /// `io.rt`: the word of the block that points at the [`RtTable`](colibri_rt_abi::RtTable).
    pub io_rt: i32,
    /// `io.rt.fns`: the word of the table that points at its entries.
    pub rt_fns: i32,
    /// The slot numbers (`io.rt.slot.*`).
    pub slots: Slots,
}

/// The offsets of the fields of the `IoBlock` that the `@io(accessor)` methods read.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct IoFields {
    pub frames: i32,
    pub in_channels: i32,
    pub out_channels: i32,
    pub side_channels: i32,
    pub constant_in: i32,
    pub inputs: i32,
    pub outputs: i32,
    pub sidechain: i32,
    pub event_count: i32,
    pub event_kind: i32,
    pub event_time: i32,
    pub event_id: i32,
    pub event_chan: i32,
    pub event_value: i32,
    pub transport_valid: i32,
    pub tempo: i32,
    pub beat_position: i32,
    pub bar_start: i32,
    pub sig_num: i32,
    pub sig_den: i32,
}

/// The `RtTable` slot numbers compiled code uses, read from the layout like every other number:
/// the table is the only way compiled code reaches the runtime (7.4.5), and an object compiled
/// against other numbers is refused at `activate`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Slots {
    /// The slots of `Op::Math`'s functions, in the order of `MathFn::ALL`.
    pub math: [u32; 19],
    pub floor: u32,
    pub ceil: u32,
    pub nearest: u32,
    pub round: u32,
    pub fmin: u32,
    pub fmax: u32,
    /// `x % y` of two `float`s (an `f32` pair is widened).
    pub fmod: u32,
    pub log: u32,
    pub gcd: u32,
    /// The buffer kernels (`rt.slot.buf_*`).
    pub buf_fill: u32,
    pub buf_copy: u32,
    pub buf_scale: u32,
    pub buf_add_from: u32,
    pub buf_scale_from: u32,
    /// `str_eq` (`rt.slot.str_eq`, row 3.1 b): `a == b` of two `str`s.
    pub str_eq: u32,
    /// The TSan hooks (`rt.slot.tsan_*`, row 14): used only by an object made with
    /// `Options::tsan`.
    pub tsan_func_entry: u32,
    pub tsan_func_exit: u32,
    /// `__tsan_read1`, `2`, `4`, `8` and `__tsan_unaligned_read16`.
    pub tsan_read: [u32; 5],
    /// `__tsan_write1`, `2`, `4`, `8` and `__tsan_unaligned_write16`.
    pub tsan_write: [u32; 5],
    /// `__tsan_acquire` and `__tsan_release` (row 10).
    pub tsan_acquire: u32,
    pub tsan_release: u32,
    /// The first slot of the host shims of a program.
    pub host: u32,
}

impl Contract {
    /// Picks the numbers out of `layout`. `Err` names the entry that is missing or does not fit,
    /// and checks that the `io.*` entries are those of the block this compiler was built with.
    pub fn from_layout(layout: &Layout) -> Result<Contract, String> {
        let get = |name: &str| -> Result<u64, String> {
            layout
                .get(name)
                .ok_or_else(|| format!("the layout has no `{name}`"))
        };
        let off = |name: &str| -> Result<i32, String> {
            i32::try_from(get(name)?).map_err(|_| format!("`{name}` does not fit an offset"))
        };
        for (name, value) in layout_numbers() {
            let full = format!("io.{name}");
            let got = get(&full)?;
            if got != value {
                return Err(format!(
                    "`{full}` is {got} in the layout, {value} in colibri-rt-abi"
                ));
            }
        }
        let (iterations, places) = (get("guard.iterations")?, get("guard.places")?);
        if iterations.checked_add(4) != Some(places) {
            return Err(format!(
                "the guard's counters are at {iterations} and {places}: the compiler reads them \
                 as one word, iterations first"
            ));
        }
        // The element kinds of a buffer are the numbers the kernels of the run-time crate take.
        for (name, kind, size) in [
            ("f32", colibri_rt_abi::ELEM_F32, 4),
            ("f64", colibri_rt_abi::ELEM_F64, 8),
            ("i32", colibri_rt_abi::ELEM_I32, 4),
            ("i64", colibri_rt_abi::ELEM_I64, 8),
            ("u8", colibri_rt_abi::ELEM_U8, 1),
        ] {
            let (k, s) = (
                get(&format!("buf.kind.{name}"))?,
                get(&format!("buf.stride.{name}"))?,
            );
            if k != u64::from(kind) || s != size {
                return Err(format!(
                    "the buffer element `{name}` is kind {k}, {s} bytes in the layout, kind {kind}, \
                     {size} bytes in colibri-rt-abi"
                ));
            }
        }
        // The atomic accesses of the handles are 8 bytes wide and must be naturally aligned (a
        // misaligned atomic traps): the payloads are 8-aligned (`sync.rs` asserts it), so their
        // offsets must be multiples of 8 and inside the payload.
        let (bits, cell_size) = (get("sync.atomic_cell.bits")?, get("sync.atomic_cell.size")?);
        if bits % 8 != 0 || bits.checked_add(8).is_none_or(|end| end > cell_size) {
            return Err(format!(
                "`sync.atomic_cell.bits` is {bits} in a cell of {cell_size} bytes: compiled code \
                 reads an aligned 8-byte word"
            ));
        }
        for name in [
            "sync.handle.payload",
            "sync.atomic_array.len",
            "sync.atomic_array.cells",
            "sync.ring.cap",
            "sync.ring.mask",
            "sync.ring.slots",
            "sync.ring.tail",
            "sync.ring.head",
            "sync.buffer_slot.cur_ptr",
            "sync.buffer_slot.cur_len",
            "sync.buffer_slot.swapped",
        ] {
            let at = get(name)?;
            if at % 8 != 0 {
                return Err(format!(
                    "`{name}` is {at}: compiled code reads an aligned word"
                ));
            }
        }
        // The handle kinds are the numbers of the core: the activate-time walk compares them
        // with the kind that the type of a field needs (`Handle::code`).
        for (name, kind) in [
            ("sync.kind.bool", colibri_core::sync::KIND_BOOL),
            ("sync.kind.int", colibri_core::sync::KIND_INT),
            ("sync.kind.float", colibri_core::sync::KIND_FLOAT),
            ("sync.kind.params", colibri_core::sync::KIND_PARAMS),
            ("sync.kind.ring", colibri_core::sync::KIND_RING),
            (
                "sync.kind.buffer_slot",
                colibri_core::sync::KIND_BUFFER_SLOT,
            ),
        ] {
            let got = get(name)?;
            if got != u64::from(kind) {
                return Err(format!(
                    "`{name}` is {got} in the layout, {kind} in colibri-core"
                ));
            }
        }
        let slot_of = |name: &str| -> Result<u32, String> {
            let full = format!("rt.slot.{name}");
            let n = get(&format!("io.{full}"))?;
            u32::try_from(n).map_err(|_| format!("`io.{full}` does not fit a slot number"))
        };
        let mut math = [0u32; 19];
        for (i, f) in colibri_check::hir::MathFn::ALL.into_iter().enumerate() {
            math[i] = slot_of(f.name())?;
        }
        let slots = Slots {
            math,
            floor: slot_of("floor")?,
            ceil: slot_of("ceil")?,
            nearest: slot_of("nearest")?,
            round: slot_of("round")?,
            fmin: slot_of("fmin")?,
            fmax: slot_of("fmax")?,
            fmod: slot_of("fmod")?,
            log: slot_of("log")?,
            gcd: slot_of("gcd")?,
            buf_fill: slot_of("buf_fill")?,
            buf_copy: slot_of("buf_copy")?,
            buf_scale: slot_of("buf_scale")?,
            buf_add_from: slot_of("buf_add_from")?,
            buf_scale_from: slot_of("buf_scale_from")?,
            str_eq: slot_of("str_eq")?,
            tsan_func_entry: slot_of("tsan_func_entry")?,
            tsan_func_exit: slot_of("tsan_func_exit")?,
            tsan_read: [
                slot_of("tsan_read1")?,
                slot_of("tsan_read2")?,
                slot_of("tsan_read4")?,
                slot_of("tsan_read8")?,
                slot_of("tsan_unaligned_read16")?,
            ],
            tsan_write: [
                slot_of("tsan_write1")?,
                slot_of("tsan_write2")?,
                slot_of("tsan_write4")?,
                slot_of("tsan_write8")?,
                slot_of("tsan_unaligned_write16")?,
            ],
            tsan_acquire: slot_of("tsan_acquire")?,
            tsan_release: slot_of("tsan_release")?,
            host: slot_of("host")?,
        };
        Ok(Contract {
            value_size: off("value.size")?,
            value_word: off("value.word")?,
            value_byte: off("value.byte")?,
            value_narrow: off("value.narrow")?,
            value_tag: off("value.tag")?,
            tag_some_obj: u8::try_from(get("tag.some_obj")?)
                .map_err(|_| "`tag.some_obj` does not fit a tag".to_string())?,
            rc_data: off("rc.data")?,
            str_ptr: off("str.ptr")?,
            str_len: off("str.len")?,
            str_data: off("str.data")?,
            class_fields: off("class.fields")?,
            class_inline: u32::try_from(get("class.inline")?)
                .map_err(|_| "`class.inline` does not fit".to_string())?,
            class_frozen: off("class.frozen")?,
            class_ty: off("class.ty")?,
            dyn_val: off("dyn.val")?,
            list_len: off("list.len")?,
            list_ptr: off("list.ptr")?,
            list_guard: off("list.guard")?,
            guard_iterations: off("guard.iterations")?,
            guard_frozen_mask: u32::try_from(get("guard.frozen_mask")?)
                .map_err(|_| "`guard.frozen_mask` does not fit".to_string())?,
            buf_ptr: off("buf.ptr")?,
            buf_len: off("buf.len")?,
            buf_frozen: off("buf.frozen")?,
            sync_payload: off("sync.handle.payload")?,
            sync_cell_bits: off("sync.atomic_cell.bits")?,
            sync_array_len: off("sync.atomic_array.len")?,
            sync_array_cells: off("sync.atomic_array.cells")?,
            ring_cap: off("sync.ring.cap")?,
            ring_mask: off("sync.ring.mask")?,
            ring_slots: off("sync.ring.slots")?,
            ring_tail: off("sync.ring.tail")?,
            ring_head: off("sync.ring.head")?,
            slot_cur_ptr: off("sync.buffer_slot.cur_ptr")?,
            slot_cur_len: off("sync.buffer_slot.cur_len")?,
            slot_swapped: off("sync.buffer_slot.swapped")?,
            io_budget: off("io.budget")?,
            io_fault: off("io.fault")?,
            io_fault_code: off("io.fault.code")?,
            io_fault_fn_id: off("io.fault.fn_id")?,
            io_fault_line: off("io.fault.line")?,
            io_fault_aux: off("io.fault.aux")?,
            io_consts: off("io.consts")?,
            const_size: off("io.const.size")?,
            const_payload: off("io.const.payload")?,
            io_in: IoFields {
                frames: off("io.frames")?,
                in_channels: off("io.in_channels")?,
                out_channels: off("io.out_channels")?,
                side_channels: off("io.side_channels")?,
                constant_in: off("io.constant_in")?,
                inputs: off("io.inputs")?,
                outputs: off("io.outputs")?,
                sidechain: off("io.sidechain")?,
                event_count: off("io.events.count")?,
                event_kind: off("io.events.kind")?,
                event_time: off("io.events.time")?,
                event_id: off("io.events.id")?,
                event_chan: off("io.events.chan")?,
                event_value: off("io.events.value")?,
                transport_valid: off("io.transport.valid")?,
                tempo: off("io.transport.tempo")?,
                beat_position: off("io.transport.beat_position")?,
                bar_start: off("io.transport.bar_start")?,
                sig_num: off("io.transport.sig_num")?,
                sig_den: off("io.transport.sig_den")?,
            },
            io_rt: off("io.rt")?,
            rt_fns: off("io.rt.fns")?,
            slots,
        })
    }

    /// The numbers of the running binary.
    pub fn running() -> Result<Contract, String> {
        Contract::from_layout(&contract_layout().map_err(|e| e.to_string())?)
    }

    /// Whether an object of a class of `nfields` fields keeps them inline (from `class.fields`
    /// of the object) or in a block (whose pointer is at `class.fields`), as `ClassObj` decides.
    pub fn fields_inline(&self, nfields: usize) -> bool {
        nfields <= self.class_inline as usize
    }
}

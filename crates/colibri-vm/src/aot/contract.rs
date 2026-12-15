//! The numbers that compiled code bakes in, read from the layout contract of `colibri-core`
//! (`colibri_core::layout`) and from the `IoBlock` of `colibri-rt-abi`, never written down here
//! (real-time design 7.4.6).
//!
//! [`contract_layout`] is the running layout plus the `io.*` entries of this crate's block, which is
//! what an object records (`colibri_layout`) and what `activate` compares. [`Contract`] is the same
//! numbers, picked out by name for the lowering.

use colibri_core::layout::{Layout, LayoutError};
use colibri_rt_abi::layout_numbers;

/// The layout of the running binary with the `io.*` entries of [`colibri_rt_abi`] pushed after
/// the core's, in the order [`layout_numbers`] gives.
pub fn contract_layout() -> Result<Layout, LayoutError> {
    let mut l = Layout::running()?.clone();
    for (name, value) in layout_numbers() {
        l.push(format!("io.{name}"), value)?;
    }
    Ok(l)
}

/// The numbers the lowering uses, as `i32` offsets and sizes (all of them are small).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Contract {
    /// `value.size`: the size of one `Value` (a field, a list element).
    pub value_size: i32,
    /// `value.word`: the payload word of an `Int`, a `Float`, or the pointer of a boxed value.
    pub value_word: i32,
    /// `value.byte`: the payload of a `Bool`.
    pub value_byte: i32,
    /// `rc.data`: from the pointer a `Value` holds to the object.
    pub rc_data: i32,
    /// `class.fields`: where the fields (inline) or the pointer to their block are.
    pub class_fields: i32,
    /// `class.inline`: the most fields an object keeps inline.
    pub class_inline: u32,
    /// `class.frozen`: the byte that is set on an object of a `Shared` copy or a `const`.
    pub class_frozen: i32,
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
    /// `io.budget`: the loop budget of the call (an `i64`).
    pub io_budget: i32,
    pub io_fault: i32,
    pub io_fault_code: i32,
    pub io_fault_fn_id: i32,
    pub io_fault_line: i32,
    pub io_fault_aux: i32,
    /// `io.rt`: the word of the block that points at the [`RtTable`](colibri_rt_abi::RtTable).
    pub io_rt: i32,
    /// `io.rt.fns`: the word of the table that points at its entries.
    pub rt_fns: i32,
    /// The slot numbers (`io.rt.slot.*`).
    pub slots: Slots,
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
    pub log: u32,
    pub gcd: u32,
    /// The buffer kernels (`rt.slot.buf_*`).
    pub buf_fill: u32,
    pub buf_copy: u32,
    pub buf_scale: u32,
    pub buf_add_from: u32,
    pub buf_scale_from: u32,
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
            log: slot_of("log")?,
            gcd: slot_of("gcd")?,
            buf_fill: slot_of("buf_fill")?,
            buf_copy: slot_of("buf_copy")?,
            buf_scale: slot_of("buf_scale")?,
            buf_add_from: slot_of("buf_add_from")?,
            buf_scale_from: slot_of("buf_scale_from")?,
            host: slot_of("host")?,
        };
        Ok(Contract {
            value_size: off("value.size")?,
            value_word: off("value.word")?,
            value_byte: off("value.byte")?,
            rc_data: off("rc.data")?,
            class_fields: off("class.fields")?,
            class_inline: u32::try_from(get("class.inline")?)
                .map_err(|_| "`class.inline` does not fit".to_string())?,
            class_frozen: off("class.frozen")?,
            list_len: off("list.len")?,
            list_ptr: off("list.ptr")?,
            list_guard: off("list.guard")?,
            guard_iterations: off("guard.iterations")?,
            guard_frozen_mask: u32::try_from(get("guard.frozen_mask")?)
                .map_err(|_| "`guard.frozen_mask` does not fit".to_string())?,
            buf_ptr: off("buf.ptr")?,
            buf_len: off("buf.len")?,
            buf_frozen: off("buf.frozen")?,
            io_budget: off("io.budget")?,
            io_fault: off("io.fault")?,
            io_fault_code: off("io.fault.code")?,
            io_fault_fn_id: off("io.fault.fn_id")?,
            io_fault_line: off("io.fault.line")?,
            io_fault_aux: off("io.fault.aux")?,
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

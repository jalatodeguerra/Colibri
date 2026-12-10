//! Inline fast paths for class objects, lists and reference counts (speed plan 3c).
//!
//! Each emitter here is the machine-code form of a sequence that `driver.rs` (`mod heap`) writes
//! in Rust, step for step, for Miri; change one and the other. Every sequence has the same shape:
//! a chain of tests, each of which leaves for the `slow` block when it fails (nothing has been
//! changed by then), and then the work, which cannot fail and calls nothing. The slow block is
//! the instruction's own helper, as it was before, out of line: what the helper does with a
//! conflicting borrow, a frozen object, an index out of range, a value that is not the kind
//! asked for or a reference that is the last one is still its job.
//!
//! What the sequences rely on is the layout probe's (`super::super::layout::Heap`), never the
//! constants of the contract directly.
//!
//! # The reference-count protocol
//!
//! Inline code changes a count in two ways only: one more reference (a copy), and one fewer when
//! another reference remains. It never counts down from one: the last reference is released by the
//! helper (`release_old`), which runs the `Drop` hook, records the death, materialises the frames
//! and charges the budget. Only values whose payload is a thin `Rc` of a sized object (`Obj`,
//! `SomeObj`, `List`: `Heap::rc_tag_mask`) are counted inline; a `Weak`, a `Closure` (the leak
//! detector's registry holds it weakly), a `Host` or a handle value is the helper's. When a
//! reference is let go, the register is written first (`()`, or the new value) and the count goes
//! down after, so that nothing that reads the register finds a value whose reference is gone.
//! (There is no call between the two, so no landing pad can see the register in between either:
//! the order is the one `Op::Drop` has, and what a future call there would need.)
//!
//! A count going up cannot overflow: it would take 2^63 references, each in a register or a field
//! of 24 bytes.

use cranelift_codegen::ir::condcodes::IntCC;
use cranelift_codegen::ir::types::{I8, I32, I64};
use cranelift_codegen::ir::{Block, InstBuilder, MemFlagsData, Value};

use super::{Kind, Layout, Lower, Reg};
use crate::native::layout::Heap;

/// Where the fast path ends: the block that the slow path jumps to once it has done its work.
pub(super) struct Fork {
    pub slow: Block,
    pub done: Block,
}

impl Lower<'_, '_> {
    /// The probed layout, when native code may touch objects and lists itself, and the
    /// instruction is in a loop (`Lower::hot`: an instruction that runs once is not worth the code).
    pub(super) fn heap_layout(&self) -> Option<(Layout, Heap)> {
        let lay = self.lay.filter(|_| self.hot)?;
        lay.heap.map(|h| (lay, h))
    }

    /// [`heap_layout`] for an instruction whose inline path works on some values only (a copy, a
    /// drop, an overwrite, a read of a part that is not a scalar, a write of a value whose kind
    /// the analysis does not know): under `auto`, only where the compiler's types say it would
    /// mostly work (`Lower::likely`). Elsewhere the instruction is its helper's, which `Worth`
    /// charges as a call: crediting it as inline would make `auto` compile loops (of strings, of
    /// objects whose last release runs a hook) that then run slower than the interpreter.
    pub(super) fn value_layout(&self) -> Option<(Layout, Heap)> {
        self.heap_layout().filter(|_| self.likely)
    }

    /// The layout for a read of a part (a field, an element, an unpacked part) into a register:
    /// [`heap_layout`] when the analysis knows it is a scalar of kind `expected`, otherwise
    /// [`value_layout`] (a copy of whatever the part is).
    pub(super) fn part_layout(&self, expected: Option<Kind>) -> Option<(Layout, Heap)> {
        if expected.is_some() {
            self.heap_layout()
        } else {
            self.value_layout()
        }
    }

    /// Starts an inline attempt: `slow` (cold) is where every test that fails goes, `done` is
    /// where the attempt and the slow path meet. The caller emits the fast path, then
    /// [`open_slow`], emits the helper's path, then [`close_slow`] and goes on.
    pub(super) fn fork(&mut self) -> Fork {
        let (slow, done) = (self.b.create_block(), self.b.create_block());
        self.mark_cold(slow);
        Fork { slow, done }
    }

    /// Ends the fast path of `fork` and opens its slow path (the instruction's helper).
    pub(super) fn open_slow(&mut self, fork: &Fork) {
        self.b.ins().jump(fork.done, &[]);
        self.b.switch_to_block(fork.slow);
        self.inline_ops += 1;
    }

    /// Ends the slow path of `fork`: control meets the fast path in `done`.
    pub(super) fn close_slow(&mut self, fork: &Fork) {
        self.b.ins().jump(fork.done, &[]);
        self.b.switch_to_block(fork.done);
    }

    /// Goes on when `ok`, leaves for `slow` otherwise.
    fn need(&mut self, ok: Value, slow: Block) {
        let next = self.b.create_block();
        self.b.ins().brif(ok, next, &[], slow, &[]);
        self.b.switch_to_block(next);
    }

    /// The address of the first register of the running frame.
    pub(super) fn frame_addr(&mut self, lay: &Layout) -> Value {
        let regs = self
            .b
            .ins()
            .load(I64, MemFlagsData::trusted(), self.ctx, self.off_regs_ptr);
        let base = self.b.use_var(self.basev);
        let off = self.b.ins().imul_imm_s(base, lay.size);
        self.b.ins().iadd(regs, off)
    }

    /// The address of register `r` of the frame at `frame`.
    pub(super) fn reg_in(&mut self, lay: &Layout, frame: Value, r: Reg) -> Value {
        self.b.ins().iadd_imm_s(frame, i64::from(r) * lay.size)
    }

    fn load_tag(&mut self, at: Value) -> Value {
        self.b.ins().load(I8, MemFlagsData::trusted(), at, 0)
    }

    /// A condition: the value at `at` has tag `tag`.
    fn tag_is(&mut self, at: Value, tag: u8) -> Value {
        let t = self.load_tag(at);
        self.b.ins().icmp_imm_s(IntCC::Equal, t, i64::from(tag))
    }

    /// Goes on only if tag `t` is one of the bits of `mask`, to `slow` otherwise. A tag of 32 or
    /// more is in no mask: the shift alone would take it modulo 32 (Cranelift masks the amount),
    /// so that a variant added past tag 31 would pass as the one 32 below it. Two tests, each a
    /// compare and a branch (a single condition made of both costs a few instructions more on
    /// every counted copy and drop).
    fn need_tag_in(&mut self, t: Value, mask: u32, slow: Block) {
        let t32 = self.b.ins().uextend(I32, t);
        let small = self.b.ins().icmp_imm_s(IntCC::UnsignedLessThan, t32, 32);
        self.need(small, slow);
        let m = self.b.ins().iconst(I32, i64::from(mask));
        let bit = self.b.ins().ushr(m, t32);
        let one = self.b.ins().iconst(I32, 1);
        let bit = self.b.ins().band(bit, one);
        let set = self.b.ins().icmp_imm_s(IntCC::NotEqual, bit, 0);
        self.need(set, slow);
    }

    /// The object of a `Rc` held in the word of the value at `at`, which must have tag `tag`.
    fn rc_object(&mut self, lay: &Layout, h: &Heap, at: Value, tag: u8, slow: Block) -> Value {
        let is = self.tag_is(at, tag);
        self.need(is, slow);
        let w = self
            .b
            .ins()
            .load(I64, MemFlagsData::trusted(), at, lay.word);
        self.b.ins().iadd_imm_s(w, i64::from(h.rc_data))
    }

    // ---- class objects ----

    /// The address of field `idx` of the class object held by the register at `at`. `write`: the
    /// field is to be written, so the object must be neither frozen nor borrowed at all; for a read
    /// it must not have a writer. A missing field (a dead object) is the slow path's.
    fn obj_field(
        &mut self,
        (lay, h): (&Layout, &Heap),
        at: Value,
        idx: u16,
        write: bool,
        slow: Block,
    ) -> Value {
        let flags = MemFlagsData::trusted();
        let o = self.rc_object(lay, h, at, h.tag_obj, slow);
        if write {
            let frozen = self.b.ins().load(I8, flags, o, h.obj_frozen);
            let ok = self.b.ins().icmp_imm_s(IntCC::Equal, frozen, 0);
            self.need(ok, slow);
        }
        let borrow = self.b.ins().load(I32, flags, o, h.obj_borrow);
        let ok = if write {
            self.b.ins().icmp_imm_s(IntCC::Equal, borrow, 0)
        } else {
            self.b
                .ins()
                .icmp_imm_s(IntCC::SignedGreaterThanOrEqual, borrow, 0)
        };
        self.need(ok, slow);
        let len = self.b.ins().load(I32, flags, o, h.obj_len);
        let present = self
            .b
            .ins()
            .icmp_imm_s(IntCC::UnsignedGreaterThan, len, i64::from(idx));
        self.need(present, slow);
        // The fields are inline up to `obj_inline` of them, and in a block above that.
        let (inline, block, join) = (
            self.b.create_block(),
            self.b.create_block(),
            self.b.create_block(),
        );
        self.b.append_block_param(join, I64);
        let few =
            self.b
                .ins()
                .icmp_imm_s(IntCC::UnsignedLessThanOrEqual, len, i64::from(h.obj_inline));
        self.b.ins().brif(few, inline, &[], block, &[]);
        self.b.switch_to_block(inline);
        let here = self.b.ins().iadd_imm_s(o, i64::from(h.obj_fields));
        self.b.ins().jump(join, &[here.into()]);
        self.b.switch_to_block(block);
        let there = self.b.ins().load(I64, flags, o, h.obj_fields);
        self.b.ins().jump(join, &[there.into()]);
        self.b.switch_to_block(join);
        let base = self.b.block_params(join)[0];
        self.b.ins().iadd_imm_s(base, i64::from(idx) * lay.size)
    }

    // ---- lists ----

    /// The list held by the register at `at`, as an address. `write`: the list is to be changed, so
    /// nothing may hold it (no borrow, and a guard that says free: no iteration, no place, not
    /// frozen); a read needs only that no one is writing it.
    fn list_object(
        &mut self,
        (lay, h): (&Layout, &Heap),
        at: Value,
        write: bool,
        slow: Block,
    ) -> Value {
        let flags = MemFlagsData::trusted();
        let l = self.rc_object(lay, h, at, lay.tag_list, slow);
        let borrow = self.b.ins().load(I64, flags, l, h.list_borrow);
        let ok = if write {
            self.b.ins().icmp_imm_s(IntCC::Equal, borrow, 0)
        } else {
            self.b
                .ins()
                .icmp_imm_s(IntCC::SignedGreaterThanOrEqual, borrow, 0)
        };
        self.need(ok, slow);
        if write {
            let gw = self.b.ins().load(I64, flags, l, h.list_guard);
            let g = self.b.ins().iadd_imm_s(gw, i64::from(h.rc_data));
            let held = self.b.ins().load(I64, flags, g, h.guard_held);
            let free = self.b.ins().icmp_imm_s(IntCC::Equal, held, 0);
            self.need(free, slow);
        }
        l
    }

    /// The address of element `idx` (an `i64`, unsigned for the test: a negative index is past the
    /// end) of the list object `l`, or the slow path when it is not inside the list.
    fn list_elem(
        &mut self,
        (lay, h): (&Layout, &Heap),
        l: Value,
        idx: Value,
        slow: Block,
    ) -> Value {
        let flags = MemFlagsData::trusted();
        let len = self.b.ins().load(I64, flags, l, h.list_len);
        let inside = self.b.ins().icmp(IntCC::UnsignedLessThan, idx, len);
        self.need(inside, slow);
        let buf = self.b.ins().load(I64, flags, l, h.list_ptr);
        let off = self.b.ins().imul_imm_s(idx, lay.size);
        self.b.ins().iadd(buf, off)
    }

    // ---- scalars and values in memory ----

    /// The 64 bits of the scalar of kind `k` at `at`, when its tag says it is one; the slow path
    /// otherwise.
    fn scalar_at(&mut self, lay: &Layout, at: Value, k: Kind, slow: Block) -> Value {
        let is = self.tag_is(at, Self::tag_of_kind(lay, k));
        self.need(is, slow);
        let flags = MemFlagsData::trusted();
        match k {
            Kind::Int | Kind::Float => self.b.ins().load(I64, flags, at, lay.word),
            Kind::Bool => {
                let b = self.b.ins().load(I8, flags, at, lay.byte);
                self.b.ins().uextend(I64, b)
            }
            Kind::Unit => self.b.ins().iconst(I64, 0),
        }
    }

    /// Writes the scalar of kind `k` with payload `bits` over the plain scalar at `at` (the
    /// caller checked that it is one, so nothing is released).
    fn put_scalar(&mut self, lay: &Layout, at: Value, k: Kind, bits: Value) {
        let flags = MemFlagsData::trusted();
        let tag = self
            .b
            .ins()
            .iconst(I8, i64::from(Self::tag_of_kind(lay, k)));
        self.b.ins().store(flags, tag, at, 0);
        match k {
            Kind::Int | Kind::Float => {
                self.b.ins().store(flags, bits, at, lay.word);
            }
            Kind::Bool => {
                let b = self.b.ins().ireduce(I8, bits);
                self.b.ins().store(flags, b, at, lay.byte);
            }
            Kind::Unit => {}
        }
    }

    /// Goes on when the value at `at` is a plain scalar (so that overwriting it is not a release).
    fn need_plain(&mut self, lay: &Layout, at: Value, slow: Block) {
        let plain = self.is_plain_at(lay, at);
        self.need(plain, slow);
    }

    /// Writes the three words of the value at `from` over `to` (which holds a plain scalar, or is
    /// being filled). A bit copy: what the count of an `Rc` needs is the caller's.
    fn copy_words(&mut self, from: Value, to: Value) {
        for off in [0, 8, 16] {
            let w = self.b.ins().load(I64, MemFlagsData::trusted(), from, off);
            self.b.ins().store(MemFlagsData::trusted(), w, to, off);
        }
    }

    /// One more reference to the object whose `Rc` word is `w`.
    fn count_up(&mut self, h: &Heap, w: Value) {
        let flags = MemFlagsData::trusted();
        let n = self.b.ins().load(I64, flags, w, h.rc_strong);
        let n = self.b.ins().iadd_imm_s(n, 1);
        self.b.ins().store(flags, n, w, h.rc_strong);
    }

    /// One reference fewer to the object whose `Rc` word is `w`, which has more than one (the
    /// caller tested that: this never counts down to zero).
    fn count_down(&mut self, h: &Heap, w: Value) {
        let flags = MemFlagsData::trusted();
        let n = self.b.ins().load(I64, flags, w, h.rc_strong);
        let n = self.b.ins().iadd_imm_s(n, -1);
        self.b.ins().store(flags, n, w, h.rc_strong);
    }

    /// `*to = (*from).dup()` for `to` that holds a plain scalar: a bit copy of a plain scalar,
    /// and for a counted `Rc` one more reference and the copy. Anything else is the slow path's.
    pub(super) fn dup_into(
        &mut self,
        (lay, h): (&Layout, &Heap),
        from: Value,
        to: Value,
        slow: Block,
    ) {
        self.need_plain(lay, to, slow);
        let t = self.load_tag(from);
        let plain = self
            .b
            .ins()
            .icmp_imm_s(IntCC::UnsignedLessThan, t, i64::from(lay.first_boxed));
        let (scalar, counted, join) = (
            self.b.create_block(),
            self.b.create_block(),
            self.b.create_block(),
        );
        self.b.ins().brif(plain, scalar, &[], counted, &[]);
        self.b.switch_to_block(scalar);
        self.copy_words(from, to);
        self.b.ins().jump(join, &[]);
        self.b.switch_to_block(counted);
        self.need_tag_in(t, h.rc_tag_mask(), slow);
        let w = self
            .b
            .ins()
            .load(I64, MemFlagsData::trusted(), from, lay.word);
        self.count_up(h, w);
        self.copy_words(from, to);
        self.b.ins().jump(join, &[]);
        self.b.switch_to_block(join);
    }

    /// Lets go of the value that register `at` holds, leaving `()`: a plain scalar by its tag; a
    /// counted `Rc` that has another reference by writing `()` and then counting down. The last
    /// reference (and any other value) is the slow path's: it runs hooks.
    pub(super) fn drop_inline(&mut self, (lay, h): (&Layout, &Heap), at: Value, slow: Block) {
        let t = self.load_tag(at);
        let plain = self
            .b
            .ins()
            .icmp_imm_s(IntCC::UnsignedLessThan, t, i64::from(lay.first_boxed));
        let (scalar, counted, join) = (
            self.b.create_block(),
            self.b.create_block(),
            self.b.create_block(),
        );
        self.b.ins().brif(plain, scalar, &[], counted, &[]);
        self.b.switch_to_block(scalar);
        self.set_unit_at(lay, at);
        self.b.ins().jump(join, &[]);
        self.b.switch_to_block(counted);
        self.need_tag_in(t, h.rc_tag_mask(), slow);
        let w = self
            .b
            .ins()
            .load(I64, MemFlagsData::trusted(), at, lay.word);
        let n = self
            .b
            .ins()
            .load(I64, MemFlagsData::trusted(), w, h.rc_strong);
        // Another reference remains: the last one (or a count that is not one) is the slow path's.
        let shared = self.b.ins().icmp_imm_s(IntCC::UnsignedGreaterThan, n, 1);
        self.need(shared, slow);
        // The register first, the count after.
        self.set_unit_at(lay, at);
        self.count_down(h, w);
        self.b.ins().jump(join, &[]);
        self.b.switch_to_block(join);
    }

    /// `local = take(from)`: the value in `from` moves to `to` (leaving `()`), and what `to` held
    /// is let go, as `drop_inline` does: a plain scalar is overwritten, a counted `Rc` with another
    /// reference is overwritten and counted down. The last reference is the slow path's.
    pub(super) fn store_local_inline(
        &mut self,
        (lay, h): (&Layout, &Heap),
        (to, from): (Value, Value),
        slow: Block,
    ) {
        let t = self.load_tag(to);
        let plain = self
            .b
            .ins()
            .icmp_imm_s(IntCC::UnsignedLessThan, t, i64::from(lay.first_boxed));
        let (scalar, counted, join) = (
            self.b.create_block(),
            self.b.create_block(),
            self.b.create_block(),
        );
        self.b.ins().brif(plain, scalar, &[], counted, &[]);
        self.b.switch_to_block(scalar);
        self.move_value(lay, from, to);
        self.b.ins().jump(join, &[]);
        self.b.switch_to_block(counted);
        self.need_tag_in(t, h.rc_tag_mask(), slow);
        let w = self
            .b
            .ins()
            .load(I64, MemFlagsData::trusted(), to, lay.word);
        let n = self
            .b
            .ins()
            .load(I64, MemFlagsData::trusted(), w, h.rc_strong);
        let shared = self.b.ins().icmp_imm_s(IntCC::UnsignedGreaterThan, n, 1);
        self.need(shared, slow);
        // The register takes the new value first (the old reference is no longer in it), then the
        // old object's count goes down.
        self.move_value(lay, from, to);
        self.count_down(h, w);
        self.b.ins().jump(join, &[]);
        self.b.switch_to_block(join);
    }

    // ---- the instructions ----

    /// Field `idx` of the object in register `s`: the bits of a scalar of kind `k` (`Some`), or
    /// (`None`) a copy of any value, into register `d`, which must hold a plain scalar.
    pub(super) fn obj_get_inline(
        &mut self,
        hl: (&Layout, &Heap),
        (s, idx, d): (Reg, u16, Reg),
        k: Option<Kind>,
        slow: Block,
    ) -> Option<Value> {
        let frame = self.frame_addr(hl.0);
        let at = self.reg_in(hl.0, frame, s);
        let field = self.obj_field(hl, at, idx, false, slow);
        match k {
            Some(k) => Some(self.scalar_at(hl.0, field, k, slow)),
            None => {
                let to = self.reg_in(hl.0, frame, d);
                self.dup_into(hl, field, to, slow);
                None
            }
        }
    }

    /// `object.<idx> = value` where the value is the scalar `(k, bits)` (`Ok`), or the value in
    /// register `v` (`Err`: moved, leaving `()`). The field must hold a plain scalar, so that
    /// nothing is released.
    pub(super) fn obj_set_inline(
        &mut self,
        hl: (&Layout, &Heap),
        (a, idx): (Reg, u16),
        value: Result<(Kind, Value), Reg>,
        slow: Block,
    ) {
        let frame = self.frame_addr(hl.0);
        let at = self.reg_in(hl.0, frame, a);
        let field = self.obj_field(hl, at, idx, true, slow);
        self.need_plain(hl.0, field, slow);
        match value {
            Ok((k, bits)) => self.put_scalar(hl.0, field, k, bits),
            Err(v) => {
                let from = self.reg_in(hl.0, frame, v);
                self.move_value(hl.0, from, field);
            }
        }
    }

    /// `Unpack` of part `i` of the value in register `s` into register `d`: for a class object, field `i`
    /// (as `obj_get_inline`); for a `SomeObj`, part 0, which is the object itself (a new `Obj`
    /// value with one more reference). Any other value is the helper's.
    pub(super) fn unpack_inline(
        &mut self,
        hl: (&Layout, &Heap),
        (s, i, d): (Reg, u16, Reg),
        k: Option<Kind>,
        slow: Block,
    ) -> Option<Value> {
        let (lay, h) = hl;
        let flags = MemFlagsData::trusted();
        if k.is_some() || i != 0 {
            return self.obj_get_inline(hl, (s, i, d), k, slow);
        }
        let frame = self.frame_addr(lay);
        let (at, to) = (self.reg_in(lay, frame, s), self.reg_in(lay, frame, d));
        let t = self.load_tag(at);
        let is_some = self
            .b
            .ins()
            .icmp_imm_s(IntCC::Equal, t, i64::from(h.tag_some_obj));
        let (some, obj, join) = (
            self.b.create_block(),
            self.b.create_block(),
            self.b.create_block(),
        );
        self.b.ins().brif(is_some, some, &[], obj, &[]);
        self.b.switch_to_block(some);
        self.need_plain(lay, to, slow);
        let w = self.b.ins().load(I64, flags, at, lay.word);
        self.count_up(h, w);
        let tag = self.b.ins().iconst(I8, i64::from(h.tag_obj));
        self.b.ins().store(flags, tag, to, 0);
        self.b.ins().store(flags, w, to, lay.word);
        self.b.ins().jump(join, &[]);
        self.b.switch_to_block(obj);
        let field = self.obj_field(hl, at, i, false, slow);
        self.dup_into(hl, field, to, slow);
        self.b.ins().jump(join, &[]);
        self.b.switch_to_block(join);
        None
    }

    /// The length of the list in register `l`, as an `i64`.
    pub(super) fn list_len_inline(&mut self, hl: (&Layout, &Heap), l: Reg, slow: Block) -> Value {
        let frame = self.frame_addr(hl.0);
        let at = self.reg_in(hl.0, frame, l);
        let obj = self.list_object(hl, at, false, slow);
        self.b
            .ins()
            .load(I64, MemFlagsData::trusted(), obj, hl.1.list_len)
    }

    /// `list[idx]`: the bits of a scalar of kind `k` (`Some`), or (`None`) a copy of any value into
    /// register `d`, which must hold a plain scalar.
    pub(super) fn list_get_inline(
        &mut self,
        hl: (&Layout, &Heap),
        (l, idx, d): (Reg, Value, Reg),
        k: Option<Kind>,
        slow: Block,
    ) -> Option<Value> {
        let frame = self.frame_addr(hl.0);
        let at = self.reg_in(hl.0, frame, l);
        let obj = self.list_object(hl, at, false, slow);
        let elem = self.list_elem(hl, obj, idx, slow);
        match k {
            Some(k) => Some(self.scalar_at(hl.0, elem, k, slow)),
            None => {
                let to = self.reg_in(hl.0, frame, d);
                self.dup_into(hl, elem, to, slow);
                None
            }
        }
    }

    /// `list[idx] = value` for the scalar `(k, bits)` or the value in register `v` (moved), over
    /// an element that is a plain scalar, in a list that is free (guard and borrow).
    pub(super) fn list_set_inline(
        &mut self,
        hl: (&Layout, &Heap),
        (l, idx): (Reg, Value),
        value: Result<(Kind, Value), Reg>,
        slow: Block,
    ) {
        let frame = self.frame_addr(hl.0);
        let at = self.reg_in(hl.0, frame, l);
        let obj = self.list_object(hl, at, true, slow);
        let elem = self.list_elem(hl, obj, idx, slow);
        self.need_plain(hl.0, elem, slow);
        match value {
            Ok((k, bits)) => self.put_scalar(hl.0, elem, k, bits),
            Err(v) => {
                let from = self.reg_in(hl.0, frame, v);
                self.move_value(hl.0, from, elem);
            }
        }
    }

    /// `list.push(scalar)` when the list is free and has room: the free slot is written and the
    /// length goes up by one. A full list, or one that is held, is the helper's (the growth is
    /// `Vec`'s own code).
    pub(super) fn list_push_inline(
        &mut self,
        hl: (&Layout, &Heap),
        l: Reg,
        (k, bits): (Kind, Value),
        slow: Block,
    ) {
        let (lay, h) = hl;
        let flags = MemFlagsData::trusted();
        let frame = self.frame_addr(lay);
        let at = self.reg_in(lay, frame, l);
        let obj = self.list_object(hl, at, true, slow);
        let len = self.b.ins().load(I64, flags, obj, h.list_len);
        let cap = self.b.ins().load(I64, flags, obj, h.list_cap);
        let room = self.b.ins().icmp(IntCC::UnsignedLessThan, len, cap);
        self.need(room, slow);
        let buf = self.b.ins().load(I64, flags, obj, h.list_ptr);
        let off = self.b.ins().imul_imm_s(len, lay.size);
        let slot = self.b.ins().iadd(buf, off);
        self.put_scalar(lay, slot, k, bits);
        let more = self.b.ins().iadd_imm_s(len, 1);
        self.b.ins().store(flags, more, obj, h.list_len);
    }
}

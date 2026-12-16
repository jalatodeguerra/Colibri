//! Bytecode verification: register bounds and control-flow / unwind validity.

use std::cell::Cell;

use super::{BufKind, Chunk, Op, PAD, Reg, SyncKind};

impl Op {
    /// One past the highest register that the dispatch loop reads or writes without a bounds
    /// check for this instruction, or 0 when its arm uses checked accesses only. `exec` indexes
    /// the register file unchecked for the instructions that return a bound here, so this is
    /// the proof obligation behind `crate::unchecked`: [`Chunk::verify_registers`] refuses a chunk
    /// whose instruction names a register at or beyond `nregs`.
    ///
    /// Exhaustive on purpose: a new instruction must be classified, and one whose `exec` arm
    /// uses `rd!`, `wr!` or `put!` (or a macro built on them) must be given its registers here.
    pub(crate) fn unchecked_regs_end(&self) -> usize {
        // A macro of plain compares, not a closure over a slice with `iter().max()`: a debug
        // build of `exec` calls this for every instruction it runs (the check of `rd!` and
        // `wr!`), and at opt-level 0 the closure, the iterator and the conversions cost several
        // times what the instruction itself does.
        macro_rules! end {
            ($($r:expr),+) => {{
                let mut end = 0usize;
                $(
                    // Typed, so that only a register can be given (`as` would take anything).
                    let r: Reg = $r;
                    let e = r as usize + 1;
                    if e > end {
                        end = e;
                    }
                )+
                end
            }};
        }
        match *self {
            Op::LoadUnit { d }
            | Op::LoadBool { d, .. }
            | Op::LoadInt { d, .. }
            | Op::LoadK { d, .. }
            | Op::GetGlobal { d, .. } => end!(d),
            Op::Copy { d, s }
            | Op::Move { d, s }
            | Op::NewCell { l: d, s }
            | Op::CellGet { d, l: s }
            | Op::StoreLocal { l: d, s }
            | Op::CellSet { l: d, s }
            | Op::AddIK { d, a: s, .. }
            | Op::MulIK { d, a: s, .. }
            | Op::DivIK { d, a: s, .. }
            | Op::RemIK { d, a: s, .. }
            | Op::EqIK { d, a: s, .. }
            | Op::NeIK { d, a: s, .. }
            | Op::NegI { d, a: s }
            | Op::NegF { d, a: s }
            | Op::Not { d, a: s }
            | Op::Coerce { d, s, .. }
            | Op::GetField { d, s, .. }
            | Op::ObjGet { d, o: s, .. }
            | Op::ListLen { d, l: s }
            | Op::StrLen { d, s }
            | Op::StrStartsWithK { d, s, .. }
            | Op::ListPush { l: d, v: s }
            | Op::ListPushMove { l: d, v: s }
            | Op::Unpack { d, s, .. }
            | Op::UnpackMove { l: d, s, .. } => end!(d, s),
            Op::StrStartsWith { d, s, p } => end!(d, s, p),
            Op::Buf {
                kind: BufKind::BufLen,
                x,
                b,
                ..
            } => end!(x, b),
            Op::Buf { x, b, i, .. } => end!(x, b, i),
            Op::Sync {
                kind:
                    SyncKind::Load
                    | SyncKind::ParamLen
                    | SyncKind::SlotCollect
                    | SyncKind::SlotLatch
                    | SyncKind::SlotCurrent
                    | SyncKind::SlotSwapped,
                x,
                h,
                ..
            } => end!(x, h),
            Op::Sync {
                kind: SyncKind::CompareExchange | SyncKind::ParamSet,
                x,
                h,
                a,
            } => end!(x, h, a.saturating_add(1)),
            Op::Sync { x, h, a, .. } => end!(x, h, a),
            Op::Math { d, a, b, .. } => end!(d, a, b),
            Op::AddFieldF { d, l, b, .. }
            | Op::SubFieldF { d, l, b, .. }
            | Op::MulFieldF { d, l, b, .. }
            | Op::DivFieldF { d, l, b, .. } => end!(d, l, b),
            Op::FieldAddMulF { l, b, .. }
            | Op::FieldSubMulF { l, b, .. }
            | Op::FieldAddF { l, b, .. }
            | Op::FieldSubF { l, b, .. }
            | Op::FieldMulF { l, b, .. }
            | Op::FieldDivF { l, b, .. }
            | Op::FieldAddI { l, b, .. }
            | Op::FieldSubI { l, b, .. }
            | Op::FieldMulI { l, b, .. } => end!(l, b),
            // `ForMapNext` and `ForSetNext` run in `op_for_next` with checked accesses; `ForIterNext`
            // reads the iterator's register in the dispatch loop, to find out whether it is a
            // channel's.
            Op::ForIterNext { a, .. } => end!(a),
            Op::ForListNext { d, a } => end!(d, a.saturating_add(1)),
            Op::ForListNextVar { d, a } => end!(d, a.saturating_add(2)),
            Op::ForListNextLend { d, a } => end!(d, a.saturating_add(3)),
            Op::ForWriteBackLend { l, a } => end!(l, a.saturating_add(3)),
            Op::SetField { l, s, .. } => end!(l, s),
            Op::Drop { r }
            | Op::DropInert { r }
            | Op::DropCheck { r }
            | Op::UnwrapCell { r }
            | Op::JmpIf { r, .. }
            | Op::JmpIfNot { r, .. }
            | Op::TestVariant { r, .. }
            | Op::TestInt { r, .. }
            | Op::Return { s: r }
            | Op::ReturnCopy { s: r }
            | Op::IterIsUser { a: r } => end!(r),
            Op::DropN { r, n } => r as usize + n as usize,
            Op::AddI { d, a, b }
            | Op::SubI { d, a, b }
            | Op::MulI { d, a, b }
            | Op::DivI { d, a, b }
            | Op::RemI { d, a, b }
            | Op::LtI { d, a, b }
            | Op::LeI { d, a, b }
            | Op::EqI { d, a, b }
            | Op::NeI { d, a, b }
            | Op::AddF { d, a, b }
            | Op::SubF { d, a, b }
            | Op::MulF { d, a, b }
            | Op::DivF { d, a, b }
            | Op::LtF { d, a, b }
            | Op::LeF { d, a, b }
            | Op::EqF { d, a, b }
            | Op::NeF { d, a, b } => end!(d, a, b),
            Op::JmpNotLtI { a, b, .. }
            | Op::JmpNotLeI { a, b, .. }
            | Op::JmpNotEqI { a, b, .. }
            | Op::JmpNotNeI { a, b, .. }
            | Op::ForRangeNext { i: a, end: b, .. }
            | Op::ForRangeNextIncl { i: a, end: b, .. } => end!(a, b),
            Op::JmpNotLtIK { a, .. }
            | Op::JmpNotLeIK { a, .. }
            | Op::JmpNotGtIK { a, .. }
            | Op::JmpNotGeIK { a, .. }
            | Op::JmpNotEqIK { a, .. }
            | Op::JmpNotNeIK { a, .. } => end!(a),
            Op::CheckGlobal { .. }
            | Op::GetGlobalChecked { .. }
            | Op::SetGlobal { .. }
            | Op::InitGlobal { .. }
            | Op::CallInit { .. }
            | Op::Binary { .. }
            | Op::Site { .. }
            | Op::Unary { .. }
            | Op::Jmp { .. }
            | Op::Loop { .. }
            | Op::Step { .. }
            | Op::Mark
            | Op::Breakpoint { .. }
            | Op::Call { .. }
            | Op::CallHidden { .. }
            | Op::CallValueIn { .. }
            | Op::CallHost { .. }
            | Op::CallValue { .. }
            | Op::CallBound { .. }
            | Op::CallDyn { .. }
            | Op::CallIfaceInout { .. }
            | Op::Rewrap { .. }
            | Op::CallOperator { .. }
            | Op::MakeClosure { .. }
            | Op::ReturnUnit
            | Op::Count { .. }
            | Op::Print { .. }
            | Op::Show { .. }
            | Op::Format { .. }
            | Op::StrConcat { .. }
            | Op::Intrinsic { .. }
            | Op::Builtin { .. }
            | Op::NewStruct { .. }
            | Op::NewObject { .. }
            | Op::NewVariant { .. }
            | Op::NewSomeObj { .. }
            | Op::NewTuple { .. }
            | Op::NewList { .. }
            | Op::NewMap { .. }
            | Op::MapInsert { .. }
            | Op::NewRange { .. }
            | Op::GetPath { .. }
            | Op::ToWeak { .. }
            | Op::FromWeak { .. }
            | Op::PlaceGet { .. }
            | Op::PlaceTake { .. }
            | Op::PlaceSet { .. }
            | Op::PlaceHold { .. }
            | Op::Unhold
            | Op::ListGetAt { .. }
            | Op::ListSetAt { .. }
            | Op::MapGetAt { .. }
            | Op::MapSetAt { .. }
            | Op::SetPath { .. }
            | Op::CanonKey { .. }
            | Op::HoldIter { .. }
            | Op::HoldListPlace { .. }
            | Op::HoldListLend { .. }
            | Op::ForMapNext { .. }
            | Op::ForSetNext { .. }
            | Op::ForWriteBack { .. }
            | Op::TestLit { .. }
            | Op::TestRange { .. }
            | Op::TestConst { .. }
            | Op::SkipIfDead { .. }
            | Op::CheckHooks
            | Op::FoldHooks
            | Op::Resume
            | Op::IterNextCall { .. }
            | Op::IterNextEnd { .. }
            | Op::Unsupported { .. }
            | Op::Trap
            | Op::SuspendReady
            | Op::Go { .. }
            | Op::Pause { .. }
            | Op::Join { .. }
            | Op::Chan { .. } => 0,
        }
    }
}

impl Chunk {
    /// Whether every register that `exec` accesses without a bounds check is inside the
    /// frame's window (see [`Op::unchecked_regs_end`]). The compiler runs it on every chunk.
    pub(crate) fn verify_registers(&self) -> Result<(), String> {
        for (pc, op) in self.code.iter().map(Cell::get).enumerate() {
            if op.unchecked_regs_end() > usize::from(self.nregs) {
                return Err(format!(
                    "`{}` uses a register beyond its {} at instruction {pc}",
                    self.body.name, self.nregs
                ));
            }
            if let Op::DivIK { i, .. } | Op::RemIK { i, .. } = op
                && (i == 0 || i == -1)
            {
                return Err(format!(
                    "`{}` divides by {i} in an immediate division at instruction {pc}",
                    self.body.name
                ));
            }
        }
        Ok(())
    }

    /// Whether the dispatch loop may run this code with an unchecked fetch; if so `verified_len`
    /// says so. The compiler runs it last, after every pass that changes the code.
    /// What it establishes, with [`Op::Trap`] padding and the `skip!`s of `exec` (at most
    /// [`MAX_SKIP`](super::MAX_SKIP) each):
    ///
    /// 1. the last [`PAD`] instructions are traps, after at least one real one;
    /// 2. every jump (see [`Op::jump_offset`]) lands in `0..=real`, where `real` is the
    ///    number of real instructions (the first trap included: it only raises an error);
    /// 3. every landing pad is a real instruction, every unwind range lies in the real code, and
    ///    so does every statement of the debugger's table.
    ///
    /// Not checked here: patches. The debugger puts a `Breakpoint` in only after the chunk is
    /// compiled, and `Chunk::add_breakpoint` refuses (in release too) anything but a `Step` or
    /// a `Mark`, neither of which jumps or skips. The frame's `pc` itself is checked when a
    /// chunk is entered (`Running::new`).
    pub(crate) fn verify_control(&mut self) -> Result<(), String> {
        self.verified_len = 0;
        let name = &self.body.name;
        let len = self.code.len();
        if len <= PAD
            || self.code[len - PAD..]
                .iter()
                .any(|c| !matches!(c.get(), Op::Trap))
        {
            return Err(format!("`{name}` does not end in {PAD} traps"));
        }
        let real = len - PAD;
        for (pc, op) in self.code.iter().map(Cell::get).enumerate() {
            if let Some(off) = op.jump_offset() {
                let target = pc as i64 + 1 + off;
                if !(0..=real as i64).contains(&target) {
                    return Err(format!(
                        "`{name}` jumps from {pc} to {target}, outside its {real} instructions"
                    ));
                }
            }
        }
        for e in self.unwind.iter() {
            if e.start > e.end || e.end as usize > real || e.pad as usize >= real {
                return Err(format!(
                    "`{name}` has a landing pad [{}, {}) -> {} outside its {real} instructions",
                    e.start, e.end, e.pad
                ));
            }
        }
        if let Some(info) = &self.debug
            && info.stmts.iter().any(|(pc, _)| *pc as usize >= real)
        {
            return Err(format!("`{name}` has a statement outside its code"));
        }
        self.verified_len = u32::try_from(len)
            .map_err(|_| format!("`{}` has too many instructions", self.body.name))?;
        Ok(())
    }
}

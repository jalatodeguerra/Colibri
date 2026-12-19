//! Bytecode disassembler.

use std::cell::Cell;
use std::fmt::Write;

use colibri_core::value::Value;

use super::{BufKind, Chunk, Op, Reg, Site, SyncKind};

impl Chunk {
    /// The instructions, one per line (`pc  op`), for tests and debugging.
    pub fn disassemble(&self) -> String {
        let mut out = String::new();
        for (pc, op) in self.real_code().iter().map(Cell::get).enumerate() {
            let _ = writeln!(out, "{pc:04}  {}", self.describe(pc, &op));
        }
        for e in self.unwind.iter() {
            let _ = writeln!(out, "unwind [{:04}, {:04}) -> {:04}", e.start, e.end, e.pad);
        }
        out
    }

    fn describe(&self, pc: usize, op: &Op) -> String {
        let target = |off: i64| pc as i64 + 1 + off;
        // A resolved back edge lands after the `Step` it charges; show that `Step` as its target.
        let logical = |off: i64, steps: u8| target(off) - i64::from(steps > 1);
        match *op {
            Op::LoadUnit { d } => format!("LoadUnit r{d}"),
            Op::LoadBool { d, b } => format!("LoadBool r{d} {b}"),
            Op::LoadInt { d, i } => format!("LoadInt r{d} {i}"),
            Op::LoadK { d, k } => format!("LoadK r{d} k{k} ({})", self.const_text(k)),
            Op::Copy { d, s } => format!("Copy r{d} r{s}"),
            Op::Move { d, s } => format!("Move r{d} r{s}"),
            Op::Drop { r } => format!("Drop r{r}"),
            Op::DropN { r, n } => format!("DropN r{r} n={n}"),
            Op::Count { r, n, kind } => format!("Count r{r} n={n} {kind:?}"),
            Op::DropInert { r } => format!("DropInert r{r}"),
            Op::StoreLocal { l, s } => format!("StoreLocal r{l} r{s}"),
            Op::NewCell { l, s } => format!("NewCell r{l} r{s}"),
            Op::CellGet { d, l } => format!("CellGet r{d} r{l}"),
            Op::CellSet { l, s } => format!("CellSet r{l} r{s}"),
            Op::UnwrapCell { r } => format!("UnwrapCell r{r}"),
            Op::GetGlobal { d, g } => format!("GetGlobal r{d} g{g}"),
            Op::GetGlobalChecked { d, g } => format!("GetGlobalChecked r{d} g{g}"),
            Op::CheckGlobal { g } => format!("CheckGlobal g{g}"),
            Op::SetGlobal { g, s } => format!("SetGlobal g{g} r{s}"),
            Op::InitGlobal { g, s } => format!("InitGlobal g{g} r{s}"),
            Op::CallInit { d, base, g } => format!("CallInit r{d} base=r{base} g{g}"),
            Op::AddI { d, a, b } => format!("AddI r{d} r{a} r{b}"),
            Op::SubI { d, a, b } => format!("SubI r{d} r{a} r{b}"),
            Op::MulI { d, a, b } => format!("MulI r{d} r{a} r{b}"),
            Op::DivI { d, a, b } => format!("DivI r{d} r{a} r{b}"),
            Op::RemI { d, a, b } => format!("RemI r{d} r{a} r{b}"),
            Op::AddIK { d, a, i } => format!("AddIK r{d} r{a} {i}"),
            Op::MulIK { d, a, i } => format!("MulIK r{d} r{a} {i}"),
            Op::DivIK { d, a, i } => format!("DivIK r{d} r{a} {i}"),
            Op::RemIK { d, a, i } => format!("RemIK r{d} r{a} {i}"),
            Op::EqIK { d, a, i } => format!("EqIK r{d} r{a} {i}"),
            Op::NeIK { d, a, i } => format!("NeIK r{d} r{a} {i}"),
            Op::NegI { d, a } => format!("NegI r{d} r{a}"),
            Op::LtI { d, a, b } => format!("LtI r{d} r{a} r{b}"),
            Op::LeI { d, a, b } => format!("LeI r{d} r{a} r{b}"),
            Op::EqI { d, a, b } => format!("EqI r{d} r{a} r{b}"),
            Op::NeI { d, a, b } => format!("NeI r{d} r{a} r{b}"),
            Op::AddF { d, a, b } => format!("AddF r{d} r{a} r{b}"),
            Op::SubF { d, a, b } => format!("SubF r{d} r{a} r{b}"),
            Op::MulF { d, a, b } => format!("MulF r{d} r{a} r{b}"),
            Op::DivF { d, a, b } => format!("DivF r{d} r{a} r{b}"),
            Op::NegF { d, a } => format!("NegF r{d} r{a}"),
            Op::LtF { d, a, b } => format!("LtF r{d} r{a} r{b}"),
            Op::LeF { d, a, b } => format!("LeF r{d} r{a} r{b}"),
            Op::EqF { d, a, b } => format!("EqF r{d} r{a} r{b}"),
            Op::NeF { d, a, b } => format!("NeF r{d} r{a} r{b}"),
            Op::Not { d, a } => format!("Not r{d} r{a}"),
            Op::Binary { d, a, b } => format!("Binary r{d} r{a} r{b}"),
            Op::Site { site } => format!("  site {}", self.site_text(site)),
            Op::Unary { d, a, site } => format!("Unary r{d} r{a} {}", self.site_text(site)),
            Op::Jmp { off } => format!("Jmp -> {:04}", target(off.into())),
            Op::JmpIf { r, off } => format!("JmpIf r{r} -> {:04}", target(off.into())),
            Op::JmpIfNot { r, off } => format!("JmpIfNot r{r} -> {:04}", target(off.into())),
            Op::Loop { off, steps } => format!("Loop -> {:04}", logical(off.into(), steps)),
            Op::Step { n } => format!("Step {n}"),
            Op::Mark => "Mark".to_string(),
            Op::Breakpoint { id } => format!("Breakpoint #{id}"),
            Op::JmpNotLtI { a, b, off } => {
                format!("JmpNotLtI r{a} r{b} -> {:04}", target(off.into()))
            }
            Op::JmpNotLeI { a, b, off } => {
                format!("JmpNotLeI r{a} r{b} -> {:04}", target(off.into()))
            }
            Op::JmpNotEqI { a, b, off } => {
                format!("JmpNotEqI r{a} r{b} -> {:04}", target(off.into()))
            }
            Op::JmpNotNeI { a, b, off } => {
                format!("JmpNotNeI r{a} r{b} -> {:04}", target(off.into()))
            }
            Op::JmpNotLtIK { a, k, off } => {
                format!("JmpNotLtIK r{a} {k} -> {:04}", target(off.into()))
            }
            Op::JmpNotLeIK { a, k, off } => {
                format!("JmpNotLeIK r{a} {k} -> {:04}", target(off.into()))
            }
            Op::JmpNotGtIK { a, k, off } => {
                format!("JmpNotGtIK r{a} {k} -> {:04}", target(off.into()))
            }
            Op::JmpNotGeIK { a, k, off } => {
                format!("JmpNotGeIK r{a} {k} -> {:04}", target(off.into()))
            }
            Op::JmpNotEqIK { a, k, off } => {
                format!("JmpNotEqIK r{a} {k} -> {:04}", target(off.into()))
            }
            Op::JmpNotNeIK { a, k, off } => {
                format!("JmpNotNeIK r{a} {k} -> {:04}", target(off.into()))
            }
            Op::ForRangeNext { i, end, off, steps } => {
                format!(
                    "ForRangeNext r{i} r{end} -> {:04}",
                    logical(off.into(), steps)
                )
            }
            Op::ForRangeNextIncl { i, end, off, steps } => {
                format!(
                    "ForRangeNextIncl r{i} r{end} -> {:04}",
                    logical(off.into(), steps)
                )
            }
            Op::Call { d, base, site } => {
                format!("Call r{d} base=r{base} {}", self.site_text(site))
            }
            Op::CallHidden { d, base, site } => {
                format!("CallHidden r{d} base=r{base} {}", self.site_text(site))
            }
            Op::CallHost { d, base, site } => {
                format!("CallHost r{d} base=r{base} {}", self.site_text(site))
            }
            Op::CallValue { d, base } => format!("CallValue r{d} base=r{base}"),
            Op::CallValueIn { d, f, base } => format!("CallValueIn r{d} f=r{f} base=r{base}"),
            Op::CallBound { d, base, site } => {
                format!("CallBound r{d} base=r{base} {}", self.site_text(site))
            }
            Op::CallDyn { d, base, site } => {
                format!("CallDyn r{d} base=r{base} {}", self.site_text(site))
            }
            Op::CallIfaceInout { d, base, site } => {
                format!("CallIfaceInout r{d} base=r{base} {}", self.site_text(site))
            }
            Op::Rewrap { shell, recv } => format!("Rewrap r{shell} r{recv}"),
            Op::CallOperator { d, base, site } => {
                format!("CallOperator r{d} base=r{base} {}", self.site_text(site))
            }
            Op::MakeClosure { d, site } => format!("MakeClosure r{d} {}", self.site_text(site)),
            Op::IterIsUser { a } => format!("IterIsUser r{a}"),
            Op::IterNextCall { a, w } => format!("IterNextCall r{a} w=r{w}"),
            Op::IterNextEnd { d, a, w } => format!("IterNextEnd r{d} r{a} w=r{w}"),
            Op::Return { s } => format!("Return r{s}"),
            Op::ReturnCopy { s } => format!("ReturnCopy r{s}"),
            Op::ReturnUnit => "ReturnUnit".to_string(),
            Op::Print { r } => format!("Print r{r}"),
            Op::Show { d, r } => format!("Show r{d} r{r}"),
            Op::Format { d, r, site } => format!("Format r{d} r{r} {}", self.site_text(site)),
            Op::StrConcat { d, base, n } => format!("StrConcat r{d} base=r{base} n={n}"),
            Op::Intrinsic { d, base, site } => {
                format!("Intrinsic r{d} base=r{base} {}", self.site_text(site))
            }
            Op::Builtin { d, base, site } => {
                format!("Builtin r{d} base=r{base} {}", self.site_text(site))
            }
            Op::ListPush { l, v } => format!("ListPush r{l} r{v}"),
            Op::ListPushMove { l, v } => format!("ListPushMove r{l} r{v}"),
            Op::ListLen { d, l } => format!("ListLen r{d} r{l}"),
            Op::StrLen { d, s } => format!("StrLen r{d} r{s}"),
            Op::StrStartsWith { d, s, p } => format!("StrStartsWith r{d} r{s} r{p}"),
            Op::StrStartsWithK { d, s, k } => {
                format!(
                    "StrStartsWithK r{d} r{s} k{k} ({})",
                    self.const_text(u32::from(k))
                )
            }
            Op::Coerce { d, s, site } => format!("Coerce r{d} r{s} {}", self.site_text(site)),
            Op::NewStruct { d, site } => format!("NewStruct r{d} {}", self.site_text(site)),
            Op::NewObject { d, site } => format!("NewObject r{d} {}", self.site_text(site)),
            Op::NewVariant { d, site } => format!("NewVariant r{d} {}", self.site_text(site)),
            Op::NewSomeObj { d, site } => format!("NewSomeObj r{d} {}", self.site_text(site)),
            Op::NewTuple { d, site } => format!("NewTuple r{d} {}", self.site_text(site)),
            Op::NewList { d, site } => format!("NewList r{d} {}", self.site_text(site)),
            Op::NewMap { d } => format!("NewMap r{d}"),
            Op::MapInsert { m, k, v } => format!("MapInsert r{m} r{k} r{v}"),
            Op::NewRange { d, a, b, incl } => format!("NewRange r{d} r{a} r{b} incl={incl}"),
            Op::GetPath { d, s, site } => format!("GetPath r{d} r{s} {}", self.site_text(site)),
            Op::ObjGet { d, o, idx } => format!("ObjGet r{d} r{o} .{idx}"),
            Op::ToWeak { d, s } => format!("ToWeak r{d} r{s}"),
            Op::FromWeak { d, s } => format!("FromWeak r{d} r{s}"),
            Op::ListGetAt { d, l, i } => format!("ListGetAt r{d} r{l}[r{i}]"),
            Op::ListSetAt { l, i, v } => format!("ListSetAt r{l}[r{i}] r{v}"),
            Op::Buf { kind, x, b, i } => match kind {
                BufKind::BufGet | BufKind::BufGetW => format!("{kind:?} r{x} r{b}[r{i}]"),
                BufKind::BufSet | BufKind::BufSetN => format!("{kind:?} r{b}[r{i}] r{x}"),
                BufKind::BufLen => format!("BufLen r{x} r{b}"),
            },
            Op::Sync { kind, x, h, a } => match kind {
                SyncKind::Load
                | SyncKind::ParamLen
                | SyncKind::SlotCollect
                | SyncKind::SlotLatch
                | SyncKind::SlotCurrent
                | SyncKind::SlotSwapped => format!("{kind:?} r{x} r{h}"),
                SyncKind::Store | SyncKind::SlotPublish => format!("{kind:?} r{h} r{a}"),
                SyncKind::ParamSet => format!("ParamSet r{h} r{a} r{}", a + 1),
                SyncKind::CompareExchange => format!("CompareExchange r{x} r{h} r{a} r{}", a + 1),
                SyncKind::Swap
                | SyncKind::FetchAdd
                | SyncKind::ParamGet
                | SyncKind::RingPush
                | SyncKind::RingPopInto
                | SyncKind::RingPopOr => {
                    format!("{kind:?} r{x} r{h} r{a}")
                }
            },
            Op::Math { f, d, a, b } => {
                if f.arity() == 2 {
                    format!("Math.{} r{d} r{a} r{b}", f.name())
                } else {
                    format!("Math.{} r{d} r{a}", f.name())
                }
            }
            Op::MapGetAt { d, m, k } => format!("MapGetAt r{d} r{m}[r{k}]"),
            Op::MapSetAt { m, k, v } => format!("MapSetAt r{m}[r{k}] r{v}"),
            Op::PlaceGet { d, a, b } => format!("PlaceGet r{d} r{a} r{b}"),
            Op::PlaceTake { d, a, b } => format!("PlaceTake r{d} r{a} r{b}"),
            Op::PlaceSet { a, b, v } => format!("PlaceSet r{a} r{b} r{v}"),
            Op::PlaceHold { a } => format!("PlaceHold r{a}"),
            Op::Unhold => "Unhold".to_string(),
            Op::GetField { d, s, idx } => format!("GetField r{d} r{s} .{idx}"),
            Op::SetField { l, s, idx } => format!("SetField r{l} r{s} .{idx}"),
            Op::FieldAddF { idx, l, b } => format!("FieldAddF r{l}.{idx} r{b}"),
            Op::FieldSubF { idx, l, b } => format!("FieldSubF r{l}.{idx} r{b}"),
            Op::FieldMulF { idx, l, b } => format!("FieldMulF r{l}.{idx} r{b}"),
            Op::FieldDivF { idx, l, b } => format!("FieldDivF r{l}.{idx} r{b}"),
            Op::FieldAddI { idx, l, b } => format!("FieldAddI r{l}.{idx} r{b}"),
            Op::FieldSubI { idx, l, b } => format!("FieldSubI r{l}.{idx} r{b}"),
            Op::FieldMulI { idx, l, b } => format!("FieldMulI r{l}.{idx} r{b}"),
            Op::AddFieldF { idx, d, l, b } => format!("AddFieldF r{d} r{l}.{idx} r{b}"),
            Op::SubFieldF { idx, d, l, b } => format!("SubFieldF r{d} r{l}.{idx} r{b}"),
            Op::MulFieldF { idx, d, l, b } => format!("MulFieldF r{d} r{l}.{idx} r{b}"),
            Op::DivFieldF { idx, d, l, b } => format!("DivFieldF r{d} r{l}.{idx} r{b}"),
            Op::FieldAddMulF { dst, src, l, b } => {
                format!("FieldAddMulF r{l}.{dst} r{l}.{src} r{b}")
            }
            Op::FieldSubMulF { dst, src, l, b } => {
                format!("FieldSubMulF r{l}.{dst} r{l}.{src} r{b}")
            }
            Op::SetPath { l, s, site } => format!("SetPath r{l} r{s} {}", self.site_text(site)),
            Op::CanonKey { d, m, k } => format!("CanonKey r{d} map=r{m} r{k}"),
            Op::HoldIter { r } => format!("HoldIter r{r}"),
            Op::HoldListPlace { r, site } => {
                format!("HoldListPlace r{r} {}", self.site_text(site))
            }
            Op::HoldListLend { r, site } => {
                format!("HoldListLend r{r} {}", self.site_text(site))
            }
            Op::ForListNext { d, a } => format!("ForListNext r{d} src=r{a}"),
            Op::ForListNextVar { d, a } => format!("ForListNextVar r{d} src=r{a}"),
            Op::ForListNextLend { d, a } => format!("ForListNextLend r{d} src=r{a}"),
            Op::ForMapNext { d, a } => format!("ForMapNext r{d} src=r{a}"),
            Op::ForSetNext { d, a } => format!("ForSetNext r{d} src=r{a}"),
            Op::ForIterNext { d, a } => format!("ForIterNext r{d} src=r{a}"),
            Op::ForWriteBack { l, a } => format!("ForWriteBack r{l} src=r{a}"),
            Op::ForWriteBackLend { l, a } => format!("ForWriteBackLend r{l} src=r{a}"),
            Op::TestVariant { r, v } => format!("TestVariant r{r} .{v}"),
            Op::TestInt { r, k } => format!("TestInt r{r} {k}"),
            Op::TestLit { r, site } => format!("TestLit r{r} {}", self.site_text(site)),
            Op::TestRange { r, site } => format!("TestRange r{r} {}", self.site_text(site)),
            Op::TestConst { r, g } => format!("TestConst r{r} g{g}"),
            Op::Unpack { d, s, i } => format!("Unpack r{d} r{s} .{i}"),
            Op::UnpackMove { l, s, i } => format!("UnpackMove r{l} r{s} .{i}"),
            Op::SkipIfDead { off } => format!("SkipIfDead -> {:04}", target(off.into())),
            Op::CheckHooks => "CheckHooks".to_string(),
            Op::DropCheck { r } => format!("DropCheck r{r}"),
            Op::FoldHooks => "FoldHooks".to_string(),
            Op::Resume => "Resume".to_string(),
            Op::Trap => "Trap".to_string(),
            Op::Unsupported { site } => format!("Unsupported {}", self.site_text(site)),
            Op::SuspendReady => "SuspendReady".to_string(),
            Op::Go { d, base, site } => format!("Go r{d} base=r{base} {}", self.site_text(site)),
            Op::Pause { a, kind } => format!("Pause r{a} {kind:?}"),
            Op::Join { d, a, kind } => format!("Join r{d} r{a} {kind:?}"),
            Op::Chan { d, base, kind } => format!("Chan r{d} base=r{base} {kind:?}"),
        }
    }

    fn const_text(&self, k: u32) -> String {
        match self.consts.get(k as usize) {
            Some(Value::Str(s)) => format!("{s:?}"),
            Some(Value::Float(x)) => format!("{x}"),
            Some(Value::Int(i)) => format!("{i}"),
            Some(Value::U64(u)) => format!("{u}u64"),
            Some(Value::Char(c)) => format!("{c:?}"),
            Some(Value::F32(x)) => format!("{x}f32"),
            Some(other) => format!("{other:?}"),
            None => "?".to_string(),
        }
    }

    fn site_text(&self, site: u16) -> String {
        match self.sites.get(site as usize) {
            Some(Site::Binary(op)) => format!("{op:?}"),
            Some(Site::Unary(op)) => format!("{op:?}"),
            Some(Site::Call(f)) => format!("fn#{}", f.0),
            Some(Site::Hidden { f, work }) => match work {
                Some(b) => format!("fn#{} work({b:?})", f.0),
                None => format!("fn#{}", f.0),
            },
            Some(Site::Host(id, argc, _)) => format!("host#{}/{argc}", id.0),
            Some(Site::Format(spec)) => format!("{spec:?}"),
            Some(Site::Intrinsic { which, argc }) => format!("{which:?}/{argc}"),
            Some(Site::F32ToFloat) => "F32ToFloat".to_string(),
            Some(Site::Coerce(c)) => format!("{c:?}"),
            Some(Site::Closure { f, captures }) => format!("fn#{} {captures:?}", f.0),
            Some(Site::Iface(i)) => format!("iface#{}.{}", i.iface.0, i.method),
            Some(Site::Operator(op)) => format!("operator iface#{}", op.iface.0),
            Some(Site::Struct(ty, regs)) => format!("struct#{} {}", ty.0, regs_text(regs)),
            Some(Site::Object(ty, regs)) => format!("class#{} {}", ty.0, regs_text(regs)),
            Some(Site::Variant(ty, v, regs)) => {
                format!("enum#{}.{v} {}", ty.0, regs_text(regs))
            }
            Some(Site::Regs(regs)) => regs_text(regs),
            Some(Site::Take(inner, at)) => {
                let mut text = String::new();
                if let Site::Object(ty, regs) = &**inner {
                    text = format!("class#{} {}", ty.0, regs_text(regs));
                }
                format!("{text} take #{at}")
            }
            Some(Site::Path(path)) => format!("{path:?}"),
            Some(Site::Place(p)) => format!(
                "{:?}{:?}{}",
                p.anchor,
                p.path,
                if p.guarded { "" } else { " unguarded" }
            ),
            Some(Site::Name(n)) => format!("{n:?}"),
            Some(Site::Lit(l)) => format!("{l:?}"),
            Some(Site::Range {
                lo, hi, inclusive, ..
            }) => {
                format!("{lo:?}{}{hi:?}", if *inclusive { "..=" } else { ".." })
            }
            Some(Site::Unsupported(what)) => what.clone(),
            Some(Site::Go(g)) => format!(
                "{:?}{}/{}",
                g.callee,
                if g.grouped { " in group" } else { "" },
                g.argc
            ),
            None => "?".to_string(),
        }
    }
}

fn regs_text(regs: &[Reg]) -> String {
    let list: Vec<String> = regs.iter().map(|r| format!("r{r}")).collect();
    format!("[{}]", list.join(" "))
}

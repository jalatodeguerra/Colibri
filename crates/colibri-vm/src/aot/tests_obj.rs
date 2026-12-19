//! Object emission and the zero-undefined-symbol gate (row 11).
//!
//! * `gate_every_target` is called by every `Harness::build`: each program the differential tests
//!   compile is emitted for every target and passes the gate, so that the corpus of the gate is
//!   the corpus of the compiler's tests (the rows of the allocation table that the compiler
//!   covers, the buffer and vector shapes, the math and the shims).
//! * The shapes of the DSP benchmarks and the structure of each target's object.
//! * The negative controls: objects built by hand that the gate must refuse.
//! * Linux end to end: emit, link with the system linker, `dlopen`, find the entries through the
//!   record, run them against the interpreter and the in-process module.

use std::collections::BTreeSet;

use cranelift_codegen::ir::types::{F64, I64};
use cranelift_codegen::ir::{
    AbiParam, InstBuilder, MemFlagsData, Signature, StackSlotData, StackSlotKind, UserFuncName,
};
use cranelift_codegen::settings::{self, Configurable};
use cranelift_frontend::{FunctionBuilder, FunctionBuilderContext};
use cranelift_module::{DataDescription, FuncId, Linkage, Module};
use cranelift_object::{ObjectBuilder, ObjectModule};
use object::{Object, ObjectSection, ObjectSymbol};

use colibri_check::hir::{FnId, Program};
use colibri_core::layout::Layout;
use colibri_rt_abi::object::{EXPORTED_SYMBOLS, ObjectView, SYM_LAYOUT_HASH, SYM_OBJECT};
use colibri_syntax::SourceMap;

use super::gate::{GateError, Policy, Violation, check_object, check_object_with};
use super::tests::{Harness, line_in};
use super::{EntrySpec, Error, Exports, ObjectSpec, Options, Target, contract_layout, emit_object};

/// The pack the objects of the tests claim to be made from (the hash is computed from it).
pub(super) const PACK: &[u8] = b"the pack of the object tests";

/// Emits `roots` as an object for every target and requires that the gate passes (it is part of
/// `emit_object`), with the options the program was compiled with. Gives the number of objects.
pub(super) fn gate_every_target(
    program: &Program,
    sources: &SourceMap,
    roots: &[FnId],
    options: &Options,
) -> usize {
    let entries: Vec<EntrySpec> = roots
        .iter()
        .enumerate()
        .map(|(i, r)| EntrySpec {
            key: i as u64,
            role: 1,
            root: *r,
        })
        .collect();
    for target in Target::ALL {
        let mut spec = ObjectSpec::new(target, PACK, &entries);
        // The frames of another target are not the in-process module's: a test that sets the limit
        // to the module's own bound (`a_bound_over_the_limit...`) is about that bound.
        spec.options = Options {
            stack_limit: u64::MAX,
            ..options.clone()
        };
        if let Err(e) = emit_object(program, &spec, &|s| line_in(sources, s)) {
            panic!("the object for {}: {e}", target.triple());
        }
    }
    Target::ALL.len()
}

pub(super) fn emit(
    h: &Harness,
    target: Target,
    roots: &[&str],
    exports: Exports,
) -> super::Emitted {
    emit_with_pack(h, target, roots, exports, PACK)
}

/// [`emit`] with the program hash of `PACK`, the default options and this build's version: what
/// a runner that loaded `PACK` accepts.
#[cfg(all(
    target_os = "linux",
    any(target_arch = "x86_64", target_arch = "aarch64")
))]
pub(super) fn emit_for_pack(
    h: &Harness,
    target: Target,
    roots: &[&str],
    exports: Exports,
) -> super::Emitted {
    emit(h, target, roots, exports)
}

fn emit_with_pack(
    h: &Harness,
    target: Target,
    roots: &[&str],
    exports: Exports,
    pack: &[u8],
) -> super::Emitted {
    emit_with_options(h, target, roots, exports, pack, Options::default())
}

/// [`emit_with_pack`] with the options of the compiler.
pub(super) fn emit_with_options(
    h: &Harness,
    target: Target,
    roots: &[&str],
    exports: Exports,
    pack: &[u8],
    options: Options,
) -> super::Emitted {
    let entries: Vec<EntrySpec> = roots
        .iter()
        .enumerate()
        .map(|(i, n)| EntrySpec {
            key: 0x1000 + i as u64,
            role: 1 + i as u32,
            root: h.fn_id(n),
        })
        .collect();
    let mut spec = ObjectSpec::new(target, pack, &entries);
    spec.exports = exports;
    spec.options = options;
    emit_object(&h.program, &spec, &|s| line_in(&h.sources, s))
        .unwrap_or_else(|e| panic!("{}: {e}", target.triple()))
}

#[test]
fn every_program_the_differential_tests_compile_is_gated_for_every_target() {
    let h = Harness::new("fn one() -> int { return 1 }", &["one"]);
    assert_eq!(h.gated, Target::ALL.len());
}

// ---- the DSP shapes and the buffer loops ----

/// The four shapes of `benchmarks/dsp/shapes.colibri` with their state passed in (a compiled
/// function has no module globals yet, the const table is row 9): the state hoisted into locals,
/// read and written through fields, a per-sample method call, and the call chain.
const DSP: &str = r#"
class Biquad {
    b0: float = 0.2
    b1: float = 0.4
    b2: float = 0.2
    a1: float = -0.5
    a2: float = 0.1
    z1: float = 0.0
    z2: float = 0.0
}
impl Biquad {
    fn tick(self, x: float) -> float {
        let y = self.b0 * x + self.z1
        self.z1 = self.b1 * x - self.a1 * y + self.z2
        self.z2 = self.b2 * x - self.a2 * y
        return y
    }
}
class Osc { phase: float = 0.0, inc: float = 0.01 }
impl Osc {
    fn next(self) -> float {
        self.phase += self.inc
        if self.phase >= 1.0 { self.phase -= 1.0 }
        return self.phase * 2.0 - 1.0
    }
}
class Voice { osc: Osc, f: Biquad, gain: float = 0.5 }
impl Voice {
    fn render(self, x: float) -> float {
        let s = self.osc.next()
        return self.f.tick(x + s) * self.gain
    }
}
fn bq_locals(f: Biquad, buf: List[float]) {
    let b0 = f.b0
    let b1 = f.b1
    let b2 = f.b2
    let a1 = f.a1
    let a2 = f.a2
    let mut z1 = f.z1
    let mut z2 = f.z2
    for i in 0..buf.len() {
        let x = buf[i]
        let y = b0 * x + z1
        z1 = b1 * x - a1 * y + z2
        z2 = b2 * x - a2 * y
        buf[i] = y
    }
    f.z1 = z1
    f.z2 = z2
}
fn bq_fields(f: Biquad, buf: List[float]) {
    for i in 0..buf.len() {
        let x = buf[i]
        let y = f.b0 * x + f.z1
        f.z1 = f.b1 * x - f.a1 * y + f.z2
        f.z2 = f.b2 * x - f.a2 * y
        buf[i] = y
    }
}
fn bq_tick(f: Biquad, buf: List[float]) {
    for i in 0..buf.len() { buf[i] = f.tick(buf[i]) }
}
fn process(v: Voice, buf: List[float]) {
    for i in 0..buf.len() { buf[i] = v.render(buf[i]) }
}
"#;

/// The vector loops (`SliceMut[f32]` and `Buffer[float]`, with the vectorizer) and the float
/// methods whose instruction needs SSE4.1 on x86-64 (`floor`, `ceil`, `round`, `trunc` of the
/// baseline are libcalls in Cranelift; the compiler has them in line, as integer operations on
/// the bits there, row 20).
const LOOPS: &str = r#"
fn gain64(b: Buffer[float], g: float) { for i in 0..b.len() { b[i] = b[i] * g } }
fn gain32(b: SliceMut[f32], g: float) { for i in 0..b.len() { b[i] = f32(float(b[i]) * g) } }
fn mix32(out: SliceMut[f32], a: Slice[f32], b: Slice[f32], g: float) {
    for i in 0..out.len() { out[i] = f32(float(a[i]) + float(b[i]) * g) }
}
fn mix64(out: SliceMut[float], a: Slice[float], b: Slice[float], g: float) {
    for i in 0..out.len() { out[i] = a[i] + b[i] * g }
}
fn rounding(x: float) -> float { return x.floor() + x.ceil() + x.round() + x.sqrt() + x.abs() }
fn bulk(out: SliceMut[float], a: Slice[float]) { out.copy_from(a) }
fn minmax(x: float, y: float) -> float { return x.min(y).max(y.min(x)) }
"#;

#[test]
fn the_dsp_shapes_and_the_buffer_loops_have_objects_without_undefined_symbols_on_every_target() {
    for (src, roots, vectorized) in [
        (
            DSP,
            &["bq_locals", "bq_fields", "bq_tick", "process"][..],
            false,
        ),
        (
            LOOPS,
            &[
                "gain64", "gain32", "mix32", "mix64", "rounding", "bulk", "minmax",
            ][..],
            true,
        ),
    ] {
        let h = Harness::new(src, roots);
        if vectorized {
            assert!(
                h.compiled.vectorized.len() >= 4,
                "the loops are vectorized: {:?}",
                h.compiled.vectorized
            );
        }
        for target in Target::ALL {
            let e = emit(&h, target, roots, Exports::Hidden);
            // A function per compiled function, none of them an export, and nothing undefined
            // (`emit_object` ran the gate; this is what it found).
            assert_eq!(e.report.functions.len(), h.compiled.functions.len());
            let mut exports = e.report.exports.clone();
            exports.sort();
            let mut want: Vec<String> = EXPORTED_SYMBOLS.iter().map(|s| s.to_string()).collect();
            want.sort();
            assert_eq!(exports, want, "{target:?}");
            assert_eq!(
                check_object(&e.bytes).unwrap().relocations,
                e.report.relocations
            );
        }
    }
}

// ---- the structure of each target's object ----

pub(super) fn blob_of<'a>(file: &object::File<'a>) -> Vec<u8> {
    let sym = file
        .symbol_by_name(SYM_OBJECT)
        .expect("the record is a symbol of the object");
    let section = file
        .section_by_index(sym.section_index().expect("the record is in a section"))
        .unwrap();
    let data = section.data().unwrap();
    let at = sym.address() as usize - section.address() as usize;
    let total = u64::from_le_bytes(data[at + 16..at + 24].try_into().unwrap()) as usize;
    data[at..at + total].to_vec()
}

const STRUCTURE: &str = r#"
class Acc { total: float, n: int }
impl Acc {
    fn add(self, x: float) -> float {
        self.total += x
        self.n += 1
        return self.total
    }
}
fn helper(a: int, b: int) -> int { return a / b }
fn process(a: Acc, x: float) -> float { return a.add(x) * float(helper(6, 3)) }
fn reset(a: Acc) { a.total = 0.0 }
"#;

fn structure_harness() -> Harness {
    Harness::new(STRUCTURE, &["process", "reset"])
}

#[test]
fn the_record_in_the_object_says_what_the_compiler_made() {
    let h = structure_harness();
    for target in Target::ALL {
        let e = emit(&h, target, &["process", "reset"], Exports::Hidden);
        let file = object::File::parse(&*e.bytes).unwrap();
        let blob = blob_of(&file);
        let v = ObjectView::parse(&blob).unwrap();
        let layout = contract_layout().unwrap();
        assert_eq!(v.layout_hash(), layout.hash());
        assert_eq!(v.layout_bytes(), layout.to_bytes());
        // The hash is the one of the pack, this version, the options and the shim table (none
        // here), as a runner computes it.
        assert_eq!(v.program_hash(), &e.program_hash);
        assert_eq!(v.shim_count(), 0);
        assert_eq!(
            e.program_hash,
            Options::default()
                .program_hash(PACK, crate::activate::VERSION, v.shim_table())
                .unwrap()
        );
        assert_eq!(v.io_abi(), colibri_rt_abi::IOBLOCK_ABI);
        assert_eq!(v.stack_bound(), e.compiled.stack.bound);
        assert_eq!(v.largest_frame(), e.compiled.stack.largest_frame);
        // The entries, as given: key, role, and the FnId of the root.
        let entries: Vec<_> = v.entries().collect();
        assert_eq!(entries.len(), 2);
        assert_eq!(
            (entries[0].key, entries[0].role, entries[0].fn_id),
            (0x1000, 1, h.fn_id("process").0)
        );
        assert_eq!(
            (entries[1].key, entries[1].role, entries[1].fn_id),
            (0x1001, 2, h.fn_id("reset").0)
        );
        // Every compiled function has its record: the name, the frame, the fault lines.
        assert_eq!(v.fn_count(), e.compiled.functions.len());
        let frames: std::collections::BTreeMap<u32, u64> = e
            .compiled
            .stack
            .frames
            .iter()
            .map(|(f, b)| (f.0, *b))
            .collect();
        for l in &e.compiled.functions {
            let r = v.function(l.fn_id.0).expect("a record per function");
            assert_eq!(r.name, l.name);
            assert_eq!(u64::from(r.frame), frames[&l.fn_id.0]);
            let want: BTreeSet<u32> = e
                .compiled
                .fault_lines
                .iter()
                .filter(|(f, _)| *f == l.fn_id.0)
                .map(|(_, line)| *line)
                .collect();
            assert_eq!(r.lines().collect::<BTreeSet<_>>(), want, "{}", l.name);
            assert_eq!(r.code, 0, "an object that is not linked has no addresses");
        }
        // The division faults on its line, and the function that has no fault site has none.
        let helper = v.function(h.fn_id("helper").0).unwrap();
        let line = STRUCTURE
            .lines()
            .position(|l| l.starts_with("fn helper"))
            .unwrap() as u32
            + 1;
        assert_eq!(helper.lines().collect::<Vec<_>>(), [line]);
        // The layout and the hash have their own symbols for tools.
        let hash = file.symbol_by_name(SYM_LAYOUT_HASH).unwrap();
        let section = file
            .section_by_index(hash.section_index().unwrap())
            .unwrap();
        let at = (hash.address() - section.address()) as usize;
        assert_eq!(
            section.data().unwrap()[at..at + 8],
            layout.hash().to_le_bytes()
        );
        // What the record holds is what `activate` compares: the numbers read back are the
        // running binary's, hash included.
        let recorded = Layout::from_bytes(v.layout_bytes()).unwrap();
        recorded
            .compare_with_hash(v.layout_hash(), &contract_layout().unwrap())
            .unwrap();
    }
}

/// A program with `panic` and `assert` messages (one text twice), a counted loop, a `while` and a
/// conversion: the object's table of literals is what the compiler numbered, on every target.
const FAULTY: &str = r#"
fn guard(x: int) -> int {
    assert(x != 1, "A: first message")
    if x < 0 { panic("P: second message") }
    return x
}
fn again(x: int) -> int {
    if x == 0 { panic("P: second message") }
    assert(x < 100, "A: héllo, wörld")
    return x
}
fn quiet(x: int) -> int { return x + 1 }
fn run(n: int, x: float) -> int {
    let mut i = 0
    while i < n { i += 1 }
    for j in 0..n { i += quiet(j) }
    return i + int(x)
}
"#;

#[test]
fn the_record_carries_the_table_of_panic_and_assert_messages() {
    let h = Harness::new(FAULTY, &["run", "again", "quiet", "guard"]);
    let want = ["A: first message", "P: second message", "A: héllo, wörld"];
    assert_eq!(h.compiled.literals, want);
    for target in Target::ALL {
        let e = emit(
            &h,
            target,
            &["run", "again", "quiet", "guard"],
            Exports::Hidden,
        );
        assert_eq!(e.compiled.literals, want);
        let file = object::File::parse(&*e.bytes).unwrap();
        let blob = blob_of(&file);
        let v = ObjectView::parse(&blob).unwrap();
        assert_eq!(v.abi(), colibri_rt_abi::object::OBJECT_ABI);
        assert_eq!(v.literal_count(), 3);
        assert_eq!(
            v.literals().collect::<Vec<_>>(),
            want,
            "{}",
            target.triple()
        );
        assert_eq!(v.literal(1), Some("P: second message"));
        assert_eq!(v.literal(3), None);
        // The fault lines of a function with a `panic`, an `assert`, a loop's charge and a
        // conversion are in its table: the budget fault of `run` is on the `while`'s line.
        let run = v.function(h.fn_id("run").0).unwrap();
        let while_line = FAULTY
            .lines()
            .position(|l| l.contains("while i < n"))
            .unwrap() as u32
            + 1;
        let for_line = FAULTY.lines().position(|l| l.contains("for j in")).unwrap() as u32 + 1;
        let convert_line = FAULTY.lines().position(|l| l.contains("int(x)")).unwrap() as u32 + 1;
        let lines: BTreeSet<u32> = run.lines().collect();
        for line in [while_line, for_line, convert_line] {
            assert!(
                lines.contains(&line),
                "{}: line {line} in {lines:?}",
                target.triple()
            );
        }
    }
    // A program with no message has an empty table, and the record is a record all the same.
    let quiet = Harness::new("fn q(x: int) -> int { return x + 1 }", &["q"]);
    let e = emit(&quiet, Target::X86_64LinuxGnu, &["q"], Exports::Hidden);
    let file = object::File::parse(&*e.bytes).unwrap();
    let blob = blob_of(&file);
    let v = ObjectView::parse(&blob).unwrap();
    assert_eq!((v.literal_count(), v.literals().count()), (0, 0));
}

#[test]
fn the_code_slots_of_the_record_are_relocations_against_the_functions() {
    let h = structure_harness();
    for target in Target::ALL {
        let e = emit(&h, target, &["process", "reset"], Exports::Hidden);
        let file = object::File::parse(&*e.bytes).unwrap();
        let blob = blob_of(&file);
        let v = ObjectView::parse(&blob).unwrap();
        let sym = file.symbol_by_name(SYM_OBJECT).unwrap();
        let section = file.section_by_index(sym.section_index().unwrap()).unwrap();
        let base = sym.address() - section.address();
        let relocs: Vec<_> = section.relocations().collect();
        assert_eq!(relocs.len(), e.compiled.functions.len(), "{target:?}");
        for (i, l) in e.compiled.functions.iter().enumerate() {
            let slot = base + v.code_slot_offset(i) as u64;
            let (_, r) = relocs
                .iter()
                .find(|(off, _)| *off == slot)
                .unwrap_or_else(|| panic!("no relocation at the slot of {}", l.name));
            let object::RelocationTarget::Symbol(s) = r.target() else {
                panic!("not against a symbol")
            };
            assert_eq!(file.symbol_by_index(s).unwrap().name().unwrap(), l.symbol);
            assert_eq!(r.size(), 64);
        }
    }
}

#[test]
fn elf_objects_have_local_functions_unwind_info_and_only_the_deliberate_exports() {
    let h = structure_harness();
    for (target, arch) in [
        (Target::X86_64LinuxGnu, object::Architecture::X86_64),
        (Target::Aarch64LinuxGnu, object::Architecture::Aarch64),
    ] {
        for (exports, hidden) in [(Exports::Hidden, true), (Exports::Dynamic, false)] {
            let e = emit(&h, target, &["process", "reset"], exports);
            let file = object::File::parse(&*e.bytes).unwrap();
            assert_eq!(file.format(), object::BinaryFormat::Elf);
            assert_eq!(file.architecture(), arch);
            let eh = file.section_by_name(".eh_frame").expect(".eh_frame");
            assert!(eh.size() > 0);
            // An FDE per function: one relocation against each function in `.eh_frame`, and
            // PC-relative (32 bits), so that the linked library has no relocation in a read-only
            // section: an absolute pointer there is a text relocation.
            let pc32 = match target {
                Target::Aarch64LinuxGnu => object::elf::R_AARCH64_PREL32,
                _ => object::elf::R_X86_64_PC32,
            };
            let mut fde_targets = BTreeSet::new();
            for (_, r) in eh.relocations() {
                assert_eq!(
                    r.flags(),
                    object::RelocationFlags::Elf { r_type: pc32 },
                    "{target:?}"
                );
                let object::RelocationTarget::Symbol(s) = r.target() else {
                    panic!("an FDE's address is its function's")
                };
                fde_targets.insert(file.symbol_by_index(s).unwrap().name().unwrap().to_string());
            }
            assert_eq!(eh.relocations().count(), e.compiled.functions.len());
            assert_eq!(
                fde_targets,
                e.compiled
                    .functions
                    .iter()
                    .map(|l| l.symbol.clone())
                    .collect::<BTreeSet<_>>()
            );
            assert!(file.section_by_name(".text").is_some());
            let mut globals = Vec::new();
            let mut texts = 0;
            for s in file.symbols() {
                if s.kind() == object::SymbolKind::Text {
                    texts += 1;
                    assert!(s.is_local(), "{}", s.name().unwrap());
                    assert!(s.name().unwrap().starts_with("colibri_f"));
                }
                if s.is_global() && !s.is_undefined() {
                    // `st_other & 3`: 2 is STV_HIDDEN.
                    let object::SymbolFlags::Elf { st_other, .. } = s.flags() else {
                        panic!("not ELF")
                    };
                    assert_eq!(st_other.0 & 3 == 2, hidden, "{}", s.name().unwrap());
                    globals.push(s.name().unwrap().to_string());
                }
            }
            assert_eq!(texts, e.compiled.functions.len());
            globals.sort();
            let mut want: Vec<String> = EXPORTED_SYMBOLS.iter().map(|s| s.to_string()).collect();
            want.sort();
            assert_eq!(globals, want);
            // Every function symbol is named by the documented scheme.
            for l in &e.compiled.functions {
                assert_eq!(l.symbol, super::symbol_of(l.fn_id, &l.name));
            }
        }
    }
}

#[test]
fn the_isa_of_an_object_is_the_baseline_with_inline_probes_and_the_target_calling_convention() {
    use cranelift_codegen::isa::CallConv;
    for (target, conv) in [
        (Target::X86_64LinuxGnu, CallConv::SystemV),
        (Target::Aarch64LinuxGnu, CallConv::SystemV),
        (Target::X86_64WindowsMsvc, CallConv::WindowsFastcall),
    ] {
        let isa = super::emit::isa_for(target).unwrap();
        assert_eq!(isa.default_call_conv(), conv, "{target:?}");
        assert!(isa.flags().enable_probestack());
        assert_eq!(
            isa.flags().probestack_strategy(),
            settings::ProbestackStrategy::Inline
        );
        assert!(isa.flags().is_pic());
        assert!(isa.flags().unwind_info());
        // No extension of the ISA is on: SSE2 on x86-64.
        for v in isa.isa_flags() {
            assert_ne!(
                v.as_bool(),
                Some(true),
                "{target:?}: `{}` is on; the baseline has no extension",
                v.name
            );
        }
    }
}

#[test]
fn coff_objects_have_the_windows_x64_unwind_tables() {
    let h = structure_harness();
    let e = emit(
        &h,
        Target::X86_64WindowsMsvc,
        &["process", "reset"],
        Exports::Hidden,
    );
    let file = object::File::parse(&*e.bytes).unwrap();
    assert_eq!(file.format(), object::BinaryFormat::Coff);
    assert_eq!(file.architecture(), object::Architecture::X86_64);
    assert!(file.section_by_name(".eh_frame").is_none());
    let n = e.compiled.functions.len();
    let pdata = file.section_by_name(".pdata").expect(".pdata");
    let xdata = file.section_by_name(".xdata").expect(".xdata");
    let (pd, xd) = (pdata.data().unwrap(), xdata.data().unwrap());
    assert_eq!(
        pd.len(),
        12 * n,
        "a RUNTIME_FUNCTION of 12 bytes per function"
    );
    assert!(!xd.is_empty());
    let relocs: Vec<_> = pdata.relocations().collect();
    assert_eq!(relocs.len(), 3 * n);
    let text = file.section_by_name(".text").unwrap();
    let text_idx = text.index();
    let u32_at = |d: &[u8], at: usize| u32::from_le_bytes(d[at..at + 4].try_into().unwrap());
    let mut last_xdata = None;
    for (i, l) in e.compiled.functions.iter().enumerate() {
        for k in 0..3 {
            let (off, r) = &relocs[3 * i + k];
            assert_eq!(*off, (12 * i + 4 * k) as u64);
            // IMAGE_REL_AMD64_ADDR32NB: an address relative to the image base.
            assert_eq!(
                r.flags(),
                object::RelocationFlags::Coff {
                    typ: object::pe::IMAGE_REL_AMD64_ADDR32NB
                }
            );
            let object::RelocationTarget::Symbol(s) = r.target() else {
                panic!("against a symbol")
            };
            let s = file.symbol_by_index(s).unwrap();
            if k < 2 {
                assert_eq!(
                    s.name().unwrap(),
                    l.symbol,
                    "begin and end are the function's"
                );
                assert_eq!(s.section_index(), Some(text_idx));
            } else {
                assert_eq!(s.name().unwrap(), ".xdata");
            }
        }
        // The addends are in the data, as COFF has them: the end is begin + the code's size.
        assert_eq!(u32_at(pd, 12 * i), 0);
        assert_eq!(
            u32_at(pd, 12 * i + 4),
            e.compiled.code[i].size,
            "{}",
            l.name
        );
        let at = u32_at(pd, 12 * i + 8) as usize;
        assert_eq!(at % 4, 0);
        assert!(
            last_xdata.is_none_or(|p| at > p),
            "the unwind infos are in order"
        );
        last_xdata = Some(at);
        // UNWIND_INFO: version 1 in the low three bits of the first byte; then flags and the
        // size of the prolog; a function with a frame has unwind codes.
        assert_eq!(xd[at] & 7, 1, "{}", l.name);
    }
    // The functions are in address order, as `.pdata` must be.
    let mut addrs: Vec<u64> = e
        .compiled
        .functions
        .iter()
        .map(|l| file.symbol_by_name(&l.symbol).unwrap().address())
        .collect();
    let sorted = {
        let mut a = addrs.clone();
        a.sort();
        a
    };
    assert_eq!(addrs, sorted);
    addrs.dedup();
    assert_eq!(addrs.len(), n);
    // Local functions, the four exports: the same contract as ELF.
    assert!(
        file.symbols()
            .filter(|s| s.kind() == object::SymbolKind::Text)
            .all(|s| s.is_local())
    );
    assert_eq!(e.report.exports.len(), EXPORTED_SYMBOLS.len());
}

#[test]
fn an_object_is_the_same_bytes_every_time_and_the_program_hash_is_in_them() {
    let h = structure_harness();
    for target in Target::ALL {
        let a = emit(&h, target, &["process", "reset"], Exports::Hidden);
        let b = emit(&h, target, &["process", "reset"], Exports::Hidden);
        assert_eq!(
            a.bytes, b.bytes,
            "{target:?}: same inputs, same bytes (7.2)"
        );
        let entries = [EntrySpec {
            key: 0x1000,
            role: 1,
            root: h.fn_id("process"),
        }];
        let mut s1 = ObjectSpec::new(target, PACK, &entries);
        s1.extra_roots = &[];
        let c = emit_object(&h.program, &s1, &|s| line_in(&h.sources, s)).unwrap();
        let s2 = ObjectSpec::new(target, b"another pack", &entries);
        let d = emit_object(&h.program, &s2, &|s| line_in(&h.sources, s)).unwrap();
        assert_ne!(c.program_hash, d.program_hash);
        assert_eq!(c.bytes.len(), d.bytes.len());
        assert_ne!(c.bytes, d.bytes);
        assert!(
            d.bytes.windows(32).any(|w| w == d.program_hash)
                && !d.bytes.windows(32).any(|w| w == c.program_hash)
        );
    }
}

#[test]
fn an_object_needs_a_root_and_a_target_is_one_of_ours() {
    let h = structure_harness();
    let spec = ObjectSpec::new(Target::X86_64LinuxGnu, PACK, &[]);
    let err = emit_object(&h.program, &spec, &|_| 0).unwrap_err();
    assert!(matches!(err, Error::Backend(m) if m.contains("at least one entry")));
    assert_eq!(
        Target::from_triple("x86_64-pc-windows-msvc"),
        Some(Target::X86_64WindowsMsvc)
    );
    assert_eq!(Target::from_triple("aarch64-apple-darwin"), None);
    for t in Target::ALL {
        assert_eq!(Target::from_triple(t.triple()), Some(t));
    }
}

// ---- the negative controls: objects the gate must refuse ----

fn raw_module(
    target: Target,
    flags: &[(&str, &str)],
    isa_flags: &[&str],
    unwind: bool,
) -> ObjectModule {
    let mut shared = settings::builder();
    for (n, v) in [
        ("opt_level", "speed"),
        ("is_pic", "true"),
        ("unwind_info", "true"),
    ]
    .into_iter()
    .chain(flags.iter().copied())
    {
        shared.set(n, v).unwrap();
    }
    let mut isa = cranelift_codegen::isa::lookup_by_name(target.triple()).unwrap();
    for f in isa_flags {
        isa.enable(f).unwrap();
    }
    let isa = isa.finish(settings::Flags::new(shared)).unwrap();
    let mut b = ObjectBuilder::new(isa, "raw", cranelift_module::default_libcall_names()).unwrap();
    b.unwind_info(unwind);
    ObjectModule::new(b)
}

const INLINE: [(&str, &str); 2] = [
    ("enable_probestack", "true"),
    ("probestack_strategy", "inline"),
];

/// Defines `name` in `m`: a function of the signature, with the body `build` writes.
fn raw_function(
    m: &mut ObjectModule,
    name: &str,
    linkage: Linkage,
    sig: Signature,
    build: impl FnOnce(&mut FunctionBuilder<'_>, &mut ObjectModule),
) -> FuncId {
    let id = m.declare_function(name, linkage, &sig).unwrap();
    let mut ctx = m.make_context();
    ctx.func.signature = sig;
    ctx.func.name = UserFuncName::user(0, id.as_u32());
    let mut fctx = FunctionBuilderContext::new();
    {
        let mut b = FunctionBuilder::new(&mut ctx.func, &mut fctx);
        let entry = b.create_block();
        b.append_block_params_for_function_params(entry);
        b.switch_to_block(entry);
        build(&mut b, m);
        b.seal_all_blocks();
        b.finalize(m.target_config());
    }
    m.define_function(id, &mut ctx).unwrap();
    id
}

fn sig_f64(m: &ObjectModule) -> Signature {
    let mut sig = m.make_signature();
    sig.params.push(AbiParam::new(F64));
    sig.returns.push(AbiParam::new(F64));
    sig
}

fn undefined(e: &GateError) -> Vec<String> {
    let GateError::Violations(vs) = e else {
        panic!("not violations: {e}")
    };
    vs.iter()
        .filter_map(|v| match v {
            Violation::Undefined { name } => Some(name.clone()),
            _ => None,
        })
        .collect()
}

/// A function whose frame is `bytes` long, touched so that it is not optimised away.
fn big_frame(b: &mut FunctionBuilder<'_>, bytes: u32) {
    let x = b.block_params(b.current_block().unwrap())[0];
    let ss = b.create_sized_stack_slot(StackSlotData::new(StackSlotKind::ExplicitSlot, bytes, 4));
    let a = b.ins().stack_addr(I64, ss, 0);
    b.ins().store(MemFlagsData::trusted(), x, a, 0);
    let y = b.ins().load(F64, MemFlagsData::trusted(), a, 0);
    b.ins().return_(&[y]);
}

#[test]
fn control_an_outline_stack_probe_is_an_undefined_symbol() {
    let make = |flags: &[(&str, &str)]| {
        let mut m = raw_module(Target::X86_64LinuxGnu, flags, &[], false);
        let sig = sig_f64(&m);
        raw_function(&mut m, "big", Linkage::Local, sig, |b, _| {
            big_frame(b, 64 * 1024)
        });
        m.finish().emit().unwrap()
    };
    let outline = make(&[
        ("enable_probestack", "true"),
        ("probestack_strategy", "outline"),
    ]);
    let err = check_object_with(&outline, &Policy::symbols_only()).unwrap_err();
    assert_eq!(undefined(&err), ["__cranelift_probestack"], "{err}");
    // The same function with the inline probes the compiler requires: nothing undefined.
    let inline = make(&INLINE);
    check_object_with(&inline, &Policy::symbols_only()).unwrap();
    // And `compile` itself refuses a module that is not set up with them, before any code.
    let h = Harness::new("fn one() -> int { return 1 }", &["one"]);
    let mut m = raw_module(
        Target::X86_64LinuxGnu,
        &[
            ("enable_probestack", "true"),
            ("probestack_strategy", "outline"),
        ],
        &[],
        true,
    );
    let err = super::compile(&mut m, &h.program, &[h.fn_id("one")], &|_| 0).unwrap_err();
    assert!(matches!(err, Error::Backend(m) if m.contains("probestack")));
}

#[test]
fn control_a_cranelift_libcall_is_an_undefined_symbol() {
    // On the SSE2 baseline `floor` is a call of the C library's `floor`; with SSE4.1 it is one
    // instruction. That is why the baseline is what the objects are built for and why the
    // compiler does not use Cranelift's `floor` there (row 20: integer operations on the bits).
    let make = |isa_flags: &[&str]| {
        let mut m = raw_module(Target::X86_64LinuxGnu, &INLINE, isa_flags, false);
        let sig = sig_f64(&m);
        raw_function(&mut m, "f", Linkage::Local, sig, |b, _| {
            let x = b.block_params(b.current_block().unwrap())[0];
            let y = b.ins().floor(x);
            b.ins().return_(&[y]);
        });
        m.finish().emit().unwrap()
    };
    let err = check_object_with(&make(&[]), &Policy::symbols_only()).unwrap_err();
    assert_eq!(undefined(&err), ["floor"], "{err}");
    check_object_with(&make(&["has_sse41"]), &Policy::symbols_only()).unwrap();
}

#[test]
fn control_a_call_of_the_c_library_is_an_undefined_symbol() {
    let mut m = raw_module(Target::Aarch64LinuxGnu, &INLINE, &[], false);
    let mut sig = m.make_signature();
    sig.params.push(AbiParam::new(I64));
    sig.returns.push(AbiParam::new(I64));
    let malloc = m.declare_function("malloc", Linkage::Import, &sig).unwrap();
    raw_function(&mut m, "f", Linkage::Local, sig, |b, m| {
        let n = b.block_params(b.current_block().unwrap())[0];
        let callee = m.declare_func_in_func(malloc, b.func);
        let call = b.ins().call(callee, &[n]);
        let r = b.inst_results(call)[0];
        b.ins().return_(&[r]);
    });
    let bytes = m.finish().emit().unwrap();
    let err = check_object_with(&bytes, &Policy::symbols_only()).unwrap_err();
    assert_eq!(undefined(&err), ["malloc"], "{err}");
    // The relocation of the call is the second finding: it is against a symbol of no section.
    let GateError::Violations(vs) = &err else {
        panic!()
    };
    assert!(vs.iter().any(|v| matches!(v,
        Violation::RelocationToUndefined { symbol, .. } if symbol == "malloc")));
}

#[test]
fn control_a_reference_to_data_the_object_does_not_have_is_refused() {
    let mut m = raw_module(Target::X86_64WindowsMsvc, &INLINE, &[], false);
    let external = m
        .declare_data("colibri_external_table", Linkage::Import, false, false)
        .unwrap();
    let sig = sig_f64(&m);
    raw_function(&mut m, "f", Linkage::Local, sig, |b, m| {
        let gv = m.declare_data_in_func(external, b.func);
        let a = b.ins().symbol_value(I64, gv);
        let y = b.ins().load(F64, MemFlagsData::trusted(), a, 0);
        b.ins().return_(&[y]);
    });
    // A pointer to it in a data object as well.
    let id = m
        .declare_data("holder", Linkage::Local, false, false)
        .unwrap();
    let mut d = DataDescription::new();
    d.define(vec![0u8; 8].into_boxed_slice());
    let gv = m.declare_data_in_data(external, &mut d);
    d.write_data_addr(0, gv, 0);
    m.define_data(id, &d).unwrap();
    let bytes = m.finish().emit().unwrap();
    let err = check_object_with(&bytes, &Policy::symbols_only()).unwrap_err();
    assert_eq!(undefined(&err), ["colibri_external_table"], "{err}");
    let GateError::Violations(vs) = &err else {
        panic!()
    };
    assert!(
        vs.iter()
            .filter(|v| matches!(v, Violation::RelocationToUndefined { .. }))
            .count()
            >= 2,
        "the code's and the data's: {err}"
    );
}

#[test]
fn control_a_global_that_is_not_a_deliberate_export_and_missing_unwind_are_refused() {
    let strict = Policy {
        exports: EXPORTED_SYMBOLS.iter().map(|s| s.to_string()).collect(),
        require_unwind: true,
    };
    // The raw module's `.eh_frame` is `cranelift-object`'s, which the gate refuses for another
    // reason (`control_an_absolute_pointer_in_eh_frame...`): the export rule is checked on
    // objects without one.
    let exports_only = Policy {
        require_unwind: false,
        ..strict.clone()
    };
    let make = |target, linkage, unwind| {
        let mut m = raw_module(target, &INLINE, &[], unwind);
        let sig = sig_f64(&m);
        raw_function(&mut m, "leaked", linkage, sig, |b, _| {
            let x = b.block_params(b.current_block().unwrap())[0];
            b.ins().return_(&[x]);
        });
        m.finish().emit().unwrap()
    };
    let leaked = make(Target::X86_64LinuxGnu, Linkage::Export, false);
    let GateError::Violations(vs) = check_object_with(&leaked, &exports_only).unwrap_err() else {
        panic!()
    };
    assert_eq!(
        vs,
        [Violation::UnexpectedExport {
            name: "leaked".into()
        }]
    );
    let local = make(Target::X86_64LinuxGnu, Linkage::Local, false);
    check_object_with(&local, &exports_only).unwrap();
    // No `.eh_frame` (ELF), no `.pdata` and `.xdata` (COFF: the raw module writes none).
    let bare = make(Target::Aarch64LinuxGnu, Linkage::Local, false);
    let GateError::Violations(vs) = check_object_with(&bare, &strict).unwrap_err() else {
        panic!()
    };
    assert_eq!(
        vs,
        [Violation::MissingUnwind {
            section: ".eh_frame"
        }]
    );
    let coff = make(Target::X86_64WindowsMsvc, Linkage::Local, false);
    let GateError::Violations(vs) = check_object_with(&coff, &strict).unwrap_err() else {
        panic!()
    };
    assert_eq!(
        vs,
        [
            Violation::MissingUnwind { section: ".pdata" },
            Violation::MissingUnwind { section: ".xdata" }
        ]
    );
}

fn forbidden(e: &GateError) -> Vec<(String, u32, &'static str)> {
    let GateError::Violations(vs) = e else {
        panic!("not violations: {e}")
    };
    vs.iter()
        .filter_map(|v| match v {
            Violation::ForbiddenRelocation {
                section,
                kind,
                reason,
                ..
            } => Some((section.clone(), *kind, *reason)),
            _ => None,
        })
        .collect()
}

const TEXT_RELOCATION: &str = "an absolute address in a read-only section (a text relocation)";

#[test]
fn control_an_absolute_pointer_in_eh_frame_is_a_text_relocation() {
    // `cranelift-object`'s own `.eh_frame` (the raw module's) addresses each function with an
    // absolute pointer: a dynamic relocation of a read-only section once linked, which a link
    // with `-z text` (the default of `lld`) refuses. The emitter writes its own (PC-relative,
    // `elf_objects_have...`); the gate refuses this one.
    for (target, abs64) in [
        (Target::X86_64LinuxGnu, object::elf::R_X86_64_64),
        (Target::Aarch64LinuxGnu, object::elf::R_AARCH64_ABS64),
    ] {
        let mut m = raw_module(target, &INLINE, &[], true);
        let sig = sig_f64(&m);
        raw_function(&mut m, "f", Linkage::Local, sig, |b, _| {
            let x = b.block_params(b.current_block().unwrap())[0];
            b.ins().return_(&[x]);
        });
        let bytes = m.finish().emit().unwrap();
        let err = check_object_with(&bytes, &Policy::symbols_only()).unwrap_err();
        assert_eq!(
            forbidden(&err),
            [(".eh_frame".to_string(), abs64.0, TEXT_RELOCATION)],
            "{target:?}: {err}"
        );
    }
}

#[test]
fn control_an_absolute_address_in_code_is_refused() {
    // Code that is not position independent: the address of data as an immediate (`movabs` on
    // x86-64, a literal on aarch64), a relocation of the text.
    for (target, abs64) in [
        (Target::X86_64LinuxGnu, object::elf::R_X86_64_64),
        (Target::Aarch64LinuxGnu, object::elf::R_AARCH64_ABS64),
    ] {
        let make = |pic: &str| {
            let mut m = raw_module(target, &[INLINE[0], INLINE[1], ("is_pic", pic)], &[], false);
            let table = m
                .declare_data("table", Linkage::Preemptible, false, false)
                .unwrap();
            let mut d = DataDescription::new();
            d.define(vec![0u8; 8].into_boxed_slice());
            m.define_data(table, &d).unwrap();
            let sig = sig_f64(&m);
            raw_function(&mut m, "f", Linkage::Local, sig, |b, m| {
                let gv = m.declare_data_in_func(table, b.func);
                let a = b.ins().symbol_value(I64, gv);
                let y = b.ins().load(F64, MemFlagsData::trusted(), a, 0);
                b.ins().return_(&[y]);
            });
            m.finish().emit().unwrap()
        };
        let err = check_object_with(&make("false"), &Policy::symbols_only()).unwrap_err();
        assert_eq!(
            forbidden(&err),
            [(".text".to_string(), abs64.0, TEXT_RELOCATION)],
            "{target:?}: {err}"
        );
        // The same function as position-independent code: a GOT-relative load, accepted.
        check_object_with(&make("true"), &Policy::symbols_only()).unwrap();
    }
}

#[test]
fn control_a_thread_local_is_refused() {
    let mut m = raw_module(
        Target::X86_64LinuxGnu,
        &[INLINE[0], INLINE[1], ("tls_model", "elf_gd")],
        &[],
        false,
    );
    let cell = m.declare_data("cell", Linkage::Local, true, true).unwrap();
    let mut d = DataDescription::new();
    d.define(vec![0u8; 8].into_boxed_slice());
    m.define_data(cell, &d).unwrap();
    let sig = sig_f64(&m);
    raw_function(&mut m, "f", Linkage::Local, sig, |b, m| {
        let gv = m.declare_data_in_func(cell, b.func);
        let a = b.ins().tls_value(I64, gv);
        let y = b.ins().load(F64, MemFlagsData::trusted(), a, 0);
        b.ins().return_(&[y]);
    });
    let bytes = m.finish().emit().unwrap();
    let err = check_object_with(&bytes, &Policy::symbols_only()).unwrap_err();
    let GateError::Violations(vs) = &err else {
        panic!()
    };
    assert!(
        vs.contains(&Violation::ThreadLocal {
            name: "cell".into()
        }),
        "{err}"
    );
    assert!(
        vs.iter()
            .any(|v| matches!(v, Violation::ThreadLocal { name } if name.starts_with(".t"))),
        "the TLS section: {err}"
    );
    // The general-dynamic access: `R_X86_64_TLSGD`, not a type of the allow-list.
    assert!(
        forbidden(&err)
            .iter()
            .any(|(s, k, _)| s == ".text" && *k == object::elf::R_X86_64_TLSGD.0),
        "{err}"
    );
}

#[test]
fn control_the_relocation_types_outside_the_allow_list_are_refused() {
    use object::write::{Object as WObject, Relocation, StandardSection, Symbol, SymbolSection};
    use object::{
        Architecture, BinaryFormat, Endianness, RelocationFlags, SymbolFlags, SymbolKind,
        SymbolScope,
    };
    // Objects written by hand: a section of code and a section of data, a local function and a
    // local absolute symbol, and one relocation of the type under test.
    let make = |format, arch, in_data: bool, flags: RelocationFlags, absolute: bool| {
        let mut o = WObject::new(format, arch, Endianness::Little);
        let text = o.section_id(StandardSection::Text);
        let data = o.section_id(StandardSection::Data);
        o.append_section_data(text, &[0xc3; 16], 16);
        o.append_section_data(data, &[0; 16], 8);
        let f = o.add_symbol(Symbol {
            name: b"f".to_vec(),
            value: 0,
            size: 16,
            kind: SymbolKind::Text,
            scope: SymbolScope::Compilation,
            weak: false,
            section: SymbolSection::Section(text),
            flags: SymbolFlags::None,
        });
        let abs = o.add_symbol(Symbol {
            name: b"fixed".to_vec(),
            value: 0x1000,
            size: 0,
            kind: SymbolKind::Data,
            scope: SymbolScope::Compilation,
            weak: false,
            section: SymbolSection::Absolute,
            flags: SymbolFlags::None,
        });
        o.add_relocation(
            if in_data { data } else { text },
            Relocation {
                offset: 4,
                symbol: if absolute { abs } else { f },
                addend: 0,
                flags,
            },
        )
        .unwrap();
        o.write().unwrap()
    };
    let elf = |r_type| RelocationFlags::Elf { r_type };
    let coff = |typ| RelocationFlags::Coff { typ };
    let (x64, a64) = (Architecture::X86_64, Architecture::Aarch64);
    let (e, c) = (BinaryFormat::Elf, BinaryFormat::Coff);
    use object::elf::*;
    use object::pe::*;
    // Accepted: PC-relative anywhere, the 64-bit address in writable data.
    for (format, arch, in_data, flags) in [
        (e, x64, false, elf(R_X86_64_PC32)),
        (e, x64, false, elf(R_X86_64_PLT32)),
        (e, x64, true, elf(R_X86_64_64)),
        (e, a64, false, elf(R_AARCH64_CALL26)),
        (e, a64, true, elf(R_AARCH64_ABS64)),
        (c, x64, false, coff(IMAGE_REL_AMD64_REL32)),
        (c, x64, false, coff(IMAGE_REL_AMD64_ADDR64)),
        (c, x64, true, coff(IMAGE_REL_AMD64_ADDR32NB)),
    ] {
        let bytes = make(format, arch, in_data, flags, false);
        check_object_with(&bytes, &Policy::symbols_only())
            .unwrap_or_else(|err| panic!("{flags:?}: {err}"));
    }
    // Refused: a 32-bit absolute address, an absolute address in code, the TLS types, and any
    // relocation against an absolute symbol.
    for (format, arch, in_data, flags, absolute) in [
        (e, x64, true, elf(R_X86_64_32), false),
        (e, x64, false, elf(R_X86_64_32S), false),
        (e, x64, false, elf(R_X86_64_64), false),
        (e, x64, false, elf(R_X86_64_TPOFF32), false),
        (e, x64, false, elf(R_X86_64_GOTTPOFF), false),
        (e, a64, false, elf(R_AARCH64_MOVW_UABS_G0), false),
        (e, a64, false, elf(R_AARCH64_TLSDESC_ADR_PAGE21), false),
        (c, x64, true, coff(IMAGE_REL_AMD64_ADDR32), false),
        (c, x64, false, coff(IMAGE_REL_AMD64_SECREL), false),
        (e, x64, false, elf(R_X86_64_PC32), true),
        (c, x64, false, coff(IMAGE_REL_AMD64_REL32), true),
    ] {
        let bytes = make(format, arch, in_data, flags, absolute);
        let err = check_object_with(&bytes, &Policy::symbols_only())
            .expect_err(&format!("{flags:?} (absolute target: {absolute})"));
        assert_eq!(forbidden(&err).len(), 1, "{flags:?}: {err}");
    }
    // An architecture the release has no target for is not read at all.
    let riscv = make(
        e,
        Architecture::Riscv64,
        false,
        elf(R_RISCV_CALL_PLT),
        false,
    );
    assert!(matches!(
        check_object_with(&riscv, &Policy::symbols_only()),
        Err(GateError::Format(_))
    ));
}

#[test]
fn the_gate_refuses_what_it_cannot_read_and_the_formats_it_does_not_know() {
    assert!(matches!(
        check_object(b"not an object"),
        Err(GateError::Unreadable(_))
    ));
    // Mach-O is later (7.7): an object of that format is refused as unsupported, never passed.
    let mut shared = settings::builder();
    shared.set("is_pic", "true").unwrap();
    let isa = cranelift_codegen::isa::lookup_by_name("aarch64-apple-darwin")
        .unwrap()
        .finish(settings::Flags::new(shared))
        .unwrap();
    let mut mm = ObjectModule::new(
        ObjectBuilder::new(isa, "raw", cranelift_module::default_libcall_names()).unwrap(),
    );
    let sig = sig_f64(&mm);
    raw_function(&mut mm, "f", Linkage::Local, sig, |b, _| {
        let x = b.block_params(b.current_block().unwrap())[0];
        b.ins().return_(&[x]);
    });
    let bytes = mm.finish().emit().unwrap();
    assert!(matches!(check_object(&bytes), Err(GateError::Format(_))));
}

// ---- every target: the object through a real linker ----

/// The linker that ships with the Rust toolchain (`rust-lld`, a cross linker for every target:
/// `-flavor gnu` is `ld.lld`, `-flavor link` is `lld-link`). `None`, with a message, if it cannot
/// be found; on Linux in CI (`CI` set) that is a failure.
fn rust_lld() -> Option<std::path::PathBuf> {
    use std::process::Command;
    let out = |args: &[&str]| {
        Command::new("rustc")
            .args(args)
            .output()
            .ok()
            .filter(|o| o.status.success())
            .map(|o| String::from_utf8_lossy(&o.stdout).into_owned())
    };
    let found = out(&["--print", "sysroot"])
        .zip(out(&["-vV"]))
        .and_then(|(root, v)| {
            let host = v
                .lines()
                .find_map(|l| l.strip_prefix("host: "))?
                .trim()
                .to_string();
            let lld = std::path::Path::new(root.trim())
                .join("lib")
                .join("rustlib")
                .join(host)
                .join("bin")
                .join(format!("rust-lld{}", std::env::consts::EXE_SUFFIX));
            lld.is_file().then_some(lld)
        });
    if found.is_none() {
        assert!(
            !(cfg!(target_os = "linux") && std::env::var_os("CI").is_some()),
            "no `rust-lld` in the toolchain: CI must link the objects"
        );
        eprintln!("SKIPPED: no `rust-lld` in the Rust toolchain");
    }
    found
}

/// Links `obj` for `target` with `rust-lld`: an ELF shared library (`-z text`, `--no-undefined`,
/// `--eh-frame-hdr`) or a DLL with no entry point and no library. Gives the linked file.
fn lld_link(lld: &std::path::Path, target: Target, obj: &[u8], tag: &str) -> Vec<u8> {
    use std::sync::atomic::{AtomicUsize, Ordering};
    static N: AtomicUsize = AtomicUsize::new(0);
    let dir = std::env::temp_dir().join(format!(
        "colibri-lld-{}-{}-{tag}",
        std::process::id(),
        N.fetch_add(1, Ordering::Relaxed)
    ));
    std::fs::create_dir_all(&dir).unwrap();
    let (o, out) = (dir.join("plugin.o"), dir.join("plugin.out"));
    std::fs::write(&o, obj).unwrap();
    let mut cmd = std::process::Command::new(lld);
    if target.is_coff() {
        cmd.args([
            "-flavor",
            "link",
            "/dll",
            "/noentry",
            "/nodefaultlib",
            "/machine:x64",
        ])
        .arg(format!("/out:{}", out.display()));
    } else {
        cmd.args([
            "-flavor",
            "gnu",
            "-shared",
            "--no-undefined",
            "-z",
            "defs",
            "-z",
            "text",
            "--eh-frame-hdr",
            "-o",
        ])
        .arg(&out);
    }
    let res = cmd.arg(&o).output().expect("rust-lld runs");
    let linked = std::fs::read(&out).ok();
    let _ = std::fs::remove_dir_all(&dir);
    assert!(
        res.status.success(),
        "{}: the link failed:\n{}",
        target.triple(),
        String::from_utf8_lossy(&res.stderr)
    );
    linked.expect("the linked file")
}

#[test]
fn every_target_links_into_a_library_whose_tables_point_at_the_code() {
    // The structural checks of the object, once more through a real linker, for every target
    // (COFF has no Windows here to run on, aarch64 no machine): the linker accepts the object as
    // it is (no undefined symbol, no text relocation, unwind tables it can read), and what it
    // made points where the compiler said: the record's code slot of each function holds the
    // function's address, `.eh_frame_hdr` (ELF) indexes one FDE per function, and the exception
    // directory of the DLL (`.pdata`) has one `RUNTIME_FUNCTION` per function, ascending, from
    // its first byte to its end, with Windows x64 unwind info.
    let Some(lld) = rust_lld() else {
        return;
    };
    let h = Harness::new(DSP, &["bq_locals", "bq_fields", "bq_tick", "process"]);
    for target in Target::ALL {
        let e = emit(
            &h,
            target,
            &["bq_locals", "bq_fields", "bq_tick", "process"],
            Exports::Hidden,
        );
        let n = e.compiled.functions.len();
        // The offset of each function in the object's `.text`.
        let obj = object::File::parse(&*e.bytes).unwrap();
        let offsets: Vec<u64> = e
            .compiled
            .functions
            .iter()
            .map(|l| obj.symbol_by_name(&l.symbol).unwrap().address())
            .collect();
        let linked = lld_link(&lld, target, &e.bytes, target.triple());
        let file = object::File::parse(&*linked).unwrap();
        let text = file.section_by_name(".text").expect(".text");
        // The record, found by its magic in the read-only data of the library.
        let (rec_addr, blob) = file
            .sections()
            .find_map(|s| {
                let d = s.data().ok()?;
                let at = d.windows(8).position(|w| w == b"COLIBRIO")?;
                Some((s.address() + at as u64, d[at..].to_vec()))
            })
            .expect("the record is in the library");
        let total = u64::from_le_bytes(blob[16..24].try_into().unwrap()) as usize;
        let view = ObjectView::parse(&blob[..total]).expect("the record parses");
        assert_eq!(view.fn_count(), n);
        // Where the code slot of function `i` points, once the library is loaded at the address
        // it was linked for.
        let slot_target: Vec<u64> = if target.is_coff() {
            // PE: the preferred address is in the slot (a base relocation moves it).
            (0..n).map(|i| view.fn_at(i).unwrap().code).collect()
        } else {
            // ELF: a relative dynamic relocation whose addend is the address.
            let relocs: Vec<(u64, i64)> = file
                .dynamic_relocations()
                .expect("dynamic relocations")
                .map(|(off, r)| (off, r.addend()))
                .collect();
            (0..n)
                .map(|i| {
                    let at = rec_addr + view.code_slot_offset(i) as u64;
                    let (_, a) = relocs
                        .iter()
                        .find(|(off, _)| *off == at)
                        .unwrap_or_else(|| panic!("{target:?}: no relocation of slot {i}"));
                    *a as u64
                })
                .collect()
        };
        for (i, off) in offsets.iter().enumerate() {
            assert_eq!(
                slot_target[i],
                text.address() + off,
                "{target:?}: the code slot of {}",
                e.compiled.functions[i].name
            );
        }
        if target.is_coff() {
            let pdata = file.section_by_name(".pdata").expect(".pdata");
            let xdata_base = file.relative_address_base();
            let pd = pdata.data().unwrap();
            assert_eq!(
                pd.len(),
                12 * n,
                "{target:?}: a RUNTIME_FUNCTION per function"
            );
            let rva = |at: usize| u64::from(u32::from_le_bytes(pd[at..at + 4].try_into().unwrap()));
            for i in 0..n {
                let (begin, end, info) = (rva(12 * i), rva(12 * i + 4), rva(12 * i + 8));
                assert_eq!(xdata_base + begin, text.address() + offsets[i]);
                assert_eq!(end - begin, u64::from(e.compiled.code[i].size));
                // The unwind info: version 1, and the prolog is inside the function.
                let x = file
                    .sections()
                    .find(|s| {
                        let a = xdata_base + info;
                        (s.address()..s.address() + s.size()).contains(&a)
                    })
                    .expect("the unwind info is in the image");
                let xd = &x.data().unwrap()[(xdata_base + info - x.address()) as usize..];
                assert_eq!(xd[0] & 7, 1, "UNWIND_INFO version 1");
                assert!(
                    u64::from(xd[1]) < end - begin,
                    "the prolog is in the function"
                );
            }
            assert!(
                (1..n).all(|i| rva(12 * i) >= rva(12 * (i - 1) + 4)),
                "ascending and disjoint"
            );
            // The DLL exports nothing (no `.edata`) and imports nothing (no `.idata`).
            assert!(file.section_by_name(".edata").is_none());
            assert!(file.section_by_name(".idata").is_none());
        } else {
            let hdr = file
                .section_by_name(".eh_frame_hdr")
                .expect(".eh_frame_hdr");
            let d = hdr.data().unwrap();
            // version 1; eh_frame_ptr pcrel|sdata4, fde_count udata4, table datarel|sdata4.
            assert_eq!(&d[..4], &[1, 0x1b, 0x03, 0x3b], "{target:?}");
            let fdes = u32::from_le_bytes(d[8..12].try_into().unwrap()) as usize;
            assert_eq!(
                fdes, n,
                "{target:?}: one FDE per function in the search table"
            );
            // The search table: each FDE's initial location, ascending, is a function's start.
            let starts: BTreeSet<u64> = offsets.iter().map(|o| text.address() + o).collect();
            for k in 0..fdes {
                let at = 12 + 8 * k;
                let rel = i32::from_le_bytes(d[at..at + 4].try_into().unwrap());
                let pc = hdr.address().wrapping_add_signed(i64::from(rel));
                assert!(starts.contains(&pc), "{target:?}: FDE {k} at {pc:#x}");
            }
            assert_eq!(
                file.dynamic_symbols()
                    .filter(|s| s.is_global() && !s.is_undefined())
                    .count(),
                0,
                "{target:?}: hidden exports"
            );
        }
    }
}

// ---- Linux: emit, link, load, run ----

#[cfg(all(
    target_os = "linux",
    any(target_arch = "x86_64", target_arch = "aarch64")
))]
mod linux {
    use std::ffi::{CStr, CString};
    use std::os::unix::ffi::OsStrExt;
    use std::path::{Path, PathBuf};
    use std::process::Command;
    use std::sync::atomic::{AtomicUsize, Ordering};

    use colibri_rt_abi::{
        FAULT_BOUNDS, FAULT_CONVERT, FAULT_DIV_ZERO, FAULT_NONE, FAULT_OVERFLOW, FAULT_SHIM_PANIC,
        IoBlock,
    };

    use super::super::tests::{Arg, Harness, Outcome, contents};
    use super::super::tests_buf::bf64_plain;
    use super::*;

    const HOST: Target = if cfg!(target_arch = "x86_64") {
        Target::X86_64LinuxGnu
    } else {
        Target::Aarch64LinuxGnu
    };

    /// A directory of the test's own, removed when it goes.
    struct Dir(PathBuf);

    impl Dir {
        fn new() -> Dir {
            static N: AtomicUsize = AtomicUsize::new(0);
            let d = std::env::temp_dir().join(format!(
                "colibri-obj-{}-{}",
                std::process::id(),
                N.fetch_add(1, Ordering::Relaxed)
            ));
            std::fs::create_dir_all(&d).expect("a directory of its own");
            Dir(d)
        }
    }

    impl Drop for Dir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    /// The C compiler that links for the host target: `COLIBRI_TEST_CC` if set (a cross
    /// compiler when the tests run under an emulator), else `cc`. `None` if there is none, which
    /// skips the end-to-end tests with a message, except in CI (the variable `CI` is set), where
    /// a missing linker is a failure: the end-to-end tests must have run there.
    fn linker() -> Option<String> {
        let cc = std::env::var("COLIBRI_TEST_CC").unwrap_or_else(|_| "cc".to_string());
        if Command::new(&cc).arg("--version").output().is_ok() {
            return Some(cc);
        }
        assert!(
            std::env::var_os("CI").is_none(),
            "no system linker (`{cc}`): CI must run the end-to-end tests of objects"
        );
        eprintln!(
            "SKIPPED: no system linker (`{cc}`) on this machine: the end-to-end test needs one"
        );
        None
    }

    /// The link of a plugin library: shared, nothing else (no start files, no C library), an
    /// undefined symbol is an error (`--no-undefined`, `-z defs`), and so is a relocation of a
    /// read-only section (`-z text`, the default of `lld`, the linker of Rust's own cdylibs on
    /// Linux): the object must be position independent.
    const LINK_ARGS: [&str; 6] = [
        "-shared",
        "-nostdlib",
        "-Wl,--no-undefined",
        "-Wl,-z,defs",
        "-Wl,-z,text",
        "-o",
    ];

    /// Links `obj` into a shared library with the [`linker`] and [`LINK_ARGS`]. `None` if there
    /// is no linker.
    fn link(obj: &[u8], dir: &Dir) -> Option<PathBuf> {
        let cc = linker()?;
        let (o, so) = (dir.0.join("plugin.o"), dir.0.join("plugin.so"));
        std::fs::write(&o, obj).unwrap();
        let out = Command::new(&cc)
            .args(LINK_ARGS)
            .arg(&so)
            .arg(&o)
            .output()
            .expect("the linker runs");
        assert!(
            out.status.success(),
            "the link failed:\n{}",
            String::from_utf8_lossy(&out.stderr)
        );
        Some(so)
    }

    /// `dlopen`, through `libc`.
    struct Lib(*mut libc::c_void);

    impl Lib {
        fn open(path: &Path) -> Lib {
            let c = CString::new(path.as_os_str().as_bytes()).unwrap();
            // SAFETY: `c` is a NUL-terminated path; the library has no constructors (it holds
            // compiled functions and data only).
            let h = unsafe { libc::dlopen(c.as_ptr(), libc::RTLD_NOW | libc::RTLD_LOCAL) };
            if h.is_null() {
                // SAFETY: `dlerror` returns a NUL-terminated message or null.
                let m = unsafe {
                    let e = libc::dlerror();
                    if e.is_null() {
                        String::new()
                    } else {
                        CStr::from_ptr(e).to_string_lossy().into_owned()
                    }
                };
                panic!("dlopen: {m}");
            }
            Lib(h)
        }

        fn sym(&self, name: &str) -> Option<*const u8> {
            let c = CString::new(name).unwrap();
            // SAFETY: `self.0` is a live handle and `c` a NUL-terminated name.
            let p = unsafe { libc::dlsym(self.0, c.as_ptr()) };
            (!p.is_null()).then_some(p.cast::<u8>())
        }
    }

    impl Drop for Lib {
        fn drop(&mut self) {
            // SAFETY: the handle came from `dlopen` and is closed once; no code of the library
            // runs after the test's calls return.
            unsafe { libc::dlclose(self.0) };
        }
    }

    const E2E: &str = r#"
class Acc { total: float, n: int, xs: List[float] }
fn acc() -> Acc { return Acc { total: 1.5, n: 0, xs: [1.0, 2.0, 3.0] } }
impl Acc {
    fn add(self, x: float) -> float {
        self.total += x
        self.n += 1
        return self.total
    }
}
fn f_div(a: int, b: int) -> int { return a / b }
fn f_add(a: int, b: int) -> int { return a + b }
fn f_math(x: float) -> float { return x.sin() + x.floor() * x.sqrt() + x.ceil().min(x.round()) }
fn f_acc(a: Acc, x: float) -> float { return a.add(x) * 2.0 }
fn f_idx(a: Acc, i: int) -> float { return a.xs[i] }
fn f_gain(b: Buffer[float], g: float) { for i in 0..b.len() { b[i] = b[i] * g } }
fn f_chain(a: Acc, i: int, x: float) -> float { return a.add(x) + f_idx(a, i) }
"#;
    const ROOTS: [&str; 7] = [
        "f_div", "f_add", "f_math", "f_acc", "f_idx", "f_gain", "f_chain",
    ];

    fn bytes_of(b: &std::rc::Rc<colibri_core::buf::BufObj>) -> Vec<u8> {
        let [ptr, len, _] = super::super::harness::view_words(b);
        // SAFETY: the buffer is alive and holds `len` 8-byte elements at `ptr`.
        unsafe { std::slice::from_raw_parts(ptr as *const u8, len as usize * 8).to_vec() }
    }

    fn floats() -> Vec<f64> {
        vec![
            0.0,
            -0.0,
            1.0,
            -2.5,
            0.5,
            2.5,
            1e300,
            -1e300,
            f64::INFINITY,
            f64::NEG_INFINITY,
            f64::NAN,
            f64::from_bits(0x7ff8_0000_0000_0001),
            5e-324,
            4503599627370496.5,
        ]
    }

    /// Runs `name` three ways on three equal states (the interpreter, the in-process module,
    /// the linked object's code) and requires the same result bit for bit and the same fault, in
    /// the same function on the same line; a fault of the object's code names a function of the
    /// record and a line from its table.
    fn check3(
        h: &mut Harness,
        view: &ObjectView<'_>,
        name: &str,
        make: &dyn Fn(&mut Harness) -> Vec<Arg>,
    ) -> Outcome {
        let (a, b, c) = (make(h), make(h), make(h));
        let want = h.interpret(name, &a);
        let (jit, _) = h.run_compiled(name, &b);
        let id = h.fn_id(name).0;
        let code = view.function(id).expect("the record").code;
        assert_ne!(code, 0, "the linker filled the slot of {name}");
        let (got, io): (Outcome, IoBlock) = h.run_compiled_at(name, &c, Some(code as *const u8));
        assert_eq!(jit, want, "{name}: the in-process module");
        assert_eq!(got, want, "{name}: the linked object");
        for (x, y) in b.iter().zip(&c) {
            if let (Arg::Ref(x), Arg::Ref(y)) = (x, y) {
                assert_eq!(contents(x), contents(y), "{name}: what the two hold");
            }
            if let (Arg::Buf(x), Arg::Buf(y)) = (x, y) {
                assert_eq!(bytes_of(x), bytes_of(y), "{name}: the buffers");
            }
        }
        if let Outcome::Fault(f) = &got {
            assert_eq!(io.fault.code, f.code);
            let r = view
                .function(io.fault.fn_id)
                .expect("the faulting function");
            assert_eq!(r.name, f.function);
            assert!(
                r.lines().any(|l| l == io.fault.line),
                "line {} is one of the fault sites of {}: {:?}",
                io.fault.line,
                r.name,
                r.lines().collect::<Vec<_>>()
            );
        } else {
            assert_eq!(io.fault.code, FAULT_NONE);
        }
        got
    }

    #[test]
    fn a_linked_object_runs_the_entries_as_the_interpreter_and_the_module_do() {
        let mut h = Harness::new(E2E, &ROOTS);
        let e = emit(&h, HOST, &ROOTS, Exports::Dynamic);
        let dir = Dir::new();
        let Some(so) = link(&e.bytes, &dir) else {
            return;
        };
        let lib = Lib::open(&so);

        // The library exports the four symbols of the record and nothing else, and needs
        // nothing: the dynamic symbol table, read back from the file the linker wrote.
        let file_bytes = std::fs::read(&so).unwrap();
        let file = object::File::parse(&*file_bytes).unwrap();
        // (The global ones: GNU ld for aarch64 also puts a local section symbol there.)
        let defined: BTreeSet<String> = file
            .dynamic_symbols()
            .filter(|s| s.is_global() && !s.is_undefined())
            .map(|s| s.name().unwrap().to_string())
            .collect();
        assert_eq!(
            defined,
            EXPORTED_SYMBOLS
                .iter()
                .map(|s| s.to_string())
                .collect::<BTreeSet<_>>()
        );
        assert_eq!(
            file.dynamic_symbols().filter(|s| s.is_undefined()).count(),
            0,
            "the library imports nothing"
        );

        // The record, from the address of the symbol, as the Rust layer reads it.
        let p = lib.sym(SYM_OBJECT).expect("colibri_object is exported");
        // SAFETY: `p` is the address of the record of the library `lib`, which stays loaded
        // until the end of the test.
        let view = unsafe { ObjectView::from_ptr(p) }.expect("the record parses");
        assert_eq!(view.program_hash(), &e.program_hash);

        // The layout: the hash symbol, the numbers, and the runtime's own.
        let lh = lib.sym(SYM_LAYOUT_HASH).expect("colibri_layout_hash");
        // SAFETY: the symbol is an 8-byte data object.
        let hash = u64::from_le_bytes(
            unsafe { std::slice::from_raw_parts(lh, 8) }
                .try_into()
                .unwrap(),
        );
        let running = contract_layout().unwrap();
        assert_eq!(hash, running.hash());
        assert_eq!(hash, view.layout_hash());
        let recorded = Layout::from_bytes(view.layout_bytes()).unwrap();
        recorded.compare_with_hash(hash, &running).unwrap();
        // `colibri_layout` is the same bytes as the record's copy.
        let lp = lib.sym("colibri_layout").expect("colibri_layout");
        // SAFETY: the symbol is `layout_bytes().len()` bytes of data.
        let lbytes = unsafe { std::slice::from_raw_parts(lp, view.layout_bytes().len()) };
        assert_eq!(lbytes, view.layout_bytes());

        // The entries are found through the table and nowhere else: no function is exported.
        for (i, n) in ROOTS.iter().enumerate() {
            assert!(lib.sym(&super::super::symbol_of(h.fn_id(n), n)).is_none());
            let ent = view
                .entry(0x1000 + i as u64, 1 + i as u32)
                .expect("an entry");
            assert_eq!(ent.fn_id, h.fn_id(n).0);
            assert_eq!(view.function(ent.fn_id).unwrap().name, *n);
        }

        // Integers: results and the two faults, with their function and line.
        for a in [0i64, 1, -7, i64::MAX, i64::MIN] {
            for b in [0i64, 1, -1, 3, i64::MAX] {
                let ar = [Arg::Int(a), Arg::Int(b)];
                let div = check3(&mut h, &view, "f_div", &|_| ar.to_vec());
                let add = check3(&mut h, &view, "f_add", &|_| ar.to_vec());
                if b == 0 {
                    assert!(matches!(&div, Outcome::Fault(f) if f.code == FAULT_DIV_ZERO));
                }
                if a == i64::MAX && b == 1 {
                    assert!(matches!(&add, Outcome::Fault(f) if f.code == FAULT_OVERFLOW));
                }
            }
        }
        // The fault record names the function and the line of the division.
        let (_, io) = h.run_compiled_at(
            "f_div",
            &[Arg::Int(1), Arg::Int(0)],
            Some(view.function(h.fn_id("f_div").0).unwrap().code as *const u8),
        );
        assert_eq!(io.fault.fn_id, h.fn_id("f_div").0);
        assert_eq!(
            E2E.lines().nth(io.fault.line as usize - 1).map(str::trim),
            Some("fn f_div(a: int, b: int) -> int { return a / b }")
        );
        // Floats: the math and the rounding go through the table, bit for bit.
        for x in floats() {
            check3(&mut h, &view, "f_math", &|_| vec![Arg::Float(x)]);
        }
        // Objects and lists: state, results, and the bounds fault.
        for x in floats() {
            check3(&mut h, &view, "f_acc", &|h| {
                vec![Arg::Ref(h.make("acc")), Arg::Float(x)]
            });
        }
        for i in [0i64, 2, 3, -1, i64::MAX] {
            let r = check3(&mut h, &view, "f_idx", &|h| {
                vec![Arg::Ref(h.make("acc")), Arg::Int(i)]
            });
            assert_eq!(matches!(r, Outcome::Fault(_)), !(0..3).contains(&i), "{i}");
        }
        // A call chain: a callee's fault is the callee's, on the callee's line.
        let r = check3(&mut h, &view, "f_chain", &|h| {
            vec![Arg::Ref(h.make("acc")), Arg::Int(9), Arg::Float(1.0)]
        });
        assert!(matches!(&r, Outcome::Fault(f) if f.function == "f_idx" && f.code == FAULT_BOUNDS));
        check3(&mut h, &view, "f_chain", &|h| {
            vec![Arg::Ref(h.make("acc")), Arg::Int(1), Arg::Float(1.0)]
        });
        // A vector loop over a buffer, of lengths with a tail: the loop of the object is the
        // in-process module's, bit for bit.
        assert!(!h.compiled.vectorized.is_empty());
        for n in [0usize, 1, 3, 4, 5, 17, 64] {
            for g in [0.5, -2.0, f64::NAN, f64::INFINITY] {
                check3(&mut h, &view, "f_gain", &|_| {
                    vec![Arg::Buf(bf64_plain(n)), Arg::Float(g)]
                });
            }
        }
    }

    #[test]
    fn a_linked_object_calls_host_shims_through_the_table_and_a_shim_panic_is_a_fault() {
        use super::super::tests::{SHIM_SRC, shims};
        let setup = shims::setup();
        let roots = ["f_scale", "f_bools", "f_halve", "f_top", "f_boom_up"];
        let mut h = Harness::build(&setup, SHIM_SRC, &roots).unwrap_or_else(|e| panic!("{e}"));
        let e = emit(&h, HOST, &roots, Exports::Dynamic);
        let dir = Dir::new();
        let Some(so) = link(&e.bytes, &dir) else {
            return;
        };
        let lib = Lib::open(&so);
        let p = lib.sym(SYM_OBJECT).expect("colibri_object is exported");
        // SAFETY: the record of the loaded library, which outlives the view.
        let view = unsafe { ObjectView::from_ptr(p) }.expect("the record parses");
        // The shims are not symbols of the object: the code calls them through `io.rt`, whose
        // table the test filled (`h.table`), and the library has no import to name them.
        for x in floats() {
            for k in [0i64, 1, -3, 1 << 40] {
                check3(&mut h, &view, "f_scale", &|_| {
                    vec![Arg::Float(x), Arg::Int(k)]
                });
            }
            for b in [false, true] {
                check3(&mut h, &view, "f_bools", &|_| {
                    vec![Arg::Float(x), Arg::Bool(b)]
                });
            }
        }
        for i in [0i64, 1, -1, 7, i64::MAX - 1, i64::MIN] {
            check3(&mut h, &view, "f_halve", &|_| vec![Arg::Int(i)]);
        }
        // A fault written by a shim, two frames down: the function and the line of the call.
        let r = check3(&mut h, &view, "f_top", &|_| vec![Arg::Int(9), Arg::Int(0)]);
        assert!(
            matches!(&r, Outcome::Fault(f) if f.function == "f_div" && f.code == FAULT_DIV_ZERO)
        );
        // A panic inside a shim is caught there: `SHIM_PANIC` with the caller's function and
        // line, and no unwinding through the object's frames.
        let code = view.function(h.fn_id("f_boom_up").0).unwrap().code as *const u8;
        let (out, io) = h.run_compiled_at("f_boom_up", &[Arg::Int(0)], Some(code));
        assert_eq!(out, Outcome::Int(8));
        let (out, io2) = h.run_compiled_at("f_boom_up", &[Arg::Int(5)], Some(code));
        let Outcome::Fault(o) = out else {
            panic!("{out:?}")
        };
        assert_eq!(io.fault.code, FAULT_NONE);
        assert_eq!((o.code, o.function.as_str()), (FAULT_SHIM_PANIC, "f_boom"));
        assert_eq!(io2.fault.code, FAULT_SHIM_PANIC);
        assert!(
            view.function(io2.fault.fn_id)
                .unwrap()
                .lines()
                .any(|l| l == io2.fault.line)
        );
    }

    /// The faults of row 9 from the linked object's code: a budget that runs out, a failed
    /// conversion, a `panic` and an `assert`, with the function and the line of the record, and
    /// the message the `aux` indexes in the object's own table of literals.
    #[test]
    fn a_linked_object_faults_with_the_budget_the_conversions_and_the_messages() {
        let roots = ["run", "again", "quiet", "guard"];
        let mut h = Harness::new(FAULTY, &roots);
        let e = emit(&h, HOST, &roots, Exports::Dynamic);
        let dir = Dir::new();
        let Some(so) = link(&e.bytes, &dir) else {
            return;
        };
        let lib = Lib::open(&so);
        let p = lib.sym(SYM_OBJECT).expect("colibri_object is exported");
        // SAFETY: the record of the loaded library, which outlives the view.
        let view = unsafe { ObjectView::from_ptr(p) }.expect("the record parses");
        assert_eq!(view.literals().collect::<Vec<_>>(), h.compiled.literals);
        let code_of = |h: &Harness, f: &str| view.function(h.fn_id(f).0).unwrap().code as *const u8;
        let line =
            |needle: &str| FAULTY.lines().position(|l| l.contains(needle)).unwrap() as u32 + 1;
        // The three tiers agree on the results and on the faults of the forms of the language.
        for x in [-3i64, 0, 1, 2, 5, 99, 100, 101] {
            for f in ["again", "guard", "quiet"] {
                check3(&mut h, &view, f, &|_| vec![Arg::Int(x)]);
            }
        }
        for n in [0i64, 1, 4] {
            for x in [0.0, -7.9, 3.5, 1e30, f64::NAN] {
                check3(&mut h, &view, "run", &|_| vec![Arg::Int(n), Arg::Float(x)]);
            }
        }
        // A panic and an assert name their message through the table of the library.
        for (f, x, code, at) in [
            (
                "again",
                0i64,
                colibri_rt_abi::FAULT_PANIC,
                line("if x == 0"),
            ),
            (
                "again",
                100,
                colibri_rt_abi::FAULT_ASSERT,
                line("assert(x < 100"),
            ),
            (
                "guard",
                1,
                colibri_rt_abi::FAULT_ASSERT,
                line("assert(x != 1"),
            ),
            ("guard", -2, colibri_rt_abi::FAULT_PANIC, line("if x < 0")),
        ] {
            let (_, io) = h.run_compiled_at(f, &[Arg::Int(x)], Some(code_of(&h, f)));
            assert_eq!((io.fault.code, io.fault.line), (code, at), "{f}({x})");
            let msg = view
                .literal(io.fault.aux as usize)
                .expect("an index of the table");
            let interpreted = h.interpret_message(f, &[Arg::Int(x)]).expect("a panic");
            assert_eq!(msg, interpreted, "{f}({x})");
        }
        // A conversion that fails, and the budget of the loops, from the object's code.
        let (out, io) = h.run_compiled_at(
            "run",
            &[Arg::Int(0), Arg::Float(f64::NAN)],
            Some(code_of(&h, "run")),
        );
        assert!(
            matches!(out, Outcome::Fault(ref o) if o.code == FAULT_CONVERT),
            "{out:?}"
        );
        assert_eq!(io.fault.line, line("int(x)"));
        let call = h.prepare_at(
            "run",
            &[Arg::Int(6), Arg::Float(0.0)],
            Some(code_of(&h, "run")),
        );
        // `while` pays 6; the `for` charges 6 more at its entry; the budget of 11 is one short.
        for (budget, left, fault_line) in [
            (12i64, Some(0i64), 0u32),
            (11, None, line("for j in")),
            (5, None, line("while i < n")),
        ] {
            let mut io = h.new_io();
            io.budget = budget;
            let out = h.run_prepared(&call, &mut io);
            match left {
                Some(left) => {
                    assert_eq!(
                        (io.fault.code, io.budget),
                        (FAULT_NONE, left),
                        "budget {budget}"
                    );
                    assert!(matches!(out, Outcome::Int(_)), "{out:?}");
                }
                None => {
                    assert_eq!(
                        io.fault.code,
                        colibri_rt_abi::FAULT_BUDGET,
                        "budget {budget}"
                    );
                    assert_eq!(io.fault.line, fault_line, "budget {budget}");
                    assert_eq!(io.fault.fn_id, h.fn_id("run").0);
                    assert!(
                        view.function(io.fault.fn_id)
                            .unwrap()
                            .lines()
                            .any(|l| l == io.fault.line)
                    );
                }
            }
        }
    }

    /// The whole path of a plugin without the compiler (design 8.3 and 7.3): the linked
    /// library's record is all the runner has; `activate_record` fills the const table from the
    /// plan, and the library's code reads it, bit for bit as the interpreter does.
    #[test]
    fn a_linked_object_reads_the_const_table_that_activate_record_filled_from_its_record() {
        use super::super::tests_const::{ROOTS, harness};
        use crate::activate::{ActivateOptions, activate_record};
        let mut h = harness();
        let e = emit_for_pack(&h, HOST, &ROOTS, Exports::Dynamic);
        let dir = Dir::new();
        let Some(so) = link(&e.bytes, &dir) else {
            return;
        };
        let lib = Lib::open(&so);
        let p = lib.sym(SYM_OBJECT).expect("colibri_object is exported");
        // SAFETY: `p` is the record of the library, which stays loaded until the test ends.
        let view = unsafe { ObjectView::from_ptr(p) }.expect("the record parses");
        // SAFETY: the record is `total` bytes at `p` (the header's own length field, which
        // `from_ptr` validated); the library stays loaded.
        let blob = unsafe {
            let total =
                u64::from_le_bytes(std::slice::from_raw_parts(p.add(16), 8).try_into().unwrap());
            std::slice::from_raw_parts(p, total as usize)
        };
        let id = h.fn_id("make");
        let root = h
            .machine
            .call(&mut h.fiber, id, Vec::new())
            .expect("make runs");
        let act = activate_record(
            &mut h.machine,
            &mut h.fiber,
            blob,
            &crate::activate::program_id(PACK).expect("a 64-bit target"),
            root,
            ActivateOptions::default(),
        )
        .expect("the record is all the runner needs");
        assert_eq!(act.const_entries().len(), h.compiled.consts.len());
        h.consts = act.const_entries().as_ptr();
        let code = |h: &Harness, n: &str| view.function(h.fn_id(n).0).unwrap().code as *const u8;
        for (n, args) in [
            ("folded_float", vec![]),
            ("folded_int", vec![]),
            ("folded_bool", vec![]),
            ("folded_negz", vec![]),
            ("folded_negz_mul", vec![]),
            ("folded_inf", vec![]),
            ("table_nan", vec![]),
            ("table_nan_value", vec![]),
            ("folded_in_loop", vec![]),
            ("table_int", vec![]),
            ("table_float", vec![Arg::Float(8.0)]),
            ("table_bool", vec![]),
            ("list_sum", vec![]),
            ("list_at", vec![Arg::Int(2)]),
            ("list_at", vec![Arg::Int(3)]),
            ("ids_at", vec![Arg::Int(3)]),
            ("flag_at", vec![Arg::Int(1)]),
            ("nested_at", vec![Arg::Int(1), Arg::Int(0)]),
            ("nested_len", vec![]),
            ("mixed", vec![Arg::Int(1)]),
        ] {
            let want = h.interpret(n, &args);
            let (got, io) = h.run_compiled_at(n, &args, Some(code(&h, n)));
            assert_eq!(got, want, "{n}: the linked object");
            if let Outcome::Fault(f) = &got {
                assert_eq!(io.fault.code, f.code);
            }
        }
        // A write to the copy of a const list is refused in the linked code too.
        let table = act.const_table()[4].clone();
        let (got, _) = h.run_compiled_at(
            "put",
            &[Arg::Ref(table.clone()), Arg::Float(1.0)],
            Some(code(&h, "put")),
        );
        assert!(
            matches!(got, Outcome::Fault(ref f) if f.code == colibri_rt_abi::FAULT_FROZEN_WRITE),
            "{got:?}"
        );
        drop(table);
        h.consts = std::ptr::null();
        act.deactivate(&mut h.machine);
    }

    /// A program of strings for the object path: literals, a `const` string and a `const` list of
    /// strings (read through the const table), a loop over the list.
    const STR_OBJECT: &str = r#"
class P { n: int }
fn make() -> P { return P { n: 0 } }
const NAME = "abc"
const WORDS = ["abc", "", "abcd", "héllo", "ab"]
fn lits(i: int) -> int {
    let mut a = 0
    if "abc" == "abc" { a += 1 }
    if "abc" == "abd" { a += 2 }
    if "abc" != "ab" { a += 4 }
    if "" == "" { a += 8 }
    if "héllo" == "héllo" { a += 16 }
    return a + i
}
fn name_is(i: int) -> int {
    if NAME == "abc" { return i + 1 }
    return i
}
fn word_is_name(i: int) -> int {
    if WORDS[i] == NAME { return 1 }
    return 0
}
fn same_words(i: int, j: int) -> bool { return WORDS[i] == WORDS[j] }
fn count(i: int) -> int {
    let mut c = 0
    for w in WORDS {
        if w == "abc" { c += 1 }
        if w != "" { c += 10 }
    }
    return c + i
}
"#;
    const STR_OBJECT_ROOTS: [&str; 5] = ["lits", "name_is", "word_is_name", "same_words", "count"];

    /// Strings in an object (design 6.2, 7.4.6): every target emits it and passes the gate, its
    /// record says it calls `str_eq` (and a program without strings says it calls nothing), and
    /// the linked library, activated from its record alone and run on a table the host made from
    /// the record without `with_strings`, answers as the interpreter does.
    #[test]
    fn a_linked_object_with_strings_runs_on_the_table_made_from_its_record() {
        use crate::activate::{ActivateOptions, activate_record};
        use colibri_rt_abi::rt::RtTableBuilder;
        use colibri_rt_abi::slot;
        let mut h = Harness::new(STR_OBJECT, &STR_OBJECT_ROOTS);
        // The harness emitted and gated an object for every target; so does this, for the record.
        assert_eq!(h.gated, Target::ALL.len());
        for target in Target::ALL {
            let e = emit(&h, target, &STR_OBJECT_ROOTS, Exports::Hidden);
            let blob = blob_of(&object::File::parse(&*e.bytes).unwrap());
            let view = ObjectView::parse(&blob).unwrap();
            assert!(view.uses_slot(slot::STR_EQ), "{}", target.triple());
            assert!(!view.uses_slot(slot::BUF_FILL), "{}", target.triple());
            assert_eq!(view.slot_mask(), e.compiled.used_slots);
        }
        // A program that compares no string does not name the slot.
        let plain = Harness::new("fn f(i: int) -> int { return i + 1 }\n", &["f"]);
        let e = emit(&plain, HOST, &["f"], Exports::Hidden);
        let blob = blob_of(&object::File::parse(&*e.bytes).unwrap());
        assert_eq!(
            ObjectView::parse(&blob).unwrap().slot_mask(),
            [0; colibri_rt_abi::object::SLOT_MASK_WORDS]
        );
        let e = emit_for_pack(&h, HOST, &STR_OBJECT_ROOTS, Exports::Dynamic);
        let dir = Dir::new();
        let Some(so) = link(&e.bytes, &dir) else {
            return;
        };
        let lib = Lib::open(&so);
        let p = lib.sym(SYM_OBJECT).expect("colibri_object is exported");
        // SAFETY: `p` is the record of the library, which stays loaded until the test ends.
        let view = unsafe { ObjectView::from_ptr(p) }.expect("the record parses");
        // SAFETY: the record is `total_len` bytes at `p` (`from_ptr` validated the field); the
        // library stays loaded.
        let blob = unsafe {
            let total =
                u64::from_le_bytes(std::slice::from_raw_parts(p.add(16), 8).try_into().unwrap());
            std::slice::from_raw_parts(p, total as usize)
        };
        // The host's table: the math and buffer ranges only. The record fills the rest.
        let mut b = RtTableBuilder::new();
        b.with_math().with_buffers();
        b.with_object_shims(&view, &|_| None)
            .expect("the record's own slots are filled");
        let table = b.finish();
        assert!(!table.get(slot::STR_EQ).is_null());
        let id = h.fn_id("make");
        let root = h
            .machine
            .call(&mut h.fiber, id, Vec::new())
            .expect("make runs");
        let act = activate_record(
            &mut h.machine,
            &mut h.fiber,
            blob,
            &crate::activate::program_id(PACK).expect("a 64-bit target"),
            root,
            ActivateOptions::default(),
        )
        .expect("the record is all the runner needs");
        assert_eq!(act.const_entries().len(), h.compiled.consts.len());
        h.consts = act.const_entries().as_ptr();
        let code = |h: &Harness, n: &str| view.function(h.fn_id(n).0).unwrap().code as *const u8;
        let mut cases: Vec<(&str, Vec<Arg>)> = vec![("lits", vec![Arg::Int(100)])];
        cases.push(("name_is", vec![Arg::Int(5)]));
        cases.push(("count", vec![Arg::Int(7)]));
        // Every index of the list (and two past it: the bounds fault), against the `const`.
        for i in -1..=5 {
            cases.push(("word_is_name", vec![Arg::Int(i)]));
            for j in 0..5 {
                cases.push(("same_words", vec![Arg::Int(i), Arg::Int(j)]));
            }
        }
        for (n, args) in cases {
            let want = h.interpret(n, &args);
            let (got, io) = h.run_compiled_on(n, &args, Some(code(&h, n)), Some(table.as_ptr()));
            assert_eq!(got, want, "{n}({args:?}): the linked object");
            if let Outcome::Fault(f) = &got {
                assert_eq!(io.fault.code, f.code);
            }
        }
        // The answers are not all one value: "abc" is found, "abd" is not, a prefix differs.
        assert_eq!(
            h.interpret("lits", &[Arg::Int(0)]),
            Outcome::Int(1 + 4 + 8 + 16)
        );
        h.consts = std::ptr::null();
        act.deactivate(&mut h.machine);
    }

    #[test]
    fn a_plugin_object_with_hidden_exports_has_an_empty_dynamic_symbol_table() {
        let h = Harness::new(E2E, &ROOTS);
        let e = emit(&h, HOST, &ROOTS, Exports::Hidden);
        let dir = Dir::new();
        let Some(so) = link(&e.bytes, &dir) else {
            return;
        };
        let lib = Lib::open(&so);
        for s in EXPORTED_SYMBOLS {
            assert!(lib.sym(s).is_none(), "{s} is hidden");
        }
        let bytes = std::fs::read(&so).unwrap();
        let file = object::File::parse(&*bytes).unwrap();
        assert_eq!(
            file.dynamic_symbols()
                .filter(|s| s.is_global() && !s.is_undefined())
                .count(),
            0
        );
    }

    #[test]
    fn linking_an_object_with_an_undefined_symbol_fails_and_the_gate_said_so_first() {
        // The control of the end-to-end test: the link that `--no-undefined` makes is a second
        // proof of the gate, and it can fail.
        let mut m = raw_module(HOST, &INLINE, &[], true);
        let mut sig = m.make_signature();
        sig.params.push(AbiParam::new(I64));
        sig.returns.push(AbiParam::new(I64));
        let malloc = m.declare_function("malloc", Linkage::Import, &sig).unwrap();
        raw_function(&mut m, "f", Linkage::Export, sig, |b, m| {
            let n = b.block_params(b.current_block().unwrap())[0];
            let callee = m.declare_func_in_func(malloc, b.func);
            let call = b.ins().call(callee, &[n]);
            let r = b.inst_results(call)[0];
            b.ins().return_(&[r]);
        });
        let bytes = m.finish().emit().unwrap();
        assert!(check_object_with(&bytes, &Policy::symbols_only()).is_err());
        let dir = Dir::new();
        let Some(cc) = linker() else {
            return;
        };
        let o = dir.0.join("bad.o");
        std::fs::write(&o, &bytes).unwrap();
        let out = Command::new(&cc)
            .args(LINK_ARGS)
            .arg(dir.0.join("bad.so"))
            .arg(&o)
            .output()
            .unwrap();
        assert!(!out.status.success());
    }

    #[test]
    fn linking_an_object_with_a_text_relocation_fails() {
        // The control of `-z text`: `cranelift-object`'s own `.eh_frame` (an absolute pointer
        // per function, in a read-only section) is refused by the link as by the gate.
        let mut m = raw_module(HOST, &INLINE, &[], true);
        let sig = sig_f64(&m);
        raw_function(&mut m, "f", Linkage::Local, sig, |b, _| {
            let x = b.block_params(b.current_block().unwrap())[0];
            b.ins().return_(&[x]);
        });
        let bytes = m.finish().emit().unwrap();
        assert!(
            !forbidden(&check_object_with(&bytes, &Policy::symbols_only()).unwrap_err()).is_empty()
        );
        let dir = Dir::new();
        let Some(cc) = linker() else {
            return;
        };
        let o = dir.0.join("textrel.o");
        std::fs::write(&o, &bytes).unwrap();
        let out = Command::new(&cc)
            .args(LINK_ARGS)
            .arg(dir.0.join("textrel.so"))
            .arg(&o)
            .output()
            .unwrap();
        assert!(
            !out.status.success(),
            "a text relocation must fail the link"
        );
    }

    /// The return addresses of the frames above the caller, from the C unwinder (the one Rust's
    /// panics use on Linux), which reads the `.eh_frame` of each library.
    static TRACE: std::sync::Mutex<Vec<usize>> = std::sync::Mutex::new(Vec::new());

    #[allow(non_camel_case_types)]
    type _Unwind_Trace_Fn =
        extern "C" fn(ctx: *mut libc::c_void, arg: *mut libc::c_void) -> libc::c_int;

    unsafe extern "C" {
        fn _Unwind_Backtrace(trace: _Unwind_Trace_Fn, arg: *mut libc::c_void) -> libc::c_int;
        fn _Unwind_GetIP(ctx: *mut libc::c_void) -> usize;
    }

    extern "C" fn record_frame(ctx: *mut libc::c_void, arg: *mut libc::c_void) -> libc::c_int {
        // SAFETY: `arg` is the `Vec` that `div_traced` passes, and `ctx` the unwinder's.
        let ips = unsafe { &mut *arg.cast::<Vec<usize>>() };
        // SAFETY: `ctx` is the context the unwinder passes to its callback.
        ips.push(unsafe { _Unwind_GetIP(ctx) });
        0 // _URC_NO_REASON: go on
    }

    /// The test's `div_checked`: records the stack as the unwinder sees it, then divides.
    extern "C" fn div_traced(_io: *mut IoBlock, a: i64, b: i64) -> i64 {
        let mut ips: Vec<usize> = Vec::with_capacity(256);
        // SAFETY: the callback and its argument are as `_Unwind_Backtrace` requires.
        unsafe { _Unwind_Backtrace(record_frame, (&raw mut ips).cast()) };
        *TRACE.lock().unwrap() = ips;
        if b == 0 { 0 } else { a.wrapping_div(b) }
    }

    #[test]
    fn the_unwinder_walks_through_the_frames_of_a_linked_object() {
        // Without inlining the three frames of the chain are there; with it (the default) the
        // chain is one function, and the unwinder passes through that frame all the same.
        for inline in [0, super::super::INLINE_MAX] {
            let want: &[&str] = if inline == 0 {
                &["f_div", "f_mid", "f_top"]
            } else {
                &["f_top"]
            };
            unwinder_walks(inline, want);
        }
    }

    fn unwinder_walks(inline: u16, want: &[&str]) {
        // `f_top` calls `f_mid` calls `f_div` calls the host's `div_checked`, which asks the C
        // unwinder for the stack: it must pass through the three frames of the library (their
        // FDEs in `.eh_frame`, found through the library's `.eh_frame_hdr`) into the test's own,
        // as a host's crash handler, a profiler or a panic would (design 9.4.3).
        use super::super::tests::{SHIM_SRC, shims};
        let mut setup = shims::setup();
        setup.options.inline = inline;
        for (name, s) in &mut setup.shims {
            if *name == "div_checked" {
                s.ptr = div_traced as *const ();
            }
        }
        let roots = ["f_top"];
        let h = Harness::build(&setup, SHIM_SRC, &roots).unwrap_or_else(|e| panic!("{e}"));
        let e = emit_with_options(
            &h,
            HOST,
            &roots,
            Exports::Dynamic,
            PACK,
            setup.options.clone(),
        );
        assert_eq!(e.compiled.inlined.is_empty(), inline == 0);
        let dir = Dir::new();
        let Some(so) = link(&e.bytes, &dir) else {
            return;
        };
        let lib = Lib::open(&so);
        let p = lib.sym(SYM_OBJECT).expect("colibri_object is exported");
        // SAFETY: the record of the loaded library, which outlives the view.
        let view = unsafe { ObjectView::from_ptr(p) }.expect("the record parses");
        // The code of each function of the library, from the record and the compiler's sizes.
        let ranges: Vec<(String, std::ops::Range<usize>)> = e
            .compiled
            .code
            .iter()
            .map(|c| {
                let r = view.function(c.fn_id.0).unwrap();
                let at = r.code as usize;
                (r.name.to_string(), at..at + c.size as usize)
            })
            .collect();
        let code = view.function(h.fn_id("f_top").0).unwrap().code as *const u8;
        let (out, _) = h.run_compiled_at("f_top", &[Arg::Int(9), Arg::Int(3)], Some(code));
        assert_eq!(out, Outcome::Int((9 / 3 + 1) * 2 + 5));
        let ips = std::mem::take(&mut *TRACE.lock().unwrap());
        // A return address is one past the call: the frame is the function that holds ip - 1.
        let frames: Vec<Option<&str>> = ips
            .iter()
            .map(|ip| {
                ranges
                    .iter()
                    .find(|(_, r)| r.contains(&ip.wrapping_sub(1)))
                    .map(|(n, _)| n.as_str())
            })
            .collect();
        let ours: Vec<&str> = frames.iter().flatten().copied().collect();
        assert_eq!(ours, want, "inline {inline}: {frames:?}");
        let last = frames.iter().rposition(Option::is_some).unwrap();
        assert!(
            frames.len() > last + 2,
            "the unwinder went on past the library into the test: {frames:?}"
        );
    }
}

/// The record's shim table (format 5) is the compiler's shims, by number, with the signatures the
/// code calls: a host that is not `colibri` fills its table from it by name and gets the table
/// the compiler meant (the slots of `build_table`), `activate` checks the host's shims against
/// it, and the program hash covers it.
#[test]
fn the_record_names_the_host_shims_and_the_hash_covers_them() {
    use super::tests::{SHIM_SRC, shims};
    use colibri_rt_abi::RtShim;
    use colibri_rt_abi::rt::RtTableBuilder;
    let setup = shims::setup();
    let roots = ["f_scale", "f_bools", "f_halve", "f_top", "f_boom_up"];
    let h = Harness::build(&setup, SHIM_SRC, &roots).unwrap_or_else(|e| panic!("{e}"));
    let entries: Vec<EntrySpec> = roots
        .iter()
        .enumerate()
        .map(|(i, n)| EntrySpec {
            key: 0,
            role: 1 + i as u32,
            root: h.fn_id(n),
        })
        .collect();
    let shim_of = |name: &str| -> Option<RtShim> {
        let short = name.strip_prefix("host.")?;
        setup
            .shims
            .iter()
            .find(|(n, _)| *n == short)
            .map(|(_, s)| *s)
    };
    for target in Target::ALL {
        let e = emit_object(&h.program, &ObjectSpec::new(target, PACK, &entries), &|s| {
            line_in(&h.sources, s)
        })
        .unwrap();
        let blob = blob_of(&object::File::parse(&*e.bytes).unwrap());
        let v = ObjectView::parse(&blob).unwrap();
        let named: Vec<(
            u32,
            String,
            Vec<colibri_rt_abi::ShimTy>,
            colibri_rt_abi::ShimTy,
        )> = v
            .shims()
            .map(|s| (s.slot(), s.name.to_string(), s.params().collect(), s.ret))
            .collect();
        let compiled: Vec<_> = e
            .compiled
            .shims
            .iter()
            .map(|s| (s.slot, s.name.clone(), s.params.clone(), s.ret))
            .collect();
        assert_eq!(named, compiled);
        assert_eq!(v.shim_count(), 7, "{named:?}");
        // The table from the record holds what the compiler's own table holds, slot for slot.
        let mut b = RtTableBuilder::new();
        b.with_math().with_buffers().with_strings();
        b.with_object_shims(&v, &shim_of).unwrap();
        let from_record = b.finish();
        let own = super::build_table(&e.compiled, &shim_of).unwrap();
        assert_eq!(from_record.len(), own.len());
        for slot in 0..own.len() as u32 {
            assert_eq!(from_record.get(slot), own.get(slot), "slot {slot}");
        }
        assert_eq!(v.check_shims(&shim_of), Ok(()));
        // The hash is of the pack, the version, the options and this shim table.
        assert_eq!(v.program_hash(), &e.program_hash);
        let id = crate::activate::program_id(PACK).unwrap();
        assert_eq!(v.check_program(&id, false), Ok(()));
        assert_ne!(
            e.program_hash,
            Options::default()
                .program_hash(PACK, crate::activate::VERSION, &[0; 4])
                .unwrap(),
            "the shims are in the hash"
        );
    }
}

/// One program text, two host interfaces that both check it: the host function's result is
/// dropped, so `-> int` and `-> bool` both do. The pack (the program's sources) is the same; the
/// shim tables differ, and so do the hashes (two builds against two interfaces are two programs).
/// A runner recomputes the hash from the record's own table, so what refuses a host of the other
/// interface is the shim check, which the hash makes sure is made against the build's table.
#[test]
fn the_same_program_against_another_interface_has_another_hash() {
    use super::tests::Setup;
    use colibri_rt_abi::{IoBlock, RtShim, ShimTy};
    extern "C" fn tick(_io: *mut IoBlock) -> i64 {
        1
    }
    let src = "@realtime\nfn g() -> int {\n    tick()\n    return 1\n}\n";
    let emitted = |ret: &str, ty: ShimTy| {
        let setup = Setup {
            host: Some(super::harness::host_env(&format!(
                "@realtime fn tick() -> {ret}\n"
            ))),
            shims: vec![(
                "tick",
                RtShim {
                    ptr: tick as *const (),
                    params: &[],
                    ret: ty,
                },
            )],
            ..Setup::default()
        };
        let h = Harness::build(&setup, src, &["g"]).unwrap_or_else(|e| panic!("{e}"));
        let entries = [EntrySpec {
            key: 0,
            role: 1,
            root: h.fn_id("g"),
        }];
        emit_object(
            &h.program,
            &ObjectSpec::new(Target::X86_64LinuxGnu, PACK, &entries),
            &|s| line_in(&h.sources, s),
        )
        .unwrap()
    };
    let (int, boolean) = (emitted("int", ShimTy::Int), emitted("bool", ShimTy::Bool));
    assert_eq!(int.compiled.shims[0].ret, ShimTy::Int);
    assert_eq!(boolean.compiled.shims[0].ret, ShimTy::Bool);
    assert_ne!(int.program_hash, boolean.program_hash);
    let blob = blob_of(&object::File::parse(&*int.bytes).unwrap());
    let v = ObjectView::parse(&blob).unwrap();
    // A runner of the same pack recomputes the int object's own hash from its record...
    let id = crate::activate::program_id(PACK).unwrap();
    assert_eq!(v.check_program(&id, false), Ok(()));
    // ...and a host whose shim is the other interface's is refused by the shim check.
    let other = |_: &str| {
        Some(RtShim {
            ptr: tick as *const (),
            params: &[],
            ret: ShimTy::Bool,
        })
    };
    assert!(matches!(
        v.check_shims(&other),
        Err(colibri_rt_abi::object::ShimMismatch::Signature { .. })
    ));
}

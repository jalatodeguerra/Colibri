//! Object emission (real-time design 7.2 and 7.7; plan row 11): the compiled call graph of a
//! program as the bytes of one object file for a target, ready for the system linker.
//!
//! # What an object holds
//!
//! * One function per source function of the call graph, `extern "C"` (the C calling convention
//!   of the target: System V, or Windows x64 for COFF), `io: *mut IoBlock` first. Every function
//!   is a **local** symbol named [`symbol_of`] (`colibri_f<FnId>_<name>`): nothing of the code is
//!   exported, the code is reached through the record below.
//! * The record `colibri_object` ([`colibri_rt_abi::object`] has its format and the reader): the
//!   layout numbers, the program hash, the entry table, and for every function its name, the
//!   source lines of its fault sites, its frame size and the address of its code; the table of
//!   the messages of `panic` and `assert` (the `aux` of those faults indexes it); and the shim
//!   table, the host function of each host slot of the table with its signature.
//! * Three symbols for tools that read the object without parsing the record: `colibri_layout`
//!   (the layout numbers the code was compiled against, as `Layout::to_bytes` encodes them),
//!   `colibri_layout_hash` (a little-endian `u64`) and `colibri_program_hash`.
//!
//! The four data symbols are the object's only global symbols ([`Exports`] says whether they are
//! visible outside the linked image or only inside it). The gate ([`super::gate`]) checks that
//! the object has no undefined symbol, that every relocation is against a symbol of the object,
//! that nothing else is global, and that the unwind sections are there.
//!
//! # Per target
//!
//! | target | format | call convention | unwind |
//! |---|---|---|---|
//! | `x86_64-unknown-linux-gnu` | ELF | System V | `.eh_frame` |
//! | `aarch64-unknown-linux-gnu` | ELF | AAPCS64 | `.eh_frame` |
//! | `x86_64-pc-windows-msvc` | COFF | Windows x64 | `.pdata` and `.xdata` |
//!
//! The unwind sections are written here from Cranelift's unwind info of each function, not by
//! `cranelift-object`: its `.eh_frame` encodes the address of each function as an absolute
//! pointer (`DW_EH_PE_absptr`, an `R_X86_64_64` or `R_AARCH64_ABS64` in a read-only section),
//! which is a text relocation in a shared library (a link with `-z text`, the default of `lld`,
//! refuses it), and it writes no `.pdata`/`.xdata` for COFF. Ours encodes them PC-relative
//! (`DW_EH_PE_pcrel | DW_EH_PE_sdata4`, an `R_X86_64_PC32` or `R_AARCH64_PREL32`), as a C compiler
//! does for `-fPIC`.
//!
//! All three: position independent code, `enable_probestack` with the `inline` strategy (no probe
//! function to call, 7.4.5), frame pointers kept, SSE2 only on x86-64 (no ISA extension is
//! enabled, so a rounding instruction that needs SSE4.1 is a table call, never a libcall), the
//! default flags of the compiler otherwise. The COFF object is checked structurally here (sections,
//! symbols, relocations, the unwind tables against the code sizes); running it needs a real
//! Windows (milestone M4). Mach-O is later: [`Target`] has no Apple member.
//!
//! The layout numbers recorded are those of the running binary (the compiler's host), as the
//! compiler bakes them in; the targets are 64-bit little-endian like every host the compiler runs
//! on, and `activate` compares them with the plugin's own anyway.

use std::collections::BTreeMap;

use cranelift_codegen::gimli;
use cranelift_codegen::isa::{self, unwind::UnwindInfo};
use cranelift_codegen::settings::{self, Configurable};
use cranelift_module::{DataDescription, Linkage, Module};
use cranelift_object::{ObjectBuilder, ObjectModule};
use object::write::{Relocation, SectionId, StandardSection, Symbol, SymbolId, SymbolSection};
use object::{
    RelocationEncoding, RelocationFlags, RelocationKind, SectionKind, SymbolFlags, SymbolKind,
    SymbolScope,
};

use colibri_check::hir::{FnId, Program};
use colibri_rt_abi::object::{
    BlobFn, BlobParts, Entry, PROGRAM_HASH_LEN, SYM_LAYOUT, SYM_LAYOUT_HASH, SYM_OBJECT,
    SYM_PROGRAM_HASH, build_blob,
};
use colibri_syntax::Span;

use super::gate::{self, ObjectReport};
use super::{Compiled, Error, Options, REQUIRED_FLAGS, compile_with, contract_layout};
use crate::activate::Plan;

/// The targets an object is emitted for.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum Target {
    /// ELF, System V, the SSE2 baseline.
    X86_64LinuxGnu,
    /// ELF, AAPCS64.
    Aarch64LinuxGnu,
    /// COFF, Windows x64. Emitted and checked structurally; validated on Windows in M4.
    X86_64WindowsMsvc,
}

impl Target {
    pub const ALL: [Target; 3] = [
        Target::X86_64LinuxGnu,
        Target::Aarch64LinuxGnu,
        Target::X86_64WindowsMsvc,
    ];

    /// The target triple.
    pub fn triple(self) -> &'static str {
        match self {
            Target::X86_64LinuxGnu => "x86_64-unknown-linux-gnu",
            Target::Aarch64LinuxGnu => "aarch64-unknown-linux-gnu",
            Target::X86_64WindowsMsvc => "x86_64-pc-windows-msvc",
        }
    }

    /// The target of a triple, if it is one of [`Target::ALL`].
    pub fn from_triple(triple: &str) -> Option<Target> {
        Target::ALL.into_iter().find(|t| t.triple() == triple)
    }

    /// Whether the object is COFF (Windows x64 call convention, `.pdata`/`.xdata`).
    pub fn is_coff(self) -> bool {
        self == Target::X86_64WindowsMsvc
    }
}

/// Whether the object's four data symbols are visible outside the image that links it (ELF; a
/// COFF object has no visibility, and a DLL exports only what an `/EXPORT` or a `.def` file names,
/// so on COFF the two are the same object).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Exports {
    /// Hidden: global for the linker, so that the Rust layer of the plugin can name them, and
    /// not in the dynamic symbol table of the library (the default of a plugin).
    Hidden,
    /// Default visibility: in the dynamic symbol table of a shared library, so that `dlsym`
    /// finds them (what a test, or a C embedder, uses).
    Dynamic,
}

/// An entry of the program that the embedder calls: `key` and `role` are the embedder's (for a
/// processor interface the host package declares: the class's `TypeId` and the role `process` or
/// `reset`), `root` is the function the entry stands for, and is compiled with everything it calls.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct EntrySpec {
    pub key: u64,
    pub role: u32,
    pub root: FnId,
}

/// What to emit.
#[derive(Clone, Debug)]
pub struct ObjectSpec<'a> {
    pub target: Target,
    /// The bytes of the pack the program hash covers (design 7.2; `Pack::program_bytes` of
    /// `colibri-pack`): [`emit_object`] computes the hash from them, `version`, the options and
    /// the shim table of the code it compiled ([`Options::program_hash`]), and records it.
    pub pack: &'a [u8],
    /// The `colibri` version the hash covers: [`crate::activate::VERSION`] by default.
    pub version: &'a str,
    pub entries: &'a [EntrySpec],
    /// Functions to compile besides the entries' roots (and what they call).
    pub extra_roots: &'a [FnId],
    pub exports: Exports,
    /// The options of the compiler; `function_linkage` and `capture_unwind` are set by
    /// [`emit_object`].
    pub options: Options,
}

impl<'a> ObjectSpec<'a> {
    /// A spec with the default options, this `colibri`'s version, hidden exports, no extra roots.
    pub fn new(target: Target, pack: &'a [u8], entries: &'a [EntrySpec]) -> Self {
        ObjectSpec {
            target,
            pack,
            version: crate::activate::VERSION,
            entries,
            extra_roots: &[],
            exports: Exports::Hidden,
            options: Options::default(),
        }
    }
}

/// An object that passed the gate.
#[derive(Debug)]
pub struct Emitted {
    /// The bytes of the object file.
    pub bytes: Vec<u8>,
    /// What the compiler made (the `FuncId`s in it belong to the module that was dropped).
    pub compiled: Compiled,
    /// The hash of the layout numbers the object records.
    pub layout_hash: u64,
    /// The program hash the object records (and exports as `colibri_program_hash`).
    pub program_hash: [u8; PROGRAM_HASH_LEN],
    /// What the gate found.
    pub report: ObjectReport,
}

/// The ISA of a target with the flags of the object (see the module documentation).
pub(super) fn isa_for(target: Target) -> Result<std::sync::Arc<dyn isa::TargetIsa>, Error> {
    let backend = |e: &dyn std::fmt::Display| Error::Backend(format!("{}: {e}", target.triple()));
    let mut shared = settings::builder();
    for (name, value) in [
        ("opt_level", "speed"),
        ("enable_verifier", "true"),
        ("preserve_frame_pointers", "true"),
        ("is_pic", "true"),
        ("unwind_info", "true"),
    ]
    .into_iter()
    .chain(REQUIRED_FLAGS)
    {
        shared.set(name, value).map_err(|e| backend(&e))?;
    }
    isa::lookup_by_name(target.triple())
        .map_err(|e| backend(&e))?
        .finish(settings::Flags::new(shared))
        .map_err(|e| backend(&e))
}

fn data(
    module: &mut ObjectModule,
    name: &str,
    linkage: Linkage,
    bytes: &[u8],
    align: u64,
    funcs: &[(usize, cranelift_module::FuncId)],
) -> Result<(), Error> {
    let id = module
        .declare_data(name, linkage, false, false)
        .map_err(|e| Error::Backend(e.to_string()))?;
    let mut desc = DataDescription::new();
    desc.define(bytes.to_vec().into_boxed_slice());
    desc.set_align(align);
    for (offset, func) in funcs {
        let r = module.declare_func_in_data(*func, &mut desc);
        desc.write_function_addr(u32::try_from(*offset).expect("an offset of the record"), r);
    }
    module
        .define_data(id, &desc)
        .map_err(|e| Error::Backend(e.to_string()))
}

/// Compiles the call graph of `spec` into an object for `spec.target`, and checks it with the
/// gate: an object that comes back has no undefined symbol and its tables are what the compiler
/// made.
///
/// `line_of` is as in [`compile_with`]. Every entry's root, and every function it calls, is in
/// the object; a program with no entry and no extra root is an error.
pub fn emit_object(
    prog: &Program,
    spec: &ObjectSpec<'_>,
    line_of: &dyn Fn(Span) -> u32,
) -> Result<Emitted, Error> {
    let mut roots: Vec<FnId> = spec
        .entries
        .iter()
        .map(|e| e.root)
        .chain(spec.extra_roots.iter().copied())
        .collect();
    roots.sort();
    roots.dedup();
    if roots.is_empty() {
        return Err(Error::Backend(
            "an object needs at least one entry or root".into(),
        ));
    }
    let isa = isa_for(spec.target)?;
    // The unwind sections are written below, from the unwind info `compile_with` captures (the
    // module documentation says why not by `cranelift-object`).
    let builder = ObjectBuilder::new(
        isa.clone(),
        "colibri",
        cranelift_module::default_libcall_names(),
    )
    .map_err(|e| Error::Backend(e.to_string()))?;
    let mut module = ObjectModule::new(builder);
    let options = Options {
        function_linkage: Linkage::Local,
        capture_unwind: true,
        ..spec.options.clone()
    };
    let compiled = compile_with(&mut module, prog, &roots, line_of, &options)?;

    // The record: the numbers, the tables, the code slots the relocations fill.
    let layout = contract_layout().map_err(|e| Error::Layout(e.to_string()))?;
    let layout_bytes = layout.to_bytes();
    let layout_hash = layout.hash();
    let mut lines: BTreeMap<u32, Vec<u32>> = BTreeMap::new();
    for (f, l) in &compiled.fault_lines {
        lines.entry(*f).or_default().push(*l);
    }
    let frames: BTreeMap<u32, u64> = compiled
        .stack
        .frames
        .iter()
        .map(|(f, b)| (f.0, *b))
        .collect();
    let fns: Vec<BlobFn> = compiled
        .functions
        .iter()
        .map(|l| BlobFn {
            fn_id: l.fn_id.0,
            name: l.name.clone(),
            lines: lines.remove(&l.fn_id.0).unwrap_or_default(),
            frame: u32::try_from(frames[&l.fn_id.0]).unwrap_or(u32::MAX),
        })
        .collect();
    let entries: Vec<Entry> = spec
        .entries
        .iter()
        .map(|e| Entry {
            key: e.key,
            role: e.role,
            fn_id: e.root.0,
            budget: compiled.budget[&e.root],
        })
        .collect();
    let entry_roots: Vec<FnId> = spec.entries.iter().map(|e| e.root).collect();
    let plan = Plan::from_program(prog, &compiled.consts)
        .with_entries(prog, &entry_roots)
        .encode();
    let shims = compiled.shim_table()?;
    let recorded_hash = options.program_hash(spec.pack, spec.version, &shims)?;
    let build_options = options.build_options().encode();
    let (blob, slots) = build_blob(&BlobParts {
        layout_hash,
        layout: &layout_bytes,
        program_hash: &recorded_hash,
        entries: &entries,
        fns: &fns,
        stack_bound: compiled.stack.bound,
        largest_frame: compiled.stack.largest_frame,
        options: &build_options,
        literals: &compiled.literals,
        plan: &plan,
        shims: &shims,
        slots: compiled.used_slots,
    })
    .map_err(|m| Error::Backend(format!("object record: {m}")))?;
    let code_slots: Vec<(usize, cranelift_module::FuncId)> = slots
        .iter()
        .zip(&compiled.functions)
        .map(|(slot, l)| (*slot, l.func))
        .collect();
    let export = match spec.exports {
        Exports::Hidden => Linkage::Hidden,
        Exports::Dynamic => Linkage::Export,
    };
    data(&mut module, SYM_OBJECT, export, &blob, 8, &code_slots)?;
    data(&mut module, SYM_LAYOUT, export, &layout_bytes, 8, &[])?;
    data(
        &mut module,
        SYM_LAYOUT_HASH,
        export,
        &layout_hash.to_le_bytes(),
        8,
        &[],
    )?;
    data(
        &mut module,
        SYM_PROGRAM_HASH,
        export,
        &recorded_hash,
        8,
        &[],
    )?;

    let mut product = module.finish();
    let funcs: Vec<(SymbolId, u32, &UnwindInfo)> = compiled
        .code
        .iter()
        .zip(&compiled.functions)
        .map(|(c, l)| {
            let info = c
                .unwind
                .as_ref()
                .ok_or_else(|| Error::Backend(format!("{}: no unwind info", l.name)))?;
            Ok((product.function_symbol(l.func), c.size, info))
        })
        .collect::<Result<_, Error>>()?;
    if spec.target.is_coff() {
        write_pdata(&mut product.object, &funcs)?;
    } else {
        write_eh_frame(&mut product.object, &*isa, &funcs)?;
    }
    let bytes = product
        .emit()
        .map_err(|e| Error::Backend(format!("writing the object: {e}")))?;
    let report = gate::check_object(&bytes).map_err(Error::Gate)?;
    Ok(Emitted {
        bytes,
        compiled,
        layout_hash,
        program_hash: recorded_hash,
        report,
    })
}

/// The Windows x64 unwind tables: `.xdata` holds each function's unwind info, `.pdata` one
/// `RUNTIME_FUNCTION` (begin, end, unwind info: three image-relative 32-bit addresses) per
/// function, in address order, which is the order the functions were defined in. The
/// addresses are relocations (`IMAGE_REL_AMD64_ADDR32NB`) against the function symbols and the
/// `.xdata` section, filled by the linker.
fn write_pdata(
    obj: &mut object::write::Object<'static>,
    funcs: &[(SymbolId, u32, &UnwindInfo)],
) -> Result<(), Error> {
    let xdata: SectionId =
        obj.add_section(Vec::new(), b".xdata".to_vec(), SectionKind::ReadOnlyData);
    let pdata: SectionId =
        obj.add_section(Vec::new(), b".pdata".to_vec(), SectionKind::ReadOnlyData);
    let xdata_sym = obj.add_symbol(Symbol {
        name: b".xdata".to_vec(),
        value: 0,
        size: 0,
        kind: SymbolKind::Section,
        scope: SymbolScope::Compilation,
        weak: false,
        section: SymbolSection::Section(xdata),
        flags: SymbolFlags::None,
    });
    let mut at_xdata = Vec::new();
    for (_, _, info) in funcs {
        let UnwindInfo::WindowsX64(info) = info else {
            return Err(Error::Backend(
                "a COFF object needs Windows x64 unwind info".into(),
            ));
        };
        let size = info.emit_size();
        let mut buf = vec![0u8; size];
        info.emit(&mut buf);
        // Each unwind info is 4-aligned in `.xdata`.
        let off = obj.append_section_data(xdata, &buf, 4);
        at_xdata.push(off);
    }
    let nb = |obj: &mut object::write::Object<'static>, at: u64, sym, addend: i64| {
        obj.add_relocation(
            pdata,
            Relocation {
                offset: at,
                symbol: sym,
                addend,
                flags: RelocationFlags::Coff {
                    typ: object::pe::IMAGE_REL_AMD64_ADDR32NB,
                },
            },
        )
        .expect("a relocation of .pdata");
    };
    for (i, (symbol, size, _)) in funcs.iter().enumerate() {
        let off = obj.append_section_data(pdata, &[0u8; 12], 4);
        nb(obj, off, *symbol, 0);
        nb(obj, off + 4, *symbol, i64::from(*size));
        nb(obj, off + 8, xdata_sym, at_xdata[i] as i64);
    }
    Ok(())
}

/// The `.eh_frame` of an ELF object: one CIE (the target's) and one FDE per function, whose
/// address is PC-relative (`DW_EH_PE_pcrel | DW_EH_PE_sdata4`, a 32-bit PC-relative relocation
/// against the function's symbol), so that the linked library has no relocation in a read-only
/// section (the module documentation).
fn write_eh_frame(
    obj: &mut object::write::Object<'static>,
    isa: &dyn isa::TargetIsa,
    funcs: &[(SymbolId, u32, &UnwindInfo)],
) -> Result<(), Error> {
    use gimli::write::{Address, EhFrame, EndianVec, FrameTable, RelocateWriter};

    struct Section {
        writer: EndianVec<gimli::RunTimeEndian>,
        relocations: Vec<gimli::write::Relocation>,
    }
    impl RelocateWriter for Section {
        type Writer = EndianVec<gimli::RunTimeEndian>;
        fn writer(&self) -> &Self::Writer {
            &self.writer
        }
        fn writer_mut(&mut self) -> &mut Self::Writer {
            &mut self.writer
        }
        fn relocate(&mut self, relocation: gimli::write::Relocation) {
            self.relocations.push(relocation);
        }
    }

    let backend = |m: &dyn std::fmt::Display| Error::Backend(format!(".eh_frame: {m}"));
    let mut cie = isa
        .create_systemv_cie()
        .ok_or_else(|| backend(&"the target has no System V CIE"))?;
    cie.fde_address_encoding = gimli::DW_EH_PE_pcrel | gimli::DW_EH_PE_sdata4;
    let mut table = FrameTable::default();
    let cie = table.add_cie(cie);
    for (i, (_, _, info)) in funcs.iter().enumerate() {
        let UnwindInfo::SystemV(info) = info else {
            return Err(backend(&"an ELF object needs System V unwind info"));
        };
        table.add_fde(
            cie,
            info.to_fde(Address::Symbol {
                symbol: i,
                addend: 0,
            }),
        );
    }
    let mut eh = EhFrame(Section {
        writer: EndianVec::new(gimli::RunTimeEndian::Little),
        relocations: Vec::new(),
    });
    table.write_eh_frame(&mut eh).map_err(|e| backend(&e))?;
    let EhFrame(Section {
        writer,
        relocations,
    }) = eh;
    let section = obj.section_id(StandardSection::EhFrame);
    let base = obj.append_section_data(section, &writer.into_vec(), 8);
    for r in relocations {
        // The CIE above makes every pointer of the FDEs PC-relative and 32 bits wide; any other
        // relocation would be one the module documentation rules out.
        let pcrel = gimli::DW_EH_PE_pcrel | gimli::DW_EH_PE_sdata4;
        let gimli::write::RelocationTarget::Symbol(i) = r.target else {
            return Err(backend(&"a relocation against a section"));
        };
        if r.eh_pe != Some(pcrel) || r.size != 4 {
            return Err(backend(&format!(
                "a pointer encoded as {:?} in {} bytes",
                r.eh_pe, r.size
            )));
        }
        obj.add_relocation(
            section,
            Relocation {
                offset: base + r.offset as u64,
                symbol: funcs[i].0,
                addend: r.addend,
                flags: RelocationFlags::Generic {
                    kind: RelocationKind::Relative,
                    encoding: RelocationEncoding::Generic,
                    size: 32,
                },
            },
        )
        .map_err(|e| backend(&e))?;
    }
    Ok(())
}

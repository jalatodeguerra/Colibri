//! The zero-undefined-symbol gate (real-time design 7.4.5), over the bytes of an object file.
//!
//! Compiled code reaches the runtime only through the table of the `IoBlock`, so a production
//! object has no undefined symbol: it cannot name `malloc`, a libm function, a stack probe
//! (`__rust_probestack`, Cranelift's outline probe) or any libcall Cranelift would have lowered an
//! instruction to. The gate parses the object (the `object` crate) and refuses:
//!
//! * any undefined symbol, whatever its kind (a data symbol counts as much as a function), and
//!   any common or unknown-section symbol, which a linker would also have to resolve elsewhere;
//! * any relocation whose target symbol is not defined in a section of the object (a relocation
//!   against a section is the object's own; one against an absolute symbol is a fixed address);
//! * any relocation that a position-independent shared library cannot have without a text
//!   relocation or the loader's help: the relocation types of each architecture are an
//!   allow-list ([`relocation_rule`]): PC-relative and GOT-relative ones anywhere, the absolute
//!   64-bit address only in a writable section on ELF (the code slots of the record are in
//!   `.data.rel.ro`, which the loader relocates and then makes read-only), and nothing else, so
//!   that an absolute address in code or in `.eh_frame`, a 32-bit absolute address, or any
//!   thread-local access (TLS relocations) is refused;
//! * any thread-local symbol or section (the loader would allocate a block of it per thread);
//! * any defined symbol that is global and not one of the deliberate exports of the policy
//!   ([`colibri_rt_abi::object::EXPORTED_SYMBOLS`] for a production object);
//! * a missing unwind section where the object has code: `.eh_frame` for ELF, `.pdata` and
//!   `.xdata` for COFF, so that a host's crash handler, a profiler or a stack walker can pass
//!   through compiled frames (design 9.4.3).
//!
//! It reads ELF and COFF for x86-64 and aarch64, the formats and architectures of the first
//! release; Mach-O or another architecture is [`GateError::Format`].
//! The CLI's build step calls [`check_object`] on the object it is about to link, and again on
//! any object it is handed; [`emit_object`](super::emit_object) calls it on what it made, so an
//! object that violates the contract is never returned.

use std::fmt;

use object::{
    Architecture, BinaryFormat, Object, ObjectSection, ObjectSymbol, RelocationFlags,
    RelocationTarget, SectionFlags, SectionKind, SymbolKind, SymbolSection,
};

use colibri_rt_abi::object::EXPORTED_SYMBOLS;

/// What the gate accepts.
#[derive(Clone, Debug)]
pub struct Policy {
    /// The names a defined symbol may have and be global. Every other defined symbol must be
    /// local.
    pub exports: Vec<String>,
    /// Whether an object with code must have unwind sections.
    pub require_unwind: bool,
}

impl Policy {
    /// The policy of a production object: the exports of the object record, unwind sections.
    pub fn production() -> Policy {
        Policy {
            exports: EXPORTED_SYMBOLS.iter().map(|s| s.to_string()).collect(),
            require_unwind: true,
        }
    }

    /// Only the symbol rules: any global symbol is accepted, unwind sections are not required
    /// (an object that a test built by hand).
    pub fn symbols_only() -> Policy {
        Policy {
            exports: Vec::new(),
            require_unwind: false,
        }
    }
}

/// One reason the gate refuses an object.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Violation {
    /// A symbol the object does not define.
    Undefined { name: String },
    /// A relocation against a symbol the object does not define.
    RelocationToUndefined {
        section: String,
        offset: u64,
        symbol: String,
    },
    /// A relocation that is not one of the architecture's allowed types where it is
    /// ([`relocation_rule`]), or against an absolute symbol.
    ForbiddenRelocation {
        section: String,
        offset: u64,
        /// The format's own type of the relocation (`r_type` of ELF, `Type` of COFF).
        kind: u32,
        reason: &'static str,
    },
    /// A thread-local symbol or section.
    ThreadLocal { name: String },
    /// A defined global symbol that is not one of the policy's exports.
    UnexpectedExport { name: String },
    /// The object has code and not this unwind section.
    MissingUnwind { section: &'static str },
}

impl fmt::Display for Violation {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Violation::Undefined { name } => write!(f, "undefined symbol `{name}`"),
            Violation::RelocationToUndefined {
                section,
                offset,
                symbol,
            } => write!(
                f,
                "relocation at {section}+{offset:#x} against `{symbol}`, which the object does \
                 not define"
            ),
            Violation::ForbiddenRelocation {
                section,
                offset,
                kind,
                reason,
            } => write!(
                f,
                "relocation at {section}+{offset:#x} (type {kind:#x}): {reason}"
            ),
            Violation::ThreadLocal { name } => {
                write!(
                    f,
                    "thread-local `{name}`: compiled code has no thread-locals"
                )
            }
            Violation::UnexpectedExport { name } => {
                write!(f, "global symbol `{name}` is not a deliberate export")
            }
            Violation::MissingUnwind { section } => {
                write!(f, "no `{section}` section (unwind information)")
            }
        }
    }
}

/// Why the gate refused an object.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum GateError {
    /// The bytes are not an object the gate reads.
    Unreadable(String),
    /// A format other than ELF or COFF.
    Format(String),
    /// The violations, in the order found.
    Violations(Vec<Violation>),
}

impl fmt::Display for GateError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            GateError::Unreadable(m) => write!(f, "the object cannot be read: {m}"),
            GateError::Format(m) => write!(f, "object format not supported by the gate: {m}"),
            GateError::Violations(vs) => {
                write!(
                    f,
                    "the object breaks the zero-undefined-symbol gate (7.4.5):"
                )?;
                for v in vs {
                    write!(f, "\n  {v}")?;
                }
                Ok(())
            }
        }
    }
}

impl std::error::Error for GateError {}

/// What an object that passed the gate holds.
#[derive(Clone, Debug)]
pub struct ObjectReport {
    pub format: BinaryFormat,
    pub architecture: object::Architecture,
    /// The defined symbols of the code sections, in symbol-table order.
    pub functions: Vec<String>,
    /// The defined global symbols (the deliberate exports).
    pub exports: Vec<String>,
    /// The names of the sections.
    pub sections: Vec<String>,
    /// The number of relocations, all against the object's own symbols and sections.
    pub relocations: usize,
}

/// Runs the gate with the production policy.
pub fn check_object(bytes: &[u8]) -> Result<ObjectReport, GateError> {
    check_object_with(bytes, &Policy::production())
}

/// Runs the gate with `policy`.
pub fn check_object_with(bytes: &[u8], policy: &Policy) -> Result<ObjectReport, GateError> {
    let file = object::File::parse(bytes).map_err(|e| GateError::Unreadable(e.to_string()))?;
    let format = file.format();
    if !matches!(format, BinaryFormat::Elf | BinaryFormat::Coff) {
        return Err(GateError::Format(format!("{format:?}")));
    }
    let arch = file.architecture();
    if !matches!(
        (format, arch),
        (
            BinaryFormat::Elf,
            Architecture::X86_64 | Architecture::Aarch64
        ) | (BinaryFormat::Coff, Architecture::X86_64)
    ) {
        return Err(GateError::Format(format!("{format:?} for {arch:?}")));
    }
    let mut violations = Vec::new();
    let mut functions = Vec::new();
    let mut exports = Vec::new();
    for sym in file.symbols() {
        // The file and section symbols name no code or data of the program.
        if matches!(sym.kind(), SymbolKind::File | SymbolKind::Section) {
            continue;
        }
        let name = sym.name().unwrap_or("<unreadable name>").to_string();
        let defined = matches!(
            sym.section(),
            SymbolSection::Section(_) | SymbolSection::Absolute
        );
        if sym.is_undefined() || !defined {
            violations.push(Violation::Undefined { name });
            continue;
        }
        if sym.kind() == SymbolKind::Tls {
            violations.push(Violation::ThreadLocal { name: name.clone() });
        }
        if sym.kind() == SymbolKind::Text {
            functions.push(name.clone());
        }
        if sym.is_global() {
            if !policy.exports.is_empty() && !policy.exports.contains(&name) {
                violations.push(Violation::UnexpectedExport { name: name.clone() });
            }
            exports.push(name);
        }
    }
    let mut relocations = 0;
    let mut sections = Vec::new();
    for section in file.sections() {
        let sname = section.name().unwrap_or("").to_string();
        if matches!(
            section.kind(),
            SectionKind::Tls | SectionKind::UninitializedTls | SectionKind::TlsVariables
        ) {
            violations.push(Violation::ThreadLocal {
                name: sname.clone(),
            });
        }
        // Where an absolute address is the loader's to fill: a writable section of ELF, or one
        // that is not loaded at all.
        let writable = match section.flags() {
            SectionFlags::Elf { sh_flags, .. } => {
                sh_flags.0 & object::elf::SHF_WRITE.0 != 0
                    || sh_flags.0 & object::elf::SHF_ALLOC.0 == 0
            }
            _ => false,
        };
        for (offset, reloc) in section.relocations() {
            relocations += 1;
            if let Err((kind, reason)) = relocation_rule(arch, reloc.flags(), writable) {
                violations.push(Violation::ForbiddenRelocation {
                    section: sname.clone(),
                    offset,
                    kind,
                    reason,
                });
            }
            let RelocationTarget::Symbol(index) = reloc.target() else {
                continue;
            };
            let target = file.symbol_by_index(index);
            if target
                .as_ref()
                .is_ok_and(|s| s.section() == SymbolSection::Absolute)
            {
                violations.push(Violation::ForbiddenRelocation {
                    section: sname.clone(),
                    offset,
                    kind: raw_kind(reloc.flags()),
                    reason: "against an absolute symbol, a fixed address",
                });
                continue;
            }
            let defined = target.as_ref().is_ok_and(|s| {
                !s.is_undefined() && matches!(s.section(), SymbolSection::Section(_))
            });
            if !defined {
                let symbol = target
                    .ok()
                    .and_then(|s| s.name().ok().map(str::to_string))
                    .unwrap_or_else(|| format!("<symbol {}>", index.0));
                violations.push(Violation::RelocationToUndefined {
                    section: sname.clone(),
                    offset,
                    symbol,
                });
            }
        }
        sections.push(sname);
    }
    if policy.require_unwind && !functions.is_empty() {
        let needed: &[&'static str] = match format {
            BinaryFormat::Elf => &[".eh_frame"],
            _ => &[".pdata", ".xdata"],
        };
        for want in needed {
            if !sections.iter().any(|s| s == want) {
                violations.push(Violation::MissingUnwind { section: want });
            }
        }
    }
    if !violations.is_empty() {
        return Err(GateError::Violations(violations));
    }
    Ok(ObjectReport {
        format,
        architecture: arch,
        functions,
        exports,
        sections,
        relocations,
    })
}

/// The format's own type of a relocation.
fn raw_kind(flags: RelocationFlags) -> u32 {
    match flags {
        RelocationFlags::Elf { r_type } => r_type.0,
        RelocationFlags::Coff { typ } => u32::from(typ.0),
        _ => u32::MAX,
    }
}

/// Whether a relocation of this type may be in a section of an object that is linked into a
/// position-independent shared library (`writable`: the section is writable or not loaded, where
/// an absolute address is the loader's or the linker's to fill), and if not, its raw type and
/// why. An allow-list: what Cranelift emits for position-independent code, and the few types a C
/// compiler's `-fPIC` code has besides (GOT-relative loads, the short branches of aarch64).
pub fn relocation_rule(
    arch: Architecture,
    flags: RelocationFlags,
    writable: bool,
) -> Result<(), (u32, &'static str)> {
    use object::elf::*;
    use object::pe::*;
    const NOT_PIC: &str = "not a relocation of position-independent code (an absolute address \
                           in code, a thread-local access, or a type the gate does not know)";
    const TEXT_RELOCATION: &str = "an absolute address in a read-only section (a text relocation)";
    let kind = raw_kind(flags);
    let ok = match (arch, flags) {
        (Architecture::X86_64, RelocationFlags::Elf { r_type }) => match r_type {
            R_X86_64_PC32
            | R_X86_64_PLT32
            | R_X86_64_PC64
            | R_X86_64_GOTPCREL
            | R_X86_64_GOTPCRELX
            | R_X86_64_REX_GOTPCRELX => Ok(()),
            R_X86_64_64 if writable => Ok(()),
            R_X86_64_64 => Err(TEXT_RELOCATION),
            _ => Err(NOT_PIC),
        },
        (Architecture::Aarch64, RelocationFlags::Elf { r_type }) => match r_type {
            R_AARCH64_PREL32
            | R_AARCH64_PREL64
            | R_AARCH64_CALL26
            | R_AARCH64_JUMP26
            | R_AARCH64_CONDBR19
            | R_AARCH64_TSTBR14
            | R_AARCH64_LD_PREL_LO19
            | R_AARCH64_ADR_PREL_LO21
            | R_AARCH64_ADR_PREL_PG_HI21
            | R_AARCH64_ADD_ABS_LO12_NC
            | R_AARCH64_LDST8_ABS_LO12_NC
            | R_AARCH64_LDST16_ABS_LO12_NC
            | R_AARCH64_LDST32_ABS_LO12_NC
            | R_AARCH64_LDST64_ABS_LO12_NC
            | R_AARCH64_LDST128_ABS_LO12_NC
            | R_AARCH64_ADR_GOT_PAGE
            | R_AARCH64_LD64_GOT_LO12_NC => Ok(()),
            R_AARCH64_ABS64 if writable => Ok(()),
            R_AARCH64_ABS64 => Err(TEXT_RELOCATION),
            _ => Err(NOT_PIC),
        },
        // A PE image is relocated by its base relocations, read-only sections included: the
        // 64-bit address is one; the image-relative and PC-relative types need none. A 32-bit
        // absolute address (`ADDR32`) cannot hold an address of a large-address DLL.
        (
            Architecture::X86_64,
            RelocationFlags::Coff {
                typ:
                    IMAGE_REL_AMD64_ADDR64
                    | IMAGE_REL_AMD64_ADDR32NB
                    | IMAGE_REL_AMD64_REL32
                    | IMAGE_REL_AMD64_REL32_1
                    | IMAGE_REL_AMD64_REL32_2
                    | IMAGE_REL_AMD64_REL32_3
                    | IMAGE_REL_AMD64_REL32_4
                    | IMAGE_REL_AMD64_REL32_5,
            },
        ) => Ok(()),
        _ => Err(NOT_PIC),
    };
    ok.map_err(|reason| (kind, reason))
}

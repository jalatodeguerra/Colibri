//! The zero-undefined-symbol gate (real-time design 7.4.5), over the bytes of an object file.
//!
//! Compiled code reaches the runtime only through the table of the `IoBlock`, so a production
//! object has no undefined symbol: it cannot name `malloc`, a libm function, a stack probe
//! (`__rust_probestack`, Cranelift's outline probe) or any libcall Cranelift would have lowered an
//! instruction to. The gate parses the object (the `object` crate) and refuses:
//!
//! * any undefined symbol, whatever its kind (a data symbol counts as much as a function), and
//!   any common or unknown-section symbol, which a linker would also have to resolve elsewhere;
//! * any relocation whose target symbol is not defined in the object (a relocation against a
//!   section or an absolute value is the object's own);
//! * any defined symbol that is global and not one of the deliberate exports of the policy
//!   ([`colibri_rt_abi::object::EXPORTED_SYMBOLS`] for a production object);
//! * a missing unwind section where the object has code: `.eh_frame` for ELF, `.pdata` and
//!   `.xdata` for COFF, so that a host's crash handler, a profiler or a stack walker can pass
//!   through compiled frames (design 9.4.3).
//!
//! It reads ELF and COFF, the two formats of the first release; Mach-O is [`GateError::Format`].
//! The CLI's build step calls [`check_object`] on the object it is about to link, and again on
//! any object it is handed; [`emit_object`](super::emit_object) calls it on what it made, so an
//! object that violates the contract is never returned.

use std::fmt;

use object::{
    BinaryFormat, Object, ObjectSection, ObjectSymbol, RelocationTarget, SymbolKind, SymbolSection,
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
            if !name.is_empty() {
                violations.push(Violation::Undefined { name });
            }
            continue;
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
        for (offset, reloc) in section.relocations() {
            relocations += 1;
            let RelocationTarget::Symbol(index) = reloc.target() else {
                continue;
            };
            let target = file.symbol_by_index(index);
            let defined = target.as_ref().is_ok_and(|s| {
                !s.is_undefined()
                    && matches!(
                        s.section(),
                        SymbolSection::Section(_) | SymbolSection::Absolute
                    )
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
        architecture: file.architecture(),
        functions,
        exports,
        sections,
        relocations,
    })
}

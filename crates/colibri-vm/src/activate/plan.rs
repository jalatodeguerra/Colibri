//! The activation plan: everything the ownership walk and the tag check need to know about the
//! program, as plain data (real-time design 8.3; plan row 12, part 2).
//!
//! Part 1 took the program's types straight from the [`Program`]. A plugin's runner has no
//! program and no compiler, so the object record carries the same facts (`colibri_rt_abi::object`,
//! format 3, the `plan` section) and the walk reads them from a [`Plan`] in both cases:
//! [`Plan::from_program`] makes one from a program, [`Plan::decode`] reads one from the record,
//! and the two must agree (the tests compare them, and in test builds every program path
//! activation goes through the encoded form).
//!
//! What a plan holds:
//!
//! * the **name of every type** of the program, by `TypeId` (messages and paths);
//! * for every **user class** its fields: name, declared type as written (for messages) and the
//!   [`Expect`] of [`field_expectation`] (or the refusal of the declared type: phase 1 refuses a
//!   field by its type up front, whatever it holds);
//! * the **implementation table**: for every `impl_id` its interface, the interface's type
//!   arguments (as text, compared for equality only) and the class it is for;
//! * the **const table**: the module values the compiled call graph reads through `IoBlock.consts`
//!   (not literal-foldable), in the order of the entries, each with its expectation;
//! * the **parameters of every entry** (format 2): the declared type of each and what it promises,
//!   so that the handle check of an argument the host passes at the call
//!   ([`check_handle_param`](super::check_handle_param)) needs no program.
//!
//! # The format
//!
//! Little-endian, sequential, no padding; `str` is a `u32` length and that many UTF-8 bytes.
//!
//! ```text
//! "CPLN" u32 version(1)
//! u32 n_types   { str name }*
//! u32 n_classes { u32 type_id, u32 n_fields { str name, str ty, expect }* }*
//! u32 n_impls   { u32 iface, str iface_args, u8 target_kind, u32 target, str target_name }*
//! u32 n_consts  { u32 global, str name, str ty, expect }*
//! u32 n_entries { u32 fn_id, u32 n_params { str ty, expect }* }*
//! expect = u8 tag, then: List: expect | Option, Class: u32 | Dyn: u32, str | Buf: u8
//!        | Handle: u32 | Ring: u32 count, u64 codes | Slot: u8 elem | Refused, GenericClass, UnsupportedHandle: str
//! ```
//!
//! The decoder is a cursor: every read checks what is left, a count is checked against the bytes
//! that remain before anything is allocated for it, nesting is bounded, every id is in range,
//! and bytes after the last table are an error. Damaged or hostile bytes are a [`PlanError`],
//! never a panic, an out-of-bounds read or a large allocation.

use std::collections::BTreeMap;
use std::fmt;

use colibri_check::hir::{GlobalId, Program, TypeDefKind};
use colibri_check::types::{FIRST_USER_TYPE, Ty, TypeId};
use colibri_core::buf::ElemKind;
use colibri_core::sync::{KIND_BOOL, KIND_FLOAT, KIND_INT, KIND_PARAMS};

use super::{Expect, Reason, expectation, field_expectation, stored_expectation};

const MAGIC: [u8; 4] = *b"CPLN";
const VERSION: u32 = 3;
/// How deep a `List[List[..]]` may nest in a record.
const MAX_DEPTH: usize = 32;

/// What a declared type promises, or why it is refused (what [`expectation`] says).
pub type Promise = Result<Expect, Reason>;

/// A field of a class.
#[derive(Clone, Debug, PartialEq)]
pub struct FieldPlan {
    pub name: String,
    /// The declared type, as the checker writes it (for messages).
    pub ty: String,
    pub expect: Promise,
}

/// A user class.
#[derive(Clone, Debug, PartialEq)]
pub struct ClassPlan {
    pub fields: Vec<FieldPlan>,
}

/// What an implementation is for.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ImplTarget {
    /// A type that is not a class (a struct, an enum, a built-in type).
    NotClass,
    /// A non-generic class.
    Class(TypeId),
    /// A class with type arguments: an object does not carry them, so no object matches.
    GenericClass(TypeId),
}

/// One implementation of an interface (an `impl_id` of a `Dyn` value).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ImplPlan {
    pub iface: TypeId,
    /// The interface's type arguments, as text: two implementations are for the same
    /// instantiation exactly when the texts are equal.
    pub iface_args: String,
    pub target: ImplTarget,
    /// The implementing type as written (for messages).
    pub target_name: String,
}

/// A module value of the const table.
#[derive(Clone, Debug, PartialEq)]
pub struct ConstPlan {
    /// The `GlobalId` of the module value: the activation reads it from the machine's globals.
    pub global: u32,
    pub name: String,
    pub ty: String,
    pub expect: Promise,
}

/// The activation plan (see the module documentation).
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Plan {
    /// The name of every type, by `TypeId`.
    pub types: Vec<String>,
    pub classes: BTreeMap<u32, ClassPlan>,
    pub impls: Vec<ImplPlan>,
    pub consts: Vec<ConstPlan>,
    /// The parameters of each entry function, by `FnId` (see the module documentation).
    pub entries: BTreeMap<u32, Vec<ParamPlan>>,
}

/// A parameter of an entry function.
#[derive(Clone, Debug, PartialEq)]
pub struct ParamPlan {
    /// The declared type, as the checker writes it (for messages).
    pub ty: String,
    pub expect: Promise,
}

/// Why bytes are not a plan.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PlanError(pub &'static str);

impl fmt::Display for PlanError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "malformed activation plan: {}", self.0)
    }
}

impl std::error::Error for PlanError {}

impl Plan {
    /// The plan of `program`, with `consts` (global ids, in table order) as its const table.
    pub fn from_program(program: &Program, consts: &[GlobalId]) -> Plan {
        let types = program.types.iter().map(|t| t.name.clone()).collect();
        let mut classes = BTreeMap::new();
        for (i, def) in program.types.iter().enumerate() {
            let TypeDefKind::Class { fields } = &def.kind else {
                continue;
            };
            if (i as u32) < FIRST_USER_TYPE {
                continue;
            }
            let fields = fields
                .iter()
                .map(|f| FieldPlan {
                    name: f.name.clone(),
                    ty: f.ty.render(&program.types),
                    expect: field_expectation(program, f),
                })
                .collect();
            classes.insert(i as u32, ClassPlan { fields });
        }
        let impls = program
            .impls
            .iter()
            .map(|imp| ImplPlan {
                iface: imp.iface,
                iface_args: format!("{:?}", imp.iface_args),
                target: match &imp.target {
                    Ty::Adt(cls, args) if args.is_empty() => ImplTarget::Class(*cls),
                    Ty::Adt(cls, _) => ImplTarget::GenericClass(*cls),
                    _ => ImplTarget::NotClass,
                },
                target_name: imp.target.render(&program.types),
            })
            .collect();
        let consts = consts
            .iter()
            .map(|g| {
                let def = &program.globals[g.0 as usize];
                ConstPlan {
                    global: g.0,
                    name: def.name.clone(),
                    ty: def.ty.render(&program.types),
                    expect: stored_expectation(program, &def.ty),
                }
            })
            .collect();
        Plan {
            types,
            classes,
            impls,
            consts,
            entries: BTreeMap::new(),
        }
    }

    /// The plan with the parameters of `entries` (functions of `program`) added: what the build
    /// records, so that a runner can check an argument against the declared type of its
    /// parameter without the program. A function the program does not have is left out.
    pub fn with_entries(mut self, program: &Program, entries: &[colibri_check::hir::FnId]) -> Plan {
        for f in entries {
            let Some(def) = program.fns.get(f.0 as usize) else {
                continue;
            };
            let params = def
                .sig
                .params
                .iter()
                .map(|ty| ParamPlan {
                    ty: ty.render(&program.types),
                    expect: expectation(program, ty),
                })
                .collect();
            self.entries.insert(f.0, params);
        }
        self
    }

    /// The name of type `id` (`#id` for one the plan does not know).
    pub fn type_name(&self, id: TypeId) -> String {
        self.types
            .get(id.0 as usize)
            .cloned()
            .unwrap_or_else(|| format!("#{}", id.0))
    }

    /// The text of the interface arguments of `Ty::Dyn(iface, args)`, as [`ImplPlan`] keeps it.
    pub fn args_key(args: &[Ty]) -> String {
        format!("{args:?}")
    }

    // ---- encoding ----

    /// The bytes of the plan (see the module documentation).
    pub fn encode(&self) -> Vec<u8> {
        let mut o = Vec::new();
        o.extend_from_slice(&MAGIC);
        put_u32(&mut o, VERSION);
        put_u32(&mut o, self.types.len() as u32);
        for t in &self.types {
            put_str(&mut o, t);
        }
        put_u32(&mut o, self.classes.len() as u32);
        for (id, c) in &self.classes {
            put_u32(&mut o, *id);
            put_u32(&mut o, c.fields.len() as u32);
            for f in &c.fields {
                put_str(&mut o, &f.name);
                put_str(&mut o, &f.ty);
                put_promise(&mut o, &f.expect);
            }
        }
        put_u32(&mut o, self.impls.len() as u32);
        for i in &self.impls {
            put_u32(&mut o, i.iface.0);
            put_str(&mut o, &i.iface_args);
            let (kind, id) = match i.target {
                ImplTarget::NotClass => (0u8, 0),
                ImplTarget::Class(t) => (1, t.0),
                ImplTarget::GenericClass(t) => (2, t.0),
            };
            o.push(kind);
            put_u32(&mut o, id);
            put_str(&mut o, &i.target_name);
        }
        put_u32(&mut o, self.consts.len() as u32);
        for c in &self.consts {
            put_u32(&mut o, c.global);
            put_str(&mut o, &c.name);
            put_str(&mut o, &c.ty);
            put_promise(&mut o, &c.expect);
        }
        put_u32(&mut o, self.entries.len() as u32);
        for (f, params) in &self.entries {
            put_u32(&mut o, *f);
            put_u32(&mut o, params.len() as u32);
            for p in params {
                put_str(&mut o, &p.ty);
                put_promise(&mut o, &p.expect);
            }
        }
        o
    }

    /// Reads a plan: damaged bytes are an error (see the module documentation).
    pub fn decode(bytes: &[u8]) -> Result<Plan, PlanError> {
        let mut c = Cursor { rest: bytes };
        if c.take(4)? != MAGIC {
            return Err(PlanError("not a plan"));
        }
        if c.u32()? != VERSION {
            return Err(PlanError("another version of the plan"));
        }
        // Every table is a count and that many records of at least `min` bytes: a count that the
        // bytes left cannot hold is refused before anything is allocated for it.
        let n_types = c.count(4)?;
        let mut types = Vec::with_capacity(n_types);
        for _ in 0..n_types {
            types.push(c.str()?);
        }
        let in_range = |id: u32| {
            if (id as usize) < n_types {
                Ok(TypeId(id))
            } else {
                Err(PlanError("a type id outside the table of types"))
            }
        };
        let n_classes = c.count(8)?;
        let mut classes = BTreeMap::new();
        for _ in 0..n_classes {
            let id = in_range(c.u32()?)?.0;
            let n_fields = c.count(9)?;
            let mut fields = Vec::with_capacity(n_fields);
            for _ in 0..n_fields {
                fields.push(FieldPlan {
                    name: c.str()?,
                    ty: c.str()?,
                    expect: c.promise(&in_range, 0)?,
                });
            }
            if classes.insert(id, ClassPlan { fields }).is_some() {
                return Err(PlanError("a class twice"));
            }
        }
        let n_impls = c.count(17)?;
        let mut impls = Vec::with_capacity(n_impls);
        for _ in 0..n_impls {
            let iface = in_range(c.u32()?)?;
            let iface_args = c.str()?;
            let kind = c.u8()?;
            let target = c.u32()?;
            let target = match kind {
                0 => ImplTarget::NotClass,
                1 => ImplTarget::Class(in_range(target)?),
                2 => ImplTarget::GenericClass(in_range(target)?),
                _ => return Err(PlanError("an unknown kind of implementation target")),
            };
            impls.push(ImplPlan {
                iface,
                iface_args,
                target,
                target_name: c.str()?,
            });
        }
        let n_consts = c.count(13)?;
        let mut consts = Vec::with_capacity(n_consts);
        for _ in 0..n_consts {
            consts.push(ConstPlan {
                global: c.u32()?,
                name: c.str()?,
                ty: c.str()?,
                expect: c.promise(&in_range, 0)?,
            });
        }
        let n_entries = c.count(8)?;
        let mut entries = BTreeMap::new();
        for _ in 0..n_entries {
            let f = c.u32()?;
            let n_params = c.count(5)?;
            let mut params = Vec::with_capacity(n_params);
            for _ in 0..n_params {
                params.push(ParamPlan {
                    ty: c.str()?,
                    expect: c.promise(&in_range, 0)?,
                });
            }
            if entries.insert(f, params).is_some() {
                return Err(PlanError("an entry twice"));
            }
        }
        if !c.rest.is_empty() {
            return Err(PlanError("bytes after the last table"));
        }
        Ok(Plan {
            types,
            classes,
            impls,
            consts,
            entries,
        })
    }
}

fn put_u32(o: &mut Vec<u8>, x: u32) {
    o.extend_from_slice(&x.to_le_bytes());
}

fn put_str(o: &mut Vec<u8>, s: &str) {
    put_u32(o, s.len() as u32);
    o.extend_from_slice(s.as_bytes());
}

fn put_promise(o: &mut Vec<u8>, p: &Promise) {
    match p {
        Ok(e) => put_expect(o, e),
        Err(Reason::Refused(w)) => {
            o.push(TAG_REFUSED);
            put_str(o, w);
        }
        Err(Reason::OptionPayload) => o.push(TAG_OPTION_PAYLOAD),
        Err(Reason::GenericClass(n)) => {
            o.push(TAG_GENERIC_CLASS);
            put_str(o, n);
        }
        Err(Reason::UnsupportedHandle(t)) => {
            o.push(TAG_UNSUPPORTED_HANDLE);
            put_str(o, t);
        }
        // `expectation` gives no other reason; keep the text rather than lose the refusal.
        Err(other) => {
            o.push(TAG_REFUSED);
            put_str(o, &other.to_string());
        }
    }
}

const TAG_REFUSED: u8 = 0x80;
const TAG_OPTION_PAYLOAD: u8 = 0x81;
const TAG_GENERIC_CLASS: u8 = 0x82;
const TAG_UNSUPPORTED_HANDLE: u8 = 0x83;

fn put_expect(o: &mut Vec<u8>, e: &Expect) {
    match e {
        Expect::Unit => o.push(0),
        Expect::Bool => o.push(1),
        Expect::Int => o.push(2),
        Expect::U64 => o.push(3),
        Expect::Float => o.push(4),
        Expect::F32 => o.push(5),
        Expect::Char => o.push(6),
        Expect::Ptr => o.push(7),
        Expect::Str => o.push(8),
        Expect::Bytes => o.push(9),
        Expect::List(inner) => {
            o.push(10);
            put_expect(o, inner);
        }
        Expect::Option(c) => {
            o.push(11);
            put_u32(o, c.0);
        }
        Expect::Class(c) => {
            o.push(12);
            put_u32(o, c.0);
        }
        Expect::Dyn(iface, args) => {
            o.push(13);
            put_u32(o, iface.0);
            put_str(o, args);
        }
        Expect::Buf(k) => {
            o.push(14);
            o.push(*k as u8);
        }
        Expect::Handle(k) => {
            o.push(15);
            put_u32(o, *k);
        }
        Expect::Slot(elem) => {
            o.push(17);
            o.push(*elem as u8);
        }
        Expect::Io => o.push(18),
        Expect::Ring { count, codes } => {
            o.push(16);
            put_u32(o, *count);
            o.extend_from_slice(&codes.to_le_bytes());
        }
    }
}

struct Cursor<'a> {
    rest: &'a [u8],
}

impl<'a> Cursor<'a> {
    fn take(&mut self, n: usize) -> Result<&'a [u8], PlanError> {
        if self.rest.len() < n {
            return Err(PlanError("the plan ends early"));
        }
        let (head, rest) = self.rest.split_at(n);
        self.rest = rest;
        Ok(head)
    }

    fn u8(&mut self) -> Result<u8, PlanError> {
        Ok(self.take(1)?[0])
    }

    fn u32(&mut self) -> Result<u32, PlanError> {
        let b = self.take(4)?;
        Ok(u32::from_le_bytes([b[0], b[1], b[2], b[3]]))
    }

    /// A table's count, which the bytes left must be able to hold at `min` bytes a record.
    fn count(&mut self, min: usize) -> Result<usize, PlanError> {
        let n = self.u32()? as usize;
        if n.checked_mul(min)
            .is_none_or(|bytes| bytes > self.rest.len())
        {
            return Err(PlanError("a table is longer than the bytes that remain"));
        }
        Ok(n)
    }

    fn str(&mut self) -> Result<String, PlanError> {
        let n = self.u32()? as usize;
        let b = self.take(n)?;
        std::str::from_utf8(b)
            .map(str::to_owned)
            .map_err(|_| PlanError("a name is not UTF-8"))
    }

    fn promise(
        &mut self,
        in_range: &dyn Fn(u32) -> Result<TypeId, PlanError>,
        depth: usize,
    ) -> Result<Promise, PlanError> {
        if depth > MAX_DEPTH {
            return Err(PlanError("types nest too deep"));
        }
        let tag = self.u8()?;
        Ok(match tag {
            0 => Ok(Expect::Unit),
            1 => Ok(Expect::Bool),
            2 => Ok(Expect::Int),
            3 => Ok(Expect::U64),
            4 => Ok(Expect::Float),
            5 => Ok(Expect::F32),
            6 => Ok(Expect::Char),
            7 => Ok(Expect::Ptr),
            8 => Ok(Expect::Str),
            9 => Ok(Expect::Bytes),
            10 => match self.promise(in_range, depth + 1)? {
                // The encoder never writes one: an `@io` value is not a list element.
                Ok(Expect::Io) => return Err(PlanError("a list of io values")),
                Ok(inner) => Ok(Expect::List(Box::new(inner))),
                // A list of a refused type is refused by its element: the encoder never writes
                // one (the expectation of a list is an `Err` as a whole).
                Err(_) => return Err(PlanError("a list of a refusal")),
            },
            11 => Ok(Expect::Option(in_range(self.u32()?)?)),
            12 => Ok(Expect::Class(in_range(self.u32()?)?)),
            13 => {
                let iface = in_range(self.u32()?)?;
                Ok(Expect::Dyn(iface, self.str()?))
            }
            14 => match ElemKind::from_u8(self.u8()?) {
                Some(k) => Ok(Expect::Buf(k)),
                None => return Err(PlanError("an unknown buffer element kind")),
            },
            15 => {
                let k = self.u32()?;
                if ![KIND_BOOL, KIND_INT, KIND_FLOAT, KIND_PARAMS].contains(&k) {
                    return Err(PlanError("an unknown handle kind"));
                }
                Ok(Expect::Handle(k))
            }
            16 => {
                let count = self.u32()?;
                let codes = u64::from_le_bytes(
                    self.take(8)?
                        .try_into()
                        .map_err(|_| PlanError("it ends early"))?,
                );
                // The shape must be one the core can make: no garbage reaches the walk.
                if colibri_core::sync::RingShape::decode(i64::from(count), codes as i64).is_none() {
                    return Err(PlanError("a damaged ring shape"));
                }
                Ok(Expect::Ring { count, codes })
            }
            17 => {
                let n = self.u8()?;
                // The element must be one a buffer has: no garbage reaches the walk.
                let elem = ElemKind::from_u8(n).ok_or(PlanError("a damaged slot element"))?;
                Ok(Expect::Slot(elem))
            }
            18 => Ok(Expect::Io),
            TAG_REFUSED => Err(Reason::Refused(self.str()?)),
            TAG_OPTION_PAYLOAD => Err(Reason::OptionPayload),
            TAG_GENERIC_CLASS => Err(Reason::GenericClass(self.str()?)),
            TAG_UNSUPPORTED_HANDLE => Err(Reason::UnsupportedHandle(self.str()?)),
            _ => return Err(PlanError("an unknown tag of a type")),
        })
    }
}

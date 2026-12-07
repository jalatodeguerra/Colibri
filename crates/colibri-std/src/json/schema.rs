//! `json.schema[T]()`: the JSON Schema (draft 2020-12) of the JSON that `json.encode` writes and
//! `json.decode[T]` reads.
//!
//! The schema follows the decoder, rule by rule, so a document that validates against it is one
//! that `decode[T]` accepts, and what `encode` writes validates:
//!
//! | Colibri | Schema |
//! |---------|--------|
//! | `int`, sized integers | `{"type":"integer"}`, with `minimum` and `maximum` for the sized ones |
//! | `float`, `f32` | `{"type":"number"}` |
//! | `bool`, `str`, `()` | `{"type":"boolean"}`, `{"type":"string"}`, `{"type":"null"}` |
//! | `char` | a string of exactly one character |
//! | `List[T]` | `{"type":"array","items":T}` |
//! | tuple | `{"type":"array","prefixItems":[..],"items":false,"minItems":n,"maxItems":n}` |
//! | `Map[str, V]` | `{"type":"object","additionalProperties":V}` |
//! | `T?` | `{"anyOf":[T,{"type":"null"}]}`; the property is not required |
//! | struct | `{"type":"object","properties":..,"required":[..],"additionalProperties":false}` |
//! | enum without data | `{"enum":["A","B"]}` |
//! | enum with data | `{"oneOf":[{"enum":[the variants without data]}, {"type":"object", ..one key..}, ..]}` |
//! | `json.Value` | `{}` (any JSON) |
//!
//! A struct property exists unless the field is `@skip`; it is `required` unless the field is
//! optional or has a default; its key is the `@rename`; `@describe("text")` is its
//! `description`; `@skip_none` leaves the `null` alternative out, since `encode` never writes it.
//!
//! A struct or enum that contains itself (through a list, an option, a map, another type) is
//! written once under `$defs` and referred to by `$ref`; every other type is inline where it is
//! used. Not supported, as for `decode`: classes, functions, `Bytes`, `Set`, interfaces and a
//! `Map` whose keys are not `str`.

use std::rc::Rc;
use std::sync::Arc;

use colibri_runtime::HostType;
use colibri_runtime::reflect::{IntTy, Ty, TypeDef, TypeDefKind, TypeId, VariantDef};

use super::Jv;

/// The most nodes a schema may have: types that mention a type twice at every level (not
/// recursive, so written inline each time) would otherwise double the size at each level.
const MAX_SCHEMA_NODES: usize = 1 << 20;
/// How many structs and enums may be open inside each other.
const MAX_NESTING: usize = 64;
/// About what one counted node of a schema takes in memory (a map entry with its key, or a
/// value), for the check against the memory limit.
const NODE_BYTES: usize = 128;

/// A struct or enum instance (`Tree`, `Boxed[int]`) met while writing the schema.
struct Key {
    id: TypeId,
    args: Vec<Ty>,
    /// The name under `$defs` when the type contains itself.
    name: String,
    recursive: bool,
    /// Whether the definition is written (a later use is just a `$ref`).
    defined: bool,
}

pub(crate) struct Schema {
    defs: Rc<[TypeDef]>,
    keys: Vec<Key>,
    /// The indexes of `keys` of the types being written.
    open: Vec<usize>,
    /// `$defs`, in the order the definitions were finished.
    definitions: Vec<(String, Jv)>,
    nodes: usize,
    /// The most nodes the memory limit leaves room for, when there is one.
    budget: Option<usize>,
}

/// Why a schema was not made.
pub(crate) enum Refused {
    /// A message for the panic.
    Panic(String),
    /// The schema would take more than the memory limit leaves (about this many bytes).
    Memory(usize),
}

fn text(s: &str) -> Jv {
    Jv::Str(Arc::from(s))
}

fn object(entries: Vec<(&str, Jv)>) -> Jv {
    Jv::Map(Arc::new(
        entries
            .into_iter()
            .map(|(k, v)| (k.to_string(), v))
            .collect(),
    ))
}

fn list(items: Vec<Jv>) -> Jv {
    Jv::List(Arc::new(items))
}

fn kind(name: &str) -> Jv {
    object(vec![("type", text(name))])
}

fn whole(n: i128) -> Jv {
    match i64::try_from(n) {
        Ok(i) => Jv::Int(i),
        Err(_) => Jv::Big(Arc::from(n.to_string())),
    }
}

/// The name of a type for a `$defs` key: letters, digits and `_` only, so that a `$ref` needs no
/// escaping.
fn defs_name(base: &str) -> String {
    let mut out = String::new();
    for c in base.chars() {
        if c.is_ascii_alphanumeric() {
            out.push(c);
        } else if !out.ends_with('_') {
            out.push('_');
        }
    }
    out.trim_matches('_').to_string()
}

fn describe(ty: &Ty, defs: &[TypeDef]) -> String {
    match ty {
        Ty::Int(i) => i.name().to_string(),
        Ty::Float => "float".into(),
        Ty::F32 => "f32".into(),
        Ty::Bool => "bool".into(),
        Ty::Char => "char".into(),
        Ty::Str => "str".into(),
        Ty::Bytes => "Bytes".into(),
        Ty::Unit => "()".into(),
        Ty::Option(t) => format!("{}?", describe(t, defs)),
        Ty::List(t) => format!("List[{}]", describe(t, defs)),
        Ty::Set(t) => format!("Set[{}]", describe(t, defs)),
        Ty::Map(k, v) => format!("Map[{}, {}]", describe(k, defs), describe(v, defs)),
        Ty::Tuple(items) => format!(
            "({})",
            items
                .iter()
                .map(|t| describe(t, defs))
                .collect::<Vec<_>>()
                .join(", ")
        ),
        Ty::Adt(id, args) | Ty::Dyn(id, args) => {
            let name = defs
                .get(id.0 as usize)
                .map_or_else(|| "?".to_string(), |d| d.display_name().to_string());
            if args.is_empty() {
                name
            } else {
                format!(
                    "{name}[{}]",
                    args.iter()
                        .map(|t| describe(t, defs))
                        .collect::<Vec<_>>()
                        .join(", ")
                )
            }
        }
        Ty::Fn(..) => "a function".into(),
        _ => "this type".into(),
    }
}

impl Schema {
    /// A schema maker for the types `defs`; `headroom` is what the memory limit leaves, if
    /// there is one: a schema that would take more is refused before it is made.
    pub(crate) fn new(defs: Rc<[TypeDef]>, headroom: Option<usize>) -> Self {
        Schema {
            defs,
            keys: Vec::new(),
            open: Vec::new(),
            definitions: Vec::new(),
            nodes: 0,
            budget: headroom.map(|h| h / NODE_BYTES),
        }
    }

    /// About the bytes the schema made so far takes.
    pub(crate) fn bytes(&self) -> usize {
        self.nodes.saturating_mul(NODE_BYTES)
    }

    /// The schema of `ty`, as the document of a whole: with its `$defs` when a type in it
    /// contains itself.
    pub(crate) fn root(&mut self, ty: &Ty) -> Result<Jv, Refused> {
        match self.ty(ty) {
            Ok(body) => Ok(self.finish(body)),
            Err(_) if self.over_budget() => Err(Refused::Memory(self.bytes())),
            Err(message) => Err(Refused::Panic(message)),
        }
    }

    fn finish(&mut self, body: Jv) -> Jv {
        if self.definitions.is_empty() {
            return body;
        }
        let defs = Jv::Map(Arc::new(std::mem::take(&mut self.definitions)));
        let mut entries = match body {
            Jv::Map(ref m) => (**m).clone(),
            ref other => vec![("allOf".to_string(), list(vec![other.clone()]))],
        };
        entries.push(("$defs".to_string(), defs));
        Jv::Map(Arc::new(entries))
    }

    fn over_budget(&self) -> bool {
        self.budget.is_some_and(|b| self.nodes > b)
    }

    fn count(&mut self, n: usize) -> Result<(), String> {
        self.nodes = self.nodes.saturating_add(n);
        // Over what the memory limit leaves: stopped here, and `root` says so (the message is
        // not used).
        if self.over_budget() {
            return Err(String::new());
        }
        if self.nodes > MAX_SCHEMA_NODES {
            return Err(
                "the schema of this type is too large: a type that has several fields of the same big type at every level is written out in full each time, so give the repeated type a field that it contains itself through, or fewer levels".into(),
            );
        }
        Ok(())
    }

    fn unsupported<T>(&self, ty: &Ty, why: &str) -> Result<T, String> {
        Err(format!(
            "json.schema: cannot describe `{}`: {why}",
            describe(ty, &self.defs)
        ))
    }

    fn ty(&mut self, ty: &Ty) -> Result<Jv, String> {
        self.count(1)?;
        Ok(match ty {
            Ty::Int(int) => {
                if *int == IntTy::I64 {
                    kind("integer")
                } else {
                    object(vec![
                        ("type", text("integer")),
                        ("minimum", whole(int.min())),
                        ("maximum", whole(int.max())),
                    ])
                }
            }
            Ty::Float | Ty::F32 => kind("number"),
            Ty::Bool => kind("boolean"),
            Ty::Str => kind("string"),
            Ty::Unit => kind("null"),
            Ty::Char => object(vec![
                ("type", text("string")),
                ("minLength", Jv::Int(1)),
                ("maxLength", Jv::Int(1)),
            ]),
            Ty::Option(inner) => {
                let inner = self.ty(inner)?;
                object(vec![("anyOf", list(vec![inner, kind("null")]))])
            }
            Ty::List(inner) => {
                let items = self.ty(inner)?;
                object(vec![("type", text("array")), ("items", items)])
            }
            Ty::Tuple(items) => {
                let n = items.len() as i64;
                let mut each = Vec::with_capacity(items.len());
                for t in items {
                    each.push(self.ty(t)?);
                }
                object(vec![
                    ("type", text("array")),
                    ("prefixItems", list(each)),
                    ("items", Jv::Bool(false)),
                    ("minItems", Jv::Int(n)),
                    ("maxItems", Jv::Int(n)),
                ])
            }
            Ty::Map(key, value) => {
                if **key != Ty::Str {
                    return self.unsupported(
                        ty,
                        "an object has `str` keys, so only a `Map[str, V]` is JSON",
                    );
                }
                let value = self.ty(value)?;
                object(vec![
                    ("type", text("object")),
                    ("additionalProperties", value),
                ])
            }
            Ty::Bytes => {
                return self.unsupported(
                    ty,
                    "`Bytes` is not text; use a `str` of base64 (`base64.encode`)",
                );
            }
            Ty::Set(_) => {
                return self.unsupported(
                    ty,
                    "`json.decode` cannot read a `Set`, so there is no schema for one; use a `List`",
                );
            }
            Ty::Adt(id, args) => self.adt(*id, args, ty)?,
            other => return self.unsupported(other, "json works on structs and enums"),
        })
    }

    /// A struct or enum, inline, or a `$ref` when it contains itself.
    fn adt(&mut self, id: TypeId, args: &[Ty], ty: &Ty) -> Result<Jv, String> {
        let defs = Rc::clone(&self.defs);
        let Some(def) = defs.get(id.0 as usize) else {
            return self.unsupported(ty, "an unknown type");
        };
        match &def.kind {
            TypeDefKind::HostClass
                if def.name == Jv::NAME && def.module.as_deref() == Some("std.json") =>
            {
                return Ok(object(Vec::new()));
            }
            TypeDefKind::Class { .. } | TypeDefKind::HostClass => {
                return self.unsupported(ty, "it is a class, and json works on structs and enums");
            }
            TypeDefKind::Interface { .. } => {
                return self.unsupported(ty, "it is an interface");
            }
            TypeDefKind::Struct { .. } | TypeDefKind::Enum { .. } => {}
        }
        if def.params.len() != args.len() {
            return self.unsupported(ty, "a generic type needs all its type arguments");
        }
        let index = match self.keys.iter().position(|k| k.id == id && k.args == args) {
            Some(i) => i,
            None => {
                let base = if args.is_empty() {
                    def.display_name().to_string()
                } else {
                    describe(ty, &defs)
                };
                let mut name = defs_name(&base);
                let mut n = 1;
                while self.keys.iter().any(|k| k.name == name) {
                    n += 1;
                    name = format!("{}_{n}", defs_name(&base));
                }
                self.keys.push(Key {
                    id,
                    args: args.to_vec(),
                    name,
                    recursive: false,
                    defined: false,
                });
                self.keys.len() - 1
            }
        };
        let reference = |name: &str| object(vec![("$ref", text(&format!("#/$defs/{name}")))]);
        if self.open.contains(&index) || self.keys[index].defined {
            self.keys[index].recursive = true;
            return Ok(reference(&self.keys[index].name));
        }
        if self.open.len() >= MAX_NESTING {
            return self.unsupported(
                ty,
                "it nests more than 64 levels of structs and enums (a generic type that contains itself with a bigger type argument each time has no end)",
            );
        }
        // A generic type is read as its instance: the type arguments put in for the parameters.
        let instance;
        let def = if def.params.is_empty() {
            def
        } else {
            let map: Vec<_> = def
                .params
                .iter()
                .cloned()
                .zip(args.iter().cloned())
                .collect();
            let mut copy = def.clone();
            let put_in = |fields: &mut Vec<colibri_runtime::reflect::FieldDef>| {
                for f in fields {
                    f.ty = f.ty.subst(&map);
                }
            };
            match &mut copy.kind {
                TypeDefKind::Struct { fields } => put_in(fields),
                TypeDefKind::Enum { variants } => {
                    for v in variants {
                        put_in(&mut v.fields);
                    }
                }
                _ => {}
            }
            instance = copy;
            &instance
        };
        self.open.push(index);
        let body = match &def.kind {
            TypeDefKind::Struct { fields } => self.record(fields),
            TypeDefKind::Enum { variants } => self.variants(variants),
            _ => unreachable!("checked above"),
        };
        self.open.pop();
        let body = body?;
        if self.keys[index].recursive {
            self.keys[index].defined = true;
            let name = self.keys[index].name.clone();
            self.definitions.push((name.clone(), body));
            Ok(reference(&name))
        } else {
            Ok(body)
        }
    }

    /// An object with named, typed members; `fields` are `(key, schema, optional)`.
    fn members(&mut self, members: Vec<(String, Jv, bool)>) -> Jv {
        let required: Vec<Jv> = members
            .iter()
            .filter(|(_, _, optional)| !optional)
            .map(|(k, _, _)| text(k))
            .collect();
        let properties = Jv::Map(Arc::new(
            members.into_iter().map(|(k, v, _)| (k, v)).collect(),
        ));
        object(vec![
            ("type", text("object")),
            ("properties", properties),
            ("required", list(required)),
            ("additionalProperties", Jv::Bool(false)),
        ])
    }

    fn record(&mut self, fields: &[colibri_runtime::reflect::FieldDef]) -> Result<Jv, String> {
        let mut members = Vec::new();
        for f in fields.iter().filter(|f| !f.skip) {
            let optional_ty = matches!(f.ty, Ty::Option(_));
            let mut schema = match &f.ty {
                // `@skip_none` never writes the `null`.
                Ty::Option(inner) if f.skip_none => self.ty(inner)?,
                other => self.ty(other)?,
            };
            if let Some(d) = &f.describe {
                schema = with_description(schema, d);
            }
            // A field that is `none` or has a default may be left out.
            members.push((
                f.key().to_string(),
                schema,
                optional_ty || f.default.is_some(),
            ));
        }
        self.count(members.len() * 2)?;
        Ok(self.members(members))
    }

    fn variants(&mut self, variants: &[VariantDef]) -> Result<Jv, String> {
        let plain: Vec<Jv> = variants
            .iter()
            .filter(|v| v.fields.is_empty())
            .map(|v| text(&v.name))
            .collect();
        if plain.len() == variants.len() {
            return Ok(object(vec![("enum", list(plain))]));
        }
        let mut branches = Vec::new();
        if !plain.is_empty() {
            branches.push(object(vec![("enum", list(plain))]));
        }
        for v in variants.iter().filter(|v| !v.fields.is_empty()) {
            let payload = if v.named {
                let mut members = Vec::new();
                for f in &v.fields {
                    let schema = self.ty(&f.ty)?;
                    members.push((f.name.clone(), schema, matches!(f.ty, Ty::Option(_))));
                }
                self.members(members)
            } else if let [one] = v.fields.as_slice() {
                self.ty(&one.ty)?
            } else {
                let mut each = Vec::new();
                for f in &v.fields {
                    each.push(self.ty(&f.ty)?);
                }
                let n = each.len() as i64;
                object(vec![
                    ("type", text("array")),
                    ("prefixItems", list(each)),
                    ("items", Jv::Bool(false)),
                    ("minItems", Jv::Int(n)),
                    ("maxItems", Jv::Int(n)),
                ])
            };
            self.count(4)?;
            branches.push(self.members(vec![(v.name.clone(), payload, false)]));
        }
        Ok(object(vec![("oneOf", list(branches))]))
    }
}

/// `schema` with a `description` added.
fn with_description(schema: Jv, description: &str) -> Jv {
    match schema {
        Jv::Map(ref m) => {
            let mut entries = (**m).clone();
            entries.push(("description".to_string(), text(description)));
            Jv::Map(Arc::new(entries))
        }
        other => other,
    }
}

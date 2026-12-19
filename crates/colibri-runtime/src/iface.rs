//! Interface (`.cbi`) text (EMBEDDING §4): printing it from what the host registered, reading
//! it back, and comparing it with a file.
//!
//! One path serves everyone: a live `Vm` prints the canonical text from its registrations and
//! parses it into the `HostEnv` the checker uses; `Vm::write_interface` writes the same text;
//! `colibri check --interface engine.cbi` parses a file of it. The text is the contract.

use std::path::Path;

use colibri_check::HostEnv;
use colibri_check::host::{
    DEFAULT_MODULE, body_hash, escape_text, float_literal, header_line_with, signed_float_literal,
};

use crate::cap::Cap;
use crate::error::Error;
use crate::host::RawHostFn;
use crate::types::{MethodEntry, SigDesc, TypeDecl, TypeDesc, TypeRegistry};

/// A literal default value for a host function or method parameter in an interface (`.cbi`).
#[derive(Clone, Debug, PartialEq)]
pub enum DefaultValue {
    Int(i64),
    UInt(u64),
    Float(f64),
    Bool(bool),
    Str(String),
    None,
}

impl DefaultValue {
    pub(crate) fn format_cbi(&self) -> String {
        match self {
            DefaultValue::Int(v) => v.to_string(),
            DefaultValue::UInt(v) => v.to_string(),
            DefaultValue::Float(v) => {
                let normalized = if *v == 0.0 { 0.0 } else { *v };
                signed_float_literal(normalized).unwrap_or_else(|| "0.0".to_string())
            }
            DefaultValue::Bool(b) => b.to_string(),
            DefaultValue::Str(s) => format!("\"{}\"", escape_text(s)),
            DefaultValue::None => "none".to_string(),
        }
    }

    pub(crate) fn check_compatible(&self, ty: &TypeDesc) -> Result<(), String> {
        match self {
            DefaultValue::Int(v) => match ty {
                TypeDesc::Int => Ok(()),
                TypeDesc::I8 => i8::try_from(*v)
                    .map(|_| ())
                    .map_err(|_| format!("default `{v}` does not fit in `i8`")),
                TypeDesc::I16 => i16::try_from(*v)
                    .map(|_| ())
                    .map_err(|_| format!("default `{v}` does not fit in `i16`")),
                TypeDesc::I32 => i32::try_from(*v)
                    .map(|_| ())
                    .map_err(|_| format!("default `{v}` does not fit in `i32`")),
                TypeDesc::U8 => u8::try_from(*v)
                    .map(|_| ())
                    .map_err(|_| format!("default `{v}` does not fit in `u8`")),
                TypeDesc::U16 => u16::try_from(*v)
                    .map(|_| ())
                    .map_err(|_| format!("default `{v}` does not fit in `u16`")),
                TypeDesc::U32 => u32::try_from(*v)
                    .map(|_| ())
                    .map_err(|_| format!("default `{v}` does not fit in `u32`")),
                TypeDesc::U64 => u64::try_from(*v)
                    .map(|_| ())
                    .map_err(|_| format!("default `{v}` does not fit in `u64`")),
                _ => Err(format!(
                    "default integer `{v}` does not match parameter type `{ty}`"
                )),
            },
            DefaultValue::UInt(v) => match ty {
                TypeDesc::U64 => Ok(()),
                TypeDesc::Int => i64::try_from(*v)
                    .map(|_| ())
                    .map_err(|_| format!("default `{v}` does not fit in `int`")),
                TypeDesc::I8 => i8::try_from(*v)
                    .map(|_| ())
                    .map_err(|_| format!("default `{v}` does not fit in `i8`")),
                TypeDesc::I16 => i16::try_from(*v)
                    .map(|_| ())
                    .map_err(|_| format!("default `{v}` does not fit in `i16`")),
                TypeDesc::I32 => i32::try_from(*v)
                    .map(|_| ())
                    .map_err(|_| format!("default `{v}` does not fit in `i32`")),
                TypeDesc::U8 => u8::try_from(*v)
                    .map(|_| ())
                    .map_err(|_| format!("default `{v}` does not fit in `u8`")),
                TypeDesc::U16 => u16::try_from(*v)
                    .map(|_| ())
                    .map_err(|_| format!("default `{v}` does not fit in `u16`")),
                TypeDesc::U32 => u32::try_from(*v)
                    .map(|_| ())
                    .map_err(|_| format!("default `{v}` does not fit in `u32`")),
                _ => Err(format!(
                    "default integer `{v}` does not match parameter type `{ty}`"
                )),
            },
            DefaultValue::Float(v) => match ty {
                TypeDesc::Float | TypeDesc::F32 => {
                    if signed_float_literal(*v).is_none() {
                        return Err(
                            "default float must be a finite plain decimal literal".to_string()
                        );
                    }
                    if matches!(ty, TypeDesc::F32) && !(*v as f32).is_finite() {
                        return Err("default float does not fit in `f32`".to_string());
                    }
                    Ok(())
                }
                _ => Err(format!(
                    "default float does not match parameter type `{ty}`"
                )),
            },
            DefaultValue::Bool(b) => match ty {
                TypeDesc::Bool => Ok(()),
                _ => Err(format!(
                    "default bool `{b}` does not match parameter type `{ty}`"
                )),
            },
            DefaultValue::Str(_) => match ty {
                TypeDesc::Str => Ok(()),
                _ => Err(format!(
                    "default string does not match parameter type `{ty}`"
                )),
            },
            DefaultValue::None => match ty {
                TypeDesc::Option(_) => Ok(()),
                _ => Err(format!(
                    "default `none` does not match parameter type `{ty}`"
                )),
            },
        }
    }
}

impl From<i8> for DefaultValue {
    fn from(v: i8) -> Self {
        DefaultValue::Int(i64::from(v))
    }
}

impl From<i16> for DefaultValue {
    fn from(v: i16) -> Self {
        DefaultValue::Int(i64::from(v))
    }
}

impl From<i32> for DefaultValue {
    fn from(v: i32) -> Self {
        DefaultValue::Int(i64::from(v))
    }
}

impl From<i64> for DefaultValue {
    fn from(v: i64) -> Self {
        DefaultValue::Int(v)
    }
}

impl From<u8> for DefaultValue {
    fn from(v: u8) -> Self {
        DefaultValue::Int(i64::from(v))
    }
}

impl From<u16> for DefaultValue {
    fn from(v: u16) -> Self {
        DefaultValue::Int(i64::from(v))
    }
}

impl From<u32> for DefaultValue {
    fn from(v: u32) -> Self {
        DefaultValue::Int(i64::from(v))
    }
}

impl From<u64> for DefaultValue {
    fn from(v: u64) -> Self {
        DefaultValue::UInt(v)
    }
}

impl From<f32> for DefaultValue {
    fn from(v: f32) -> Self {
        let parsed = format!("{v:?}")
            .parse::<f64>()
            .unwrap_or_else(|_| f64::from(v));
        DefaultValue::Float(parsed)
    }
}

impl From<f64> for DefaultValue {
    fn from(v: f64) -> Self {
        DefaultValue::Float(v)
    }
}

impl From<bool> for DefaultValue {
    fn from(v: bool) -> Self {
        DefaultValue::Bool(v)
    }
}

impl From<&str> for DefaultValue {
    fn from(v: &str) -> Self {
        DefaultValue::Str(v.to_string())
    }
}

impl From<String> for DefaultValue {
    fn from(v: String) -> Self {
        DefaultValue::Str(v)
    }
}

impl<T: Into<DefaultValue>> From<Option<T>> for DefaultValue {
    fn from(v: Option<T>) -> Self {
        match v {
            Some(inner) => inner.into(),
            None => DefaultValue::None,
        }
    }
}

/// A registered host function.
pub(crate) struct HostFnEntry {
    /// The host module the function is registered in (`host` is the default one).
    pub module: String,
    pub name: String,
    pub sig: SigDesc,
    pub raw: RawHostFn,
    pub requires: Option<Cap>,
    /// Its parameter names are placeholders (`a`, `b`, ..), so scripts cannot name arguments.
    pub positional: bool,
    /// The real parameter names, when the host gave them (then `positional` is false).
    pub names: Option<Vec<String>>,
    /// The function reads the type arguments of its calls (`@typed`).
    pub typed: bool,
    /// Type parameters the function declares that no parameter or result mentions
    /// (`Registration::type_param`): `fn schema[T]() -> Value`.
    pub extra_generics: Vec<String>,
    /// `@deprecated("message")`: scripts that use the function get a warning.
    pub deprecated: Option<String>,
    /// The function never waits for anything outside the program (`Registration::no_await`).
    pub no_await: bool,
    /// `@op(name)`: the checker compiles a call to the VM operation `name` (`Registration::op`).
    pub op: Option<String>,
    /// `@realtime`: `@realtime` code may call the function (`Registration::realtime`).
    pub realtime: bool,
    /// Documentation lines (`/// ...`) emitted in `.cbi` output (excluded from ABI hash).
    pub doc: Option<String>,
    /// Literal default values, parallel to `sig.params`.
    pub defaults: Vec<Option<DefaultValue>>,
}

/// A registered constant of a module (`math.PI`).
#[derive(Clone, Debug)]
pub(crate) struct ConstEntry {
    pub module: String,
    pub name: String,
    pub value: ConstValue,
    pub doc: Option<String>,
}

#[derive(Clone, Copy, Debug)]
pub(crate) enum ConstValue {
    Int(u64),
    Float(f64),
}

/// The canonical text of an interface.
pub(crate) struct Rendered {
    pub text: String,
    pub hash: String,
}

/// The first line of every interface file.
use colibri_check::host::GENERATED;

/// The placeholder name of the `i`th parameter of a closure.
pub(crate) fn param_name(i: usize) -> char {
    char::from(b'a' + (i as u8 % 26))
}

fn push_doc(out: &mut String, indent: &str, doc: Option<&str>) {
    let Some(doc) = doc else { return };
    for line in doc.split('\n') {
        let line = line.strip_suffix('\r').unwrap_or(line);
        out.push_str(indent);
        if line.is_empty() {
            out.push_str("///\n");
        } else {
            out.push_str("/// ");
            out.push_str(line);
            out.push('\n');
        }
    }
}

fn render_methods(
    body: &mut String,
    reg: &TypeRegistry,
    scope: &str,
    module: &str,
    name: &str,
    methods: &[MethodEntry],
) {
    if methods.is_empty() {
        return;
    }
    body.push_str(&format!("impl {name} {{\n"));
    for m in methods {
        push_doc(body, "    ", m.doc.as_deref());
        let mut params: Vec<String> = Vec::new();
        if m.has_self {
            params.push("self".to_string());
        }
        for (idx, (n, t)) in m.params.iter().zip(&m.sig.params).enumerate() {
            let ty = reg.spelled(scope, module, t);
            match m.defaults.get(idx).and_then(Option::as_ref) {
                Some(d) => params.push(format!("{n}: {ty} = {}", d.format_cbi())),
                None => params.push(format!("{n}: {ty}")),
            }
        }
        // An io accessor is realtime by its attribute: `@io(accessor)` stands for both.
        let realtime = match (&m.io, m.realtime) {
            (Some(acc), _) => format!("@io({acc}) "),
            (None, true) => "@realtime ".to_string(),
            (None, false) => String::new(),
        };
        body.push_str(&format!(
            "    {realtime}fn {}({})",
            m.name,
            params.join(", ")
        ));
        if m.sig.ret != TypeDesc::Unit {
            body.push_str(&format!(" -> {}", reg.spelled(scope, module, &m.sig.ret)));
        }
        body.push('\n');
    }
    body.push_str("}\n");
}

/// Prints the canonical interface of the types and functions of one module: the types in the
/// order they were described (which is their type id order), then the functions in
/// registration order (which is their `HostFnId` order).
pub(crate) fn render(
    reg: &TypeRegistry,
    fns: &[HostFnEntry],
    consts: &[ConstEntry],
    module: &str,
) -> Rendered {
    let mut body = String::new();
    for c in consts.iter().filter(|c| c.module == module) {
        push_doc(&mut body, "", c.doc.as_deref());
        match c.value {
            ConstValue::Int(v) => body.push_str(&format!("const {}: int = {v}\n", c.name)),
            ConstValue::Float(v) => {
                // Checked when the constant was registered.
                let text = float_literal(v).unwrap_or_else(|| "0.0".to_string());
                body.push_str(&format!("const {}: float = {text}\n", c.name));
            }
        }
    }
    // The module's own types, in the order it described them: what other modules registered
    // meanwhile does not change it.
    let mut own: Vec<usize> = (0..reg.decls.len())
        .filter(|&i| reg.decl_modules[i].as_deref().unwrap_or(DEFAULT_MODULE) == module)
        .collect();
    let order = reg.local_orders(module);
    own.sort_by_key(|i| order.get(i).copied().unwrap_or(usize::MAX));
    for i in own {
        push_doc(
            &mut body,
            "",
            reg.decl_docs.get(i).and_then(|d| d.as_deref()),
        );
        let decl = &reg.decls[i];
        match decl {
            TypeDecl::Struct {
                name,
                fields,
                defaults,
            } => {
                if fields.is_empty() {
                    body.push_str(&format!("struct {name} {{}}\n"));
                } else {
                    // Field types are named by their owners now, not as they were written.
                    let scope = reg.decl_scope[i].as_deref().unwrap_or(DEFAULT_MODULE);
                    let fields: Vec<String> = fields
                        .iter()
                        .enumerate()
                        .map(|(idx, (n, t))| {
                            let ty = reg.spelled(scope, module, t);
                            match defaults.get(idx).and_then(Option::as_ref) {
                                Some(d) => format!("{n}: {ty} = {}", d.format_cbi()),
                                None => format!("{n}: {ty}"),
                            }
                        })
                        .collect();
                    body.push_str(&format!("struct {name} {{ {} }}\n", fields.join(", ")));
                }
                if let Some(vm) = reg.value_methods_entry_of(i) {
                    let vm_scope = vm.scope.as_deref().unwrap_or(DEFAULT_MODULE);
                    render_methods(&mut body, reg, vm_scope, module, name, &vm.methods);
                }
            }
            TypeDecl::Enum {
                name,
                variants,
                local,
            } => {
                // `@module`: the module's own enum (`fs.Error`), open to new variants.
                let attr = if *local { "@module " } else { "" };
                let scope = reg.decl_scope[i].as_deref().unwrap_or(DEFAULT_MODULE);
                let rendered_variants: Vec<String> = variants
                    .iter()
                    .map(|v| match &v.payload {
                        crate::types::VariantPayloadDesc::Unit => v.name.clone(),
                        crate::types::VariantPayloadDesc::Positional(tys) => {
                            let params: Vec<String> = tys
                                .iter()
                                .map(|t| reg.spelled(scope, module, t).to_string())
                                .collect();
                            format!("{}({})", v.name, params.join(", "))
                        }
                        crate::types::VariantPayloadDesc::Named(fields) => {
                            let params: Vec<String> = fields
                                .iter()
                                .map(|(n, t)| format!("{n}: {}", reg.spelled(scope, module, t)))
                                .collect();
                            format!("{}({})", v.name, params.join(", "))
                        }
                    })
                    .collect();
                body.push_str(&format!(
                    "{attr}enum {name} {{ {} }}\n",
                    rendered_variants.join(", ")
                ));
                if let Some(vm) = reg.value_methods_entry_of(i) {
                    let vm_scope = vm.scope.as_deref().unwrap_or(DEFAULT_MODULE);
                    render_methods(&mut body, reg, vm_scope, module, name, &vm.methods);
                }
            }
            TypeDecl::Class { name, shared, io } => {
                let attr = if *shared { "@host(shared)" } else { "@host" };
                let io = if *io { "@io " } else { "" };
                body.push_str(&format!("{io}{attr} class {name} {{}}\n"));
                let methods = reg
                    .classes
                    .iter()
                    .find(|c| {
                        c.name == *name && c.module.as_deref().unwrap_or(DEFAULT_MODULE) == module
                    })
                    .map(|c| c.methods.as_slice())
                    .unwrap_or_default();
                render_methods(&mut body, reg, module, module, name, methods);
            }
        }
    }
    // The types of other modules this module registered too (the same Rust type): its names
    // for them, so a script can write `module.Name` whichever module owns the type.
    let mut aliases: Vec<_> = reg.aliases.iter().filter(|a| a.0 == module).collect();
    aliases.sort_by_key(|a| order.get(&a.2).copied().unwrap_or(usize::MAX));
    for (_, name, i, _) in aliases {
        let owner = reg.owner_of(*i);
        if owner == DEFAULT_MODULE {
            body.push_str(&format!("type {name} = {name}\n"));
        } else {
            body.push_str(&format!(
                "type {name} = {}.{name}\n",
                crate::types::short_module_name(owner)
            ));
        }
    }
    let mut caps: Vec<Cap> = Vec::new();
    for f in fns.iter().filter(|f| f.module == module) {
        push_doc(&mut body, "", f.doc.as_deref());
        let mut line = String::new();
        if let Some(cap) = f.requires {
            line.push_str(&format!("@requires({cap}) "));
            if !caps.contains(&cap) {
                caps.push(cap);
            }
        }
        if let Some(message) = &f.deprecated {
            if message.is_empty() {
                line.push_str("@deprecated ");
            } else {
                line.push_str(&format!("@deprecated(\"{}\") ", escape_text(message)));
            }
        }
        if let Some(op) = &f.op {
            line.push_str(&format!("@op({op}) "));
        }
        if f.realtime {
            line.push_str("@realtime ");
        }
        if f.positional {
            line.push_str("@positional ");
        }
        let sig = SigDesc {
            params: f
                .sig
                .params
                .iter()
                .map(|t| reg.spelled(module, module, t))
                .collect(),
            ret: reg.spelled(module, module, &f.sig.ret),
        };
        let mut generics = Vec::new();
        for p in sig.params.iter().chain([&sig.ret]) {
            p.params(&mut generics);
        }
        for name in &f.extra_generics {
            if !generics.contains(name) {
                generics.push(name.clone());
            }
        }
        if f.typed {
            line.push_str("@typed ");
        }
        let params: Vec<String> = sig
            .params
            .iter()
            .enumerate()
            .map(|(i, t)| {
                let pname = match &f.names {
                    Some(names) => names[i].clone(),
                    None => param_name(i).to_string(),
                };
                match f.defaults.get(i).and_then(Option::as_ref) {
                    Some(d) => format!("{pname}: {t} = {}", d.format_cbi()),
                    None => format!("{pname}: {t}"),
                }
            })
            .collect();
        let generics = if generics.is_empty() {
            String::new()
        } else {
            format!("[{}]", generics.join(", "))
        };
        line.push_str(&format!("fn {}{generics}({})", f.name, params.join(", ")));
        if sig.ret != TypeDesc::Unit {
            line.push_str(&format!(" -> {}", sig.ret));
        }
        body.push_str(&line);
        body.push('\n');
    }
    caps.sort();
    let names: Vec<String> = caps.iter().map(|c| c.name().to_string()).collect();
    let hash = body_hash(&body);
    let text = format!(
        "{GENERATED}\n{}\n{body}",
        header_line_with(module, &hash, &names, &reg.uses_of(module))
    );
    Rendered { text, hash }
}

/// The hash a file's header declares, if it has a readable one.
pub(crate) fn declared_hash(text: &str) -> Option<String> {
    let line = text
        .lines()
        .find(|l| l.trim_start().starts_with("@interface("))?;
    let rest = &line[line.find("hash")?..];
    let start = rest.find('"')? + 1;
    let end = start + rest[start..].find('"')?;
    Some(rest[start..end].to_string())
}

/// Writes `text` to `path` unless the file already holds exactly that. Whether it wrote.
pub(crate) fn write_if_changed(path: &Path, text: &str) -> Result<bool, Error> {
    if std::fs::read_to_string(path).is_ok_and(|current| current == text) {
        return Ok(false);
    }
    std::fs::write(path, text).map_err(|e| Error::Io {
        path: path.display().to_string(),
        message: e.to_string(),
    })?;
    Ok(true)
}

/// An interface file read for checking (`colibri check --interface engine.cbi`).
#[derive(Clone, Debug)]
pub struct Interface {
    pub(crate) env: HostEnv,
    path: String,
    hash: String,
}

impl Interface {
    /// Parses interface text; `path` names it in messages.
    pub fn from_text(path: &str, text: &str) -> Result<Interface, Error> {
        let env = HostEnv::from_text(text).map_err(|message| Error::Interface {
            path: path.to_string(),
            message,
        })?;
        let hash = env
            .headers()
            .next()
            .map(|h| h.hash.clone())
            .unwrap_or_default();
        Ok(Interface {
            env,
            path: path.to_string(),
            hash,
        })
    }

    /// Reads and parses an interface file.
    pub fn read(path: impl AsRef<Path>) -> Result<Interface, Error> {
        let path = path.as_ref();
        // A package's manifest or lock is not an interface file: it is not read.
        if let Some(message) = colibri_check::package::not_a_script_plainly(path) {
            return Err(Error::Io {
                path: path.display().to_string(),
                message,
            });
        }
        let text = std::fs::read_to_string(path).map_err(|e| Error::Io {
            path: path.display().to_string(),
            message: e.to_string(),
        })?;
        Interface::from_text(&path.display().to_string(), &text)
    }

    /// The canonical text, printed back from what was parsed. For a file the host generated
    /// this is the file's text exactly.
    pub fn canonical_text(&self) -> String {
        self.env.canonical_texts().join("")
    }

    /// The hash in the file's header.
    pub fn hash(&self) -> &str {
        &self.hash
    }

    /// Where the interface came from.
    pub fn path(&self) -> &str {
        &self.path
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::types::TypeDesc;

    fn entry(name: &str, params: Vec<TypeDesc>, ret: TypeDesc, cap: Option<Cap>) -> HostFnEntry {
        let defaults = vec![None; params.len()];
        HostFnEntry {
            module: DEFAULT_MODULE.to_string(),
            name: name.to_string(),
            sig: SigDesc { params, ret },
            raw: std::rc::Rc::new(|_, _| unreachable!()),
            requires: cap,
            positional: true,
            names: None,
            typed: false,
            extra_generics: Vec::new(),
            deprecated: None,
            no_await: false,
            op: None,
            realtime: false,
            doc: None,
            defaults,
        }
    }

    #[test]
    fn prints_the_documented_shape() {
        let mut reg = TypeRegistry::new();
        let vec3 = reg.define_struct(
            "Vec3",
            vec![
                ("x", TypeDesc::F32),
                ("y", TypeDesc::F32),
                ("z", TypeDesc::F32),
            ],
        );
        let fns = vec![
            entry("spawn", vec![TypeDesc::F32, TypeDesc::F32], vec3, None),
            entry(
                "read_save",
                vec![TypeDesc::Str],
                TypeDesc::Result(Box::new(TypeDesc::Str)),
                Some(Cap::Fs),
            ),
        ];
        let out = render(&reg, &fns, &[], DEFAULT_MODULE);
        let lines: Vec<&str> = out.text.lines().collect();
        assert_eq!(lines[0], GENERATED);
        assert!(
            lines[1].starts_with("@interface(format = 1, module = \"host\", hash = \""),
            "{}",
            lines[1]
        );
        assert!(lines[1].ends_with("caps = [\"fs\"])"));
        assert_eq!(lines[2], "struct Vec3 { x: f32, y: f32, z: f32 }");
        assert_eq!(lines[3], "@positional fn spawn(a: f32, b: f32) -> Vec3");
        assert_eq!(
            lines[4],
            "@requires(fs) @positional fn read_save(a: str) -> Result[str]"
        );
        assert_eq!(declared_hash(&out.text), Some(out.hash.clone()));
        // The checker reads what is printed.
        assert!(HostEnv::from_text(&out.text).is_ok());
    }

    #[test]
    fn writing_happens_only_when_the_text_changed() {
        let dir = std::env::temp_dir().join(format!("colibri-iface-unit-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("a.cbi");
        assert!(write_if_changed(&path, "one").unwrap());
        assert!(!write_if_changed(&path, "one").unwrap());
        assert!(write_if_changed(&path, "two").unwrap());
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn rendered_docs_do_not_change_abi_hash_and_defaults_round_trip() {
        let mut reg_plain = TypeRegistry::new();
        reg_plain.define_struct("V", vec![("x", TypeDesc::Int)]);
        let mut reg_doc = reg_plain.clone();
        reg_doc.decl_docs[0] = Some("A value.".to_string());

        let mut f_plain = entry(
            "f",
            vec![TypeDesc::Int, TypeDesc::Option(Box::new(TypeDesc::Str))],
            TypeDesc::Int,
            None,
        );
        f_plain.positional = false;
        f_plain.names = Some(vec!["x".to_string(), "tag".to_string()]);
        f_plain.defaults = vec![Some(DefaultValue::Int(-3)), Some(DefaultValue::None)];

        let f_doc = HostFnEntry {
            module: f_plain.module.clone(),
            name: f_plain.name.clone(),
            sig: f_plain.sig.clone(),
            raw: f_plain.raw.clone(),
            requires: f_plain.requires,
            positional: f_plain.positional,
            names: f_plain.names.clone(),
            typed: f_plain.typed,
            extra_generics: f_plain.extra_generics.clone(),
            deprecated: f_plain.deprecated.clone(),
            no_await: f_plain.no_await,
            op: f_plain.op.clone(),
            realtime: f_plain.realtime,
            doc: Some("Adds something.\n\nDetails.".to_string()),
            defaults: f_plain.defaults.clone(),
        };

        let plain = render(&reg_plain, &[f_plain], &[], DEFAULT_MODULE);
        let documented = render(&reg_doc, &[f_doc], &[], DEFAULT_MODULE);
        assert_eq!(plain.hash, documented.hash);
        assert!(
            documented
                .text
                .contains("/// A value.\nstruct V { x: int }\n")
        );
        assert!(documented.text.contains("/// Adds something.\n///\n/// Details.\nfn f(x: int = -3, tag: Option[str] = none) -> int\n"));
        let parsed = HostEnv::from_text(&documented.text).unwrap();
        assert_eq!(parsed.canonical_texts(), [documented.text]);
    }

    #[test]
    fn struct_defaults_and_data_enums_render_and_round_trip() {
        use crate::types::EnumVariantDesc;

        let mut reg = TypeRegistry::new();
        reg.define_struct_with_defaults(
            "Cfg",
            vec![
                ("host", TypeDesc::Str, Some(DefaultValue::from("localhost"))),
                ("port", TypeDesc::Int, Some(DefaultValue::from(8080_i64))),
                ("offset", TypeDesc::Int, Some(DefaultValue::from(-5_i64))),
                ("tls", TypeDesc::Bool, Some(DefaultValue::from(false))),
                (
                    "tag",
                    TypeDesc::Option(Box::new(TypeDesc::Str)),
                    Some(DefaultValue::None),
                ),
            ],
        );
        reg.define_data_enum(
            "Event",
            vec![
                EnumVariantDesc::unit("Quit"),
                EnumVariantDesc::positional("Move", vec![TypeDesc::Int, TypeDesc::Int]),
                EnumVariantDesc::named("Resize", vec![("w", TypeDesc::Int), ("h", TypeDesc::Int)]),
            ],
        );
        let rendered = render(&reg, &[], &[], DEFAULT_MODULE);
        assert!(
            rendered.text.contains(
                "struct Cfg { host: str = \"localhost\", port: int = 8080, offset: int = -5, tls: bool = false, tag: Option[str] = none }\n"
            ),
            "{}",
            rendered.text
        );
        assert!(
            rendered
                .text
                .contains("enum Event { Quit, Move(int, int), Resize(w: int, h: int) }\n"),
            "{}",
            rendered.text
        );
        let parsed = HostEnv::from_text(&rendered.text).unwrap();
        assert_eq!(parsed.canonical_texts(), [rendered.text]);
    }

    #[test]
    fn shared_host_class_renders_and_rejects_mut_methods() {
        #[derive(Clone)]
        struct SharedToken(std::sync::Arc<str>);
        impl crate::HostType for SharedToken {
            const NAME: &'static str = "SharedToken";
            fn describe(d: &mut crate::TypeBuilder<'_, Self>) {
                d.shared();
                d.method("text", [], |this: &SharedToken| this.0.to_string());
            }
        }

        struct BadSharedMut(i64);
        impl Clone for BadSharedMut {
            fn clone(&self) -> Self {
                BadSharedMut(self.0)
            }
        }
        impl crate::HostType for BadSharedMut {
            const NAME: &'static str = "BadSharedMut";
            fn describe(d: &mut crate::TypeBuilder<'_, Self>) {
                d.shared();
                d.method_mut("bump", [], |this: &mut BadSharedMut| this.0 += 1);
            }
        }

        let mut reg = TypeRegistry::new();
        reg.define_host_type::<SharedToken>();
        assert!(reg.conflicts.is_empty(), "{:?}", reg.conflicts);
        let rendered = render(&reg, &[], &[], DEFAULT_MODULE);
        assert!(
            rendered
                .text
                .contains("@host(shared) class SharedToken {}\n"),
            "{}",
            rendered.text
        );
        let parsed = HostEnv::from_text(&rendered.text).unwrap();
        assert_eq!(parsed.canonical_texts(), [rendered.text]);

        let mut bad_reg = TypeRegistry::new();
        bad_reg.define_host_type::<BadSharedMut>();
        assert!(
            bad_reg
                .conflicts
                .iter()
                .any(|c| c.contains("cannot have `&mut self` methods")),
            "{:?}",
            bad_reg.conflicts
        );
    }
}

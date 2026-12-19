//! Choosing the roots of a build without naming a framework (realtime design 9.4.3 a): "these
//! functions" and "every class that implements this interface, these methods", resolved against the
//! checked program into the [`EntrySpec`]s [`super::emit_object`] takes. Nothing here knows any
//! plug-in format: a host package's build is one set of [`RootSpec`]s, and so is any other host's.

use colibri_check::hir::{FnId, Program, TypeDefKind};
use colibri_check::types::{Ty, TypeId};

use super::EntrySpec;

/// What to compile.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum RootSpec {
    /// The function with this name, as the program names it (`process`, or `dsp.process` for a
    /// function of a module).
    Function(String),
    /// For every non-generic class that implements `interface`, the named methods of the
    /// interface (each implementation's own, or the interface's default).
    Implementors {
        interface: String,
        methods: Vec<String>,
    },
}

/// How an entry is told from the others in the object's record.
///
/// A `Function` root has key `0` and the role `1 + its position among the Function specs`. An
/// implementor has the class's `TypeId` as key (never 0: ids 0 and 1 are `Option` and `Result`)
/// and the role `1 + the position of the method in the spec`. The same function twice under one
/// key, or two specs that would give the same `(key, role)`, are an error, and so is a root that
/// is not `@realtime`.
pub fn resolve_roots(prog: &Program, specs: &[RootSpec]) -> Result<Vec<EntrySpec>, String> {
    let mut out: Vec<EntrySpec> = Vec::new();
    let mut functions = 0u32;
    for spec in specs {
        match spec {
            RootSpec::Function(name) => {
                let Some(root) = prog.fn_by_name(name) else {
                    return Err(format!("no function `{name}` in the program"));
                };
                realtime(prog, root)?;
                functions += 1;
                push(
                    &mut out,
                    EntrySpec {
                        key: 0,
                        role: functions,
                        root,
                    },
                )?;
            }
            RootSpec::Implementors { interface, methods } => {
                implementors(prog, interface, methods, &mut out)?;
            }
        }
    }
    if out.is_empty() {
        return Err("nothing to compile: no root was given".to_string());
    }
    out.sort_by_key(|e| (e.key, e.role));
    Ok(out)
}

/// A root must be written `@realtime` (design 9.4.3 b: the build compiles "the `@realtime` call
/// graph"): the checker's rules for real-time code (6.2) then hold for all of it, and not only
/// what the compiler happens to refuse.
fn realtime(prog: &Program, root: FnId) -> Result<(), String> {
    let def = &prog.fns[root.0 as usize];
    if def.realtime {
        return Ok(());
    }
    Err(format!(
        "`{}` is not `@realtime`: a root of a build must be a `@realtime` function, so that the \
         checker's rules for real-time code hold for everything it calls; write `@realtime` \
         before it",
        def.name
    ))
}

fn push(out: &mut Vec<EntrySpec>, entry: EntrySpec) -> Result<(), String> {
    if out
        .iter()
        .any(|e| e.key == entry.key && e.role == entry.role)
    {
        return Err(format!(
            "two roots have the same key {} and role {}",
            entry.key, entry.role
        ));
    }
    // The same function under the same key twice is one root asked for twice (`--fn f --fn f`,
    // or a method named twice in one list). One function under several keys is not: the
    // interface's default method is the code of every class that does not have its own.
    if let Some(e) = out
        .iter()
        .find(|e| e.key == entry.key && e.root == entry.root)
    {
        return Err(format!(
            "the same function is a root twice (key {}, roles {} and {})",
            entry.key, e.role, entry.role
        ));
    }
    out.push(entry);
    Ok(())
}

/// The name a program writes for a type at an import site: `clap.Processor` for a type of the
/// module `clap` (or `dsp.filters.Block` for the module `dsp.filters`), the bare name for a type
/// of the entry file.
fn qualified_name(prog: &Program, id: TypeId) -> String {
    let t = &prog.types[id.0 as usize];
    match prog.type_modules.get(id.0 as usize) {
        Some(Some(m)) => format!("{m}.{}", t.name),
        _ => t.display_name().into_owned(),
    }
}

/// The interfaces `spelled` can mean: the bare name (of any module), or the name with its module
/// before it, as the program writes it at an import site, either by the last name of the module
/// (`clap.Processor`) or by all of it (`dsp.clap.Processor`). The module is the one the program
/// imports it by (its import path), not an alias given with `import m as a`.
fn interfaces_named(prog: &Program, spelled: &str) -> Vec<TypeId> {
    prog.types
        .iter()
        .enumerate()
        .filter(|(i, t)| {
            if !matches!(t.kind, TypeDefKind::Interface { .. }) {
                return false;
            }
            if t.name == spelled || t.display_name() == spelled {
                return true;
            }
            let Some(Some(m)) = prog.type_modules.get(*i) else {
                return false;
            };
            let last = m.rsplit('.').next().unwrap_or(m);
            spelled
                .strip_suffix(t.name.as_str())
                .and_then(|p| p.strip_suffix('.'))
                .is_some_and(|p| p == m || p == last)
        })
        .map(|(i, _)| TypeId(i as u32))
        .collect()
}

fn implementors(
    prog: &Program,
    interface: &str,
    methods: &[String],
    out: &mut Vec<EntrySpec>,
) -> Result<(), String> {
    if methods.is_empty() {
        return Err(format!(
            "the roots of the implementors of `{interface}` name no method"
        ));
    }
    let named = interfaces_named(prog, interface);
    // A bare name means the entry file's own interface when it has one by that name; an imported
    // module's must then be written with its module.
    let own: Vec<TypeId> = named
        .iter()
        .copied()
        .filter(|id| {
            prog.type_modules
                .get(id.0 as usize)
                .is_none_or(Option::is_none)
                && prog.types[id.0 as usize].name == interface
        })
        .collect();
    let iface = match (named.as_slice(), own.as_slice()) {
        (_, [one]) => *one,
        ([one], _) => *one,
        ([], _) => {
            let last = interface.rsplit('.').next().unwrap_or(interface);
            let mut hint: Vec<String> = interfaces_named(prog, last)
                .iter()
                .map(|id| format!("`{}`", qualified_name(prog, *id)))
                .collect();
            hint.sort();
            let hint = if interface.contains('.') && !hint.is_empty() {
                format!(
                    " (a module is named by its import path, not by an alias; the interfaces of \
                     that name are {})",
                    hint.join(", ")
                )
            } else {
                String::new()
            };
            return Err(format!("no interface `{interface}` in the program{hint}"));
        }
        (many, _) => {
            let mut spelled: Vec<String> = many
                .iter()
                .map(|id| format!("`{}`", qualified_name(prog, *id)))
                .collect();
            spelled.sort();
            return Err(format!(
                "`{interface}` names more than one interface: write the module's name before it \
                 ({})",
                spelled.join(", ")
            ));
        }
    };
    let TypeDefKind::Interface { methods: declared } = &prog.types[iface.0 as usize].kind else {
        unreachable!("chosen above");
    };
    let mut index = Vec::new();
    for m in methods {
        let Some(i) = declared.iter().position(|d| d.name == *m) else {
            return Err(format!("the interface `{interface}` has no method `{m}`"));
        };
        index.push(i);
    }
    let mut found = 0usize;
    for imp in prog.impls.iter().filter(|i| i.iface == iface && !i.derived) {
        let Ty::Adt(class, args) = &imp.target else {
            continue;
        };
        let def = &prog.types[class.0 as usize];
        if !matches!(def.kind, TypeDefKind::Class { .. }) {
            continue;
        }
        let class_name = qualified_name(prog, *class);
        if !args.is_empty() || !def.params.is_empty() {
            return Err(format!(
                "the class `{}` implements `{interface}` and is generic: a generic class has no \
                 compiled form of its own, so it cannot be a root",
                class_name
            ));
        }
        found += 1;
        for (role, &i) in index.iter().enumerate() {
            let Some(Some(root)) = imp.methods.get(i).copied() else {
                return Err(format!(
                    "the class `{}` has no code for `{interface}.{}`",
                    class_name, methods[role]
                ));
            };
            realtime(prog, FnId(root.0))?;
            push(
                out,
                EntrySpec {
                    key: u64::from(class.0),
                    role: 1 + role as u32,
                    root: FnId(root.0),
                },
            )?;
        }
    }
    if found == 0 {
        return Err(format!("no class implements `{interface}`"));
    }
    Ok(())
}

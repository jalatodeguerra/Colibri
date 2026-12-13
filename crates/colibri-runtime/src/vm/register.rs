//! Host function, type, constant, and module registration, plus interface rendering/validation.

use std::path::Path;

use colibri_check::HostEnv;
use colibri_check::host::{DEFAULT_MODULE, float_literal, is_module_name, is_std_module_name};

use crate::cap::Cap;
#[cfg(doc)]
use crate::convert::FromColibri;
use crate::error::Error;
use crate::host::{HostFn, RawHostFn, Registration};
use crate::iface::{self, ConstEntry, ConstValue, HostFnEntry, Rendered};
use crate::types::{RegistryCheckpoint, SigDesc, TypeDesc, TypeRegistry};

use super::{LazyModule, Vm};

/// Names a host function cannot take: they are built into the language.
const RESERVED_NAMES: &[&str] = &[
    "print",
    "panic",
    "assert",
    "assert_eq",
    "some",
    "ok",
    "err",
    "wait",
    "wait_until",
    "wait_real",
    "wait_for",
];

/// Marks a `Vm` as registering a module in one go for as long as it lives, also when the
/// registration panics.
struct BulkGuard<'a> {
    vm: &'a mut Vm,
    before: bool,
}

impl<'a> BulkGuard<'a> {
    fn new(vm: &'a mut Vm, module: &str) -> Self {
        let before = std::mem::replace(&mut vm.bulk, true);
        vm.registering.push(module.to_string());
        BulkGuard { vm, before }
    }
}

impl std::ops::Deref for BulkGuard<'_> {
    type Target = Vm;
    fn deref(&self) -> &Vm {
        self.vm
    }
}

impl std::ops::DerefMut for BulkGuard<'_> {
    fn deref_mut(&mut self) -> &mut Vm {
        self.vm
    }
}

impl Drop for BulkGuard<'_> {
    fn drop(&mut self) {
        self.vm.bulk = self.before;
        self.vm.registering.pop();
    }
}

/// Rolls a `TypeRegistry` back to its checkpoint if `describe` panics before disarming.
struct RegistryGuard<'a> {
    reg: &'a mut TypeRegistry,
    cp: Option<RegistryCheckpoint>,
}

impl<'a> RegistryGuard<'a> {
    fn begin(reg: &'a mut TypeRegistry, module: &str) -> Self {
        let cp = reg.checkpoint();
        reg.current_module = (module != DEFAULT_MODULE).then(|| module.to_string());
        RegistryGuard { reg, cp: Some(cp) }
    }

    fn disarm(mut self) -> RegistryCheckpoint {
        self.reg.current_module = None;
        self.cp.take().expect("checkpoint taken once")
    }
}

impl Drop for RegistryGuard<'_> {
    fn drop(&mut self) {
        if let Some(cp) = self.cp.take() {
            self.reg.rollback(cp);
        }
    }
}

impl Vm {
    // ---- host functions ----

    /// Makes a Rust function or closure callable from scripts as `name`, in the default `host`
    /// module, whose names are in scope without an import (EMBEDDING §1).
    ///
    /// The Colibri signature comes from the Rust one: parameters are [`FromColibri`] (up to
    /// eight, optionally after a leading `&mut Ctx`), the result [`crate::IntoColibri`];
    /// `Result<T, E>` becomes `Result[T]` with the message of `E`. A Rust panic becomes a
    /// Colibri panic. Parameters are named `a`, `b`, `c`, ...; scripts pass them by position.
    ///
    /// Registration is only possible before a program is loaded ([`Error::AlreadyLoaded`]).
    ///
    /// ```
    /// use colibri_runtime as colibri;
    ///
    /// # fn main() -> Result<(), colibri::Error> {
    /// let mut vm = colibri::Vm::new();
    /// vm.register_fn("double", |x: i64| x * 2)?;
    /// # Ok(())
    /// # }
    /// ```
    pub fn register_fn<Marker, F: HostFn<Marker>>(
        &mut self,
        name: &str,
        f: F,
    ) -> Result<Registration<'_>, Error> {
        self.register_inner(DEFAULT_MODULE, name, None, f)
    }

    /// Like [`Vm::register_fn`], with real parameter names, so a script may pass arguments by
    /// name (`submit(units: 1, priority: 2)`). One name per Rust parameter (not counting a leading
    /// `&mut Ctx`). `#[colibri::export] fn` generates a call to this.
    ///
    /// ```
    /// use colibri_runtime as colibri;
    ///
    /// # fn main() -> Result<(), colibri::Error> {
    /// let mut vm = colibri::Vm::new();
    /// vm.register_fn_named("area", ["width", "height"], |w: f64, h: f64| w * h)?;
    /// assert!(vm.interface_text().contains("fn area(width: float, height: float) -> float"));
    /// # Ok(())
    /// # }
    /// ```
    pub fn register_fn_named<Marker, F: HostFn<Marker>, const N: usize>(
        &mut self,
        name: &str,
        params: [&str; N],
        f: F,
    ) -> Result<Registration<'_>, Error> {
        let names = params.iter().map(ToString::to_string).collect();
        self.register_inner(DEFAULT_MODULE, name, Some(names), f)
    }

    /// The host module `name`, to register functions and types into. A script uses them after
    /// `import name` (`physics.step()`, or `import physics.{step}`), while what goes into the
    /// default module ([`Vm::register_fn`]) is in scope everywhere without an import. The module
    /// exists once something is registered into it.
    ///
    /// ```
    /// use colibri_runtime as colibri;
    ///
    /// # fn main() -> Result<(), colibri::Error> {
    /// let out = colibri::SharedBuffer::new();
    /// let mut vm = colibri::Vm::builder().stdout(Box::new(out.clone())).build();
    /// vm.module("physics").register_fn("gravity", || 9.81_f64)?;
    /// vm.load_source("a.colibri", "import physics\nprint(physics.gravity())\n")?;
    /// assert_eq!(out.contents(), "9.81\n");
    /// # Ok(())
    /// # }
    /// ```
    pub fn module(&mut self, name: &str) -> HostModule<'_> {
        let _ = self.materialize(name);
        HostModule {
            vm: self,
            name: name.to_string(),
            std: false,
        }
    }

    /// Gives back a name that `claim_binding` took, after a registration that failed.
    pub(crate) fn release_binding(&mut self, name: &str) {
        self.bound.retain(|b| b != name);
    }

    /// Claims `name` for one `#[colibri::module]` binding: a second claim of the same name is
    /// an error, even for a binding that registers only classes.
    pub(crate) fn claim_binding(&mut self, name: &str) -> Result<(), Error> {
        let fail = |message: String| Error::Registration {
            name: name.to_string(),
            message,
        };
        if let Some(e) = reserved(name) {
            return Err(e);
        }
        Self::check_module_name(name).map_err(fail)?;
        if name == DEFAULT_MODULE {
            return Err(fail(
                "a binding needs a module name of its own, not the default module".to_string(),
            ));
        }
        if self.bound.iter().any(|b| b == name) {
            return Err(fail(format!(
                "the module `{name}` is already registered: a binding registers once per `Vm`"
            )));
        }
        self.bound.push(name.to_string());
        Ok(())
    }

    /// The module `name` of the standard library: what `import name` and `import std.name`
    /// mean when no file or dependency of that name exists (ARCHITECTURE §13). It is a host
    /// module like any other whose interface name is `std.name`; this is how the `colibri-std`
    /// crate registers its modules, and it is the only way to get one: [`Vm::module`] refuses
    /// the reserved name `std`.
    pub fn std_module(&mut self, name: &str) -> HostModule<'_> {
        let name = format!("{}{name}", colibri_check::host::STD_PREFIX);
        // A failure is kept and reported by the load that imports the module.
        let _ = self.materialize(&name);
        HostModule {
            vm: self,
            name,
            std: true,
        }
    }

    /// Declares the standard module `name` without registering it: `register` runs the first
    /// time something needs the module (a program that imports it, [`Vm::std_module`] or
    /// [`Vm::module`] with its name, a session). Until then the module has a name, so
    /// `import` finds it and [`Vm::module_names`] lists it, and no interface text is
    /// generated, parsed or checked for it. `register` must register into `name` only (not
    /// enforced). A registration that fails (a host type of the embedder with the name of
    /// one of the module's) is an error of the load that imports the module.
    ///
    /// For the `colibri-std` crate; not part of the embedding API, hence hidden.
    #[doc(hidden)]
    pub fn lazy_std_module(&mut self, name: &str, register: fn(&mut Vm) -> Result<(), Error>) {
        let name = format!("{}{name}", colibri_check::host::STD_PREFIX);
        if self.pending.iter().any(|(n, _)| *n == name) || self.modules.contains(&name) {
            return;
        }
        self.note_module(&name);
        self.pending.push((name, register));
    }

    /// Declares the standard module `name` as Colibri source: `import name` and `import
    /// std.name` read `text` (once, when a program imports it) as the module `std.name`, with
    /// the file name `<std>/name.colibri`, unless a file or a dependency has that name. It is
    /// not a host module: nothing is registered and no interface is generated.
    ///
    /// For the `colibri-std` crate; not part of the embedding API, hence hidden.
    #[doc(hidden)]
    pub fn std_source_module(&mut self, name: &str, text: &'static str) {
        let name = format!("{}{name}", colibri_check::host::STD_PREFIX);
        if !self.source_modules.iter().any(|(n, _)| *n == name) {
            self.source_modules.push((name, text));
        }
    }

    /// Registers the module `name` if it was declared lazily and not registered yet. A module
    /// whose registration failed (now or earlier) reports that failure every time: what it
    /// had registered before failing stays, so it is not registered again.
    fn materialize(&mut self, name: &str) -> Result<(), Error> {
        if let Some(at) = self.registering.iter().position(|n| n == name) {
            let mut cycle: Vec<&str> = self.registering[at..].iter().map(String::as_str).collect();
            cycle.push(name);
            return Err(Error::Registration {
                name: name.to_string(),
                message: format!(
                    "the modules {} use each other in a cycle: a module can only use a module that does not use it back",
                    cycle.join(" -> ")
                ),
            });
        }
        if let Some((_, message)) = self.failed.iter().find(|(n, _)| n == name) {
            return Err(Error::Registration {
                name: name.to_string(),
                message: message.clone(),
            });
        }
        let Some(at) = self.pending.iter().position(|(n, _)| n == name) else {
            return Ok(());
        };
        let (_, register) = self.pending.remove(at);
        self.register_in_bulk(name, register)
    }

    /// Runs `register` for `module` with the interface check done once at its end. A failure
    /// (a host type of the embedder with the name of one of the module's, say) is an error
    /// of the load or call that needed the module, and is remembered. The module counts as
    /// failed while `register` runs, so that a panic in it leaves it failed too.
    fn register_in_bulk(&mut self, module: &str, register: LazyModule) -> Result<(), Error> {
        self.failed.push((
            module.to_string(),
            "its registration did not finish (it panicked)".to_string(),
        ));
        let at = self.failed.len() - 1;
        let result = {
            let mut guard = BulkGuard::new(self, module);
            register(&mut guard)
        };
        let outcome = result
            .map_err(|e| format!("registering the module failed: {e}"))
            .and_then(|()| {
                self.validate_interfaces(module)
                    .map_err(|m| format!("the interface of the module is not valid: {m}"))
            });
        match outcome {
            Ok(()) => {
                self.failed.remove(at);
                Ok(())
            }
            Err(message) => {
                self.failed[at].1 = message.clone();
                Err(Error::Registration {
                    name: module.to_string(),
                    message,
                })
            }
        }
    }

    /// Registers every module that was declared lazily and not registered yet; the first
    /// failure is returned (the others are still tried).
    #[doc(hidden)]
    pub fn materialize_all(&mut self) -> Result<(), Error> {
        let mut first = None;
        while let Some((name, register)) = self.pending.pop() {
            if let Err(e) = self.register_in_bulk(&name, register) {
                first.get_or_insert(e);
            }
        }
        // A module that failed on an earlier call is not tried again, but it is still failed.
        if first.is_none() {
            first = self
                .failed
                .first()
                .map(|(name, message)| Error::Registration {
                    name: name.clone(),
                    message: message.clone(),
                });
        }
        first.map_or(Ok(()), Err)
    }

    /// The error of a module the program imports whose registration failed earlier, the same
    /// one a load reports. Registers nothing.
    pub(super) fn check_imports_not_failed(
        &self,
        loaded: &colibri_check::package::Loaded,
    ) -> Result<(), Error> {
        use colibri_check::package::ImportTarget;
        for meta in &loaded.metas {
            for target in meta.imports.values() {
                if let ImportTarget::Host(name) = target
                    && let Some((_, message)) = self.failed.iter().find(|(n, _)| n == name)
                {
                    return Err(Error::Registration {
                        name: name.clone(),
                        message: message.clone(),
                    });
                }
            }
        }
        Ok(())
    }

    /// Registers the lazy modules that the program imports.
    pub(super) fn materialize_imports(
        &mut self,
        loaded: &colibri_check::package::Loaded,
    ) -> Result<(), Error> {
        if self.pending.is_empty() && self.failed.is_empty() {
            return Ok(());
        }
        use colibri_check::package::ImportTarget;
        for meta in &loaded.metas {
            for target in meta.imports.values() {
                if let ImportTarget::Host(name) = target {
                    self.materialize(name)?;
                }
            }
        }
        Ok(())
    }

    /// The names of the host modules that have an interface: `host` first, then the named
    /// ones in the order they were first registered into.
    pub fn module_names(&self) -> Vec<String> {
        let mut names = vec![DEFAULT_MODULE.to_string()];
        names.extend(self.modules.iter().cloned());
        names
    }

    /// The standard modules (`std.math`, ...) that have been registered: the lazy ones
    /// nothing has asked for yet are not among them. For tests of the lazy loading.
    #[doc(hidden)]
    pub fn registered_std_modules(&self) -> Vec<String> {
        self.modules
            .iter()
            .filter(|m| is_std_module_name(m) && !self.pending.iter().any(|(n, _)| n == *m))
            .cloned()
            .collect()
    }

    /// The part of a registration that depends on the function's type: its signature and its
    /// erased body. The rest is [`Vm::register_raw`], which is not generic (so it is compiled
    /// once, not once for each of the hundreds of functions the standard library registers).
    fn register_inner<Marker, F: HostFn<Marker>>(
        &mut self,
        module: &str,
        name: &str,
        names: Option<Vec<String>>,
        f: F,
    ) -> Result<Registration<'_>, Error> {
        self.register_raw(module, name, names, F::sig, f.into_raw())
    }

    fn register_raw(
        &mut self,
        module: &str,
        name: &str,
        names: Option<Vec<String>>,
        describe: fn(&mut TypeRegistry) -> SigDesc,
        raw: RawHostFn,
    ) -> Result<Registration<'_>, Error> {
        let fail = |message: String| Error::Registration {
            name: name.to_string(),
            message,
        };
        if self.program.is_some() && !self.bulk {
            return Err(Error::AlreadyLoaded);
        }
        Self::check_module_name(module).map_err(fail)?;
        if RESERVED_NAMES.contains(&name) {
            return Err(fail("this name is built into the language".to_string()));
        }
        if self
            .host_fns
            .iter()
            .any(|e| e.module == module && e.name == name)
            || self
                .host_consts
                .iter()
                .any(|e| e.module == module && e.name == name)
        {
            return Err(fail(format!(
                "the module `{module}` already has an item with this name"
            )));
        }
        // Edit in place under a checkpoint, so a failed (or panicking) registration rolls
        // back without cloning the whole registry on every call.
        let cp = {
            let guard = RegistryGuard::begin(&mut self.registry, module);
            let sig = describe(guard.reg);
            let cp = guard.disarm();
            if let Some(conflict) = self.registry.conflicts.first() {
                let message = conflict.clone();
                self.registry.rollback(cp);
                return Err(fail(message));
            }
            if let Some(names) = &names
                && names.len() != sig.params.len()
            {
                let message = format!(
                    "the function takes {} parameter(s) but {} name(s) were given",
                    sig.params.len(),
                    names.len()
                );
                self.registry.rollback(cp);
                return Err(fail(message));
            }
            let defaults = vec![None; sig.params.len()];
            self.host_fns.push(HostFnEntry {
                module: module.to_string(),
                name: name.to_string(),
                sig,
                raw,
                requires: None,
                positional: names.is_none(),
                names,
                typed: false,
                extra_generics: Vec::new(),
                deprecated: None,
                no_await: false,
                op: None,
                realtime: false,
                doc: None,
                defaults,
            });
            cp
        };
        let added = self.note_module(module);
        // Whatever the names or types, what is printed must read back.
        if let Err(message) = self.validate_registration(module) {
            self.host_fns.pop();
            self.registry.rollback(cp);
            self.forget_module(module, added);
            return Err(fail(message));
        }
        self.registry.commit(cp);
        let index = self.host_fns.len() - 1;
        Ok(Registration { vm: self, index })
    }

    /// Describes a struct, enum or host class to the interface without a function that
    /// mentions it, so scripts can use it as a type. A [`crate::HostType`] brings its methods
    /// along; one that a registered signature mentions is registered automatically.
    pub fn register_type<T: crate::IntoColibri>(&mut self) -> Result<(), Error> {
        self.register_type_in::<T>(DEFAULT_MODULE)
    }

    /// Registers the exported methods and static functions of a `#[colibri::export(value)]`
    /// struct or enum (`#[colibri::export] impl ValueType { .. }`) into the default `host`
    /// module, along with the type itself.
    pub fn register_value_methods<
        T: crate::class::ExportedMethods + crate::FromColibri + crate::IntoColibri,
    >(
        &mut self,
    ) -> Result<(), Error> {
        self.register_value_methods_in::<T>(DEFAULT_MODULE)
    }

    /// Registers methods and static functions for a `#[colibri::export(value)]` struct or enum
    /// into the default `host` module using a [`crate::ValueBuilder`].
    pub fn register_value_methods_with<T: crate::FromColibri + crate::IntoColibri + 'static>(
        &mut self,
        describe: impl FnOnce(&mut crate::class::ValueBuilder<'_, T>),
    ) -> Result<(), Error> {
        self.register_value_methods_with_in::<T>(DEFAULT_MODULE, describe)
    }

    fn register_value_methods_in<
        T: crate::class::ExportedMethods + crate::FromColibri + crate::IntoColibri,
    >(
        &mut self,
        module: &str,
    ) -> Result<(), Error> {
        self.describe_in(module, std::any::type_name::<T>(), |reg| {
            reg.define_exported_value_methods::<T>();
        })
    }

    fn register_value_methods_with_in<T: crate::FromColibri + crate::IntoColibri + 'static>(
        &mut self,
        module: &str,
        describe: impl FnOnce(&mut crate::class::ValueBuilder<'_, T>),
    ) -> Result<(), Error> {
        self.describe_in(module, std::any::type_name::<T>(), |reg| {
            reg.define_value_methods_with::<T>(describe);
        })
    }

    fn register_type_in<T: crate::IntoColibri>(&mut self, module: &str) -> Result<(), Error> {
        self.describe_in(module, std::any::type_name::<T>(), |reg| {
            // A class belongs to the module that first described it; naming it from another
            // module's signatures is what `uses` is for, not registering it again. A value
            // type is shared by every module that registers it, in whatever order, so it is
            // not refused here: describing it goes through the sharing path.
            reg.last_class = None;
            if let TypeDesc::Host(_) = T::ty(reg)
                && let Some(at) = reg.last_class
            {
                let class = &reg.classes[at];
                let home = class.module.as_deref().unwrap_or(DEFAULT_MODULE);
                if home != module {
                    let name = &class.name;
                    let how = if home == DEFAULT_MODULE {
                        "the default module".to_string()
                    } else {
                        format!("the module `{home}`")
                    };
                    reg.conflicts.push(format!(
                        "the class `{name}` belongs to {how}, which described it first: it cannot be registered into the module `{module}` too (name it in this module's signatures{})",
                        if home == DEFAULT_MODULE {
                            String::new()
                        } else {
                            format!(" after `uses(\"{home}\")`")
                        }
                    ));
                }
            }
        })
    }

    /// Lets `describe` declare types into the registry as `module`'s, and checks the result.
    fn describe_in(
        &mut self,
        module: &str,
        type_name: &str,
        describe: impl FnOnce(&mut TypeRegistry),
    ) -> Result<(), Error> {
        let fail = |message: String| Error::Registration {
            name: type_name.to_string(),
            message,
        };
        if self.program.is_some() && !self.bulk {
            return Err(Error::AlreadyLoaded);
        }
        Self::check_module_name(module).map_err(fail)?;
        let cp = {
            let guard = RegistryGuard::begin(&mut self.registry, module);
            describe(guard.reg);
            let cp = guard.disarm();
            if let Some(conflict) = self.registry.conflicts.first() {
                let message = conflict.clone();
                self.registry.rollback(cp);
                return Err(fail(message));
            }
            cp
        };
        let added = self.note_module(module);
        // Whatever the names, what is printed must read back.
        if let Err(message) = self.validate_registration(module) {
            self.registry.rollback(cp);
            self.forget_module(module, added);
            return Err(fail(message));
        }
        self.registry.commit(cp);
        Ok(())
    }

    /// Declares that `user`'s interface names types of the module `used`.
    fn declare_use(&mut self, user: &str, used: &str) -> Result<(), Error> {
        let fail = |message: String| Error::Registration {
            name: used.to_string(),
            message,
        };
        if self.program.is_some() && !self.bulk {
            return Err(Error::AlreadyLoaded);
        }
        Self::check_module_name(used).map_err(fail)?;
        if user == DEFAULT_MODULE {
            return Err(fail(
                "the default module cannot name another module's types: its interface is in the scope of every module, which has no way to say where `Name` comes from; put the function in a named module that uses it".to_string(),
            ));
        }
        if used == DEFAULT_MODULE {
            return Err(fail(
                "the types of the default module are in every module's scope and need no declaration".to_string(),
            ));
        }
        if used == user {
            return Err(fail("a module's own types need no declaration".to_string()));
        }
        // A standard module that was declared and not registered yet is registered now: what
        // a module uses exists before the module is described, and a program that imports
        // only the user gets both.
        self.materialize(used)?;
        if !self.modules.iter().any(|m| m == used) {
            return Err(fail(format!(
                "the module `{used}` has nothing registered: register its types before the module `{user}` that uses them"
            )));
        }
        let short = |m: &str| m.rsplit('.').next().unwrap_or(m).to_string();
        let already = self.registry.uses_of(user);
        if already.iter().any(|u| u == used) {
            return Ok(());
        }
        if let Some(other) = already.iter().find(|u| short(u) == short(used)) {
            return Err(fail(format!(
                "the module `{user}` already uses `{other}`, which is also written `{}` in an interface",
                short(used)
            )));
        }
        let pushed_entry = match self.registry.uses.iter_mut().find(|(m, _)| m == user) {
            Some((_, list)) => {
                list.push(used.to_string());
                false
            }
            None => {
                self.registry
                    .uses
                    .push((user.to_string(), vec![used.to_string()]));
                true
            }
        };
        let added = self.note_module(user);
        if let Err(message) = self.validate_registration(user) {
            if pushed_entry {
                self.registry.uses.pop();
            } else if let Some((_, list)) = self.registry.uses.iter_mut().find(|(m, _)| m == user) {
                list.pop();
            }
            self.forget_module(user, added);
            return Err(fail(message));
        }
        Ok(())
    }

    fn check_module_name(module: &str) -> Result<(), String> {
        if module == DEFAULT_MODULE {
            return Ok(());
        }
        if is_std_module_name(module) {
            return Ok(());
        }
        if !is_module_name(module) || module == "std" {
            return Err(format!(
                "`{module}` is not a usable module name: use letters, digits and `_` (and not `std`, which is the standard library)"
            ));
        }
        Ok(())
    }

    /// Remembers that `module` has something registered; whether it was new.
    fn note_module(&mut self, module: &str) -> bool {
        if module == DEFAULT_MODULE || self.modules.iter().any(|m| m == module) {
            return false;
        }
        self.modules.push(module.to_string());
        true
    }

    fn forget_module(&mut self, module: &str, added: bool) {
        if added {
            self.modules.retain(|m| m != module);
        }
    }

    /// [`Vm::validate_interfaces`] after one registration, unless the module is being
    /// registered in one go.
    fn validate_registration(&self, touched: &str) -> Result<(), String> {
        if self.bulk {
            Ok(())
        } else {
            self.validate_interfaces(touched)
        }
    }

    /// Prints every module's interface and reads it back, and checks that every type a
    /// signature mentions is one the interface text can name: the module's own, the default
    /// module's, or one of a module it declared it uses (`HostModule::uses`). No signature can
    /// name a module enum.
    ///
    /// `touched` is the module that just got a registration: another module's text does not
    /// change with it, so only that one is printed and read back (all of them when it is the
    /// default module, whose types the others may mention). This keeps registering a library
    /// of many functions linear and not quadratic, which dominates the start of a script.
    fn validate_interfaces(&self, touched: &str) -> Result<(), String> {
        // A type that changed owner changes the text of every module that names it.
        let moved = self.registry.moved.replace(false);
        if touched == DEFAULT_MODULE || moved {
            for module in self.module_names() {
                HostEnv::from_text(&self.rendered_module(&module).text)?;
            }
        } else {
            HostEnv::from_text(&self.rendered_module(touched).text)?;
        }
        let reg = &self.registry;
        let check = |module: &str, sig: &crate::types::SigDesc, what: &str| -> Result<(), String> {
            let mut names = Vec::new();
            for p in &sig.params {
                p.mentions(&mut names);
            }
            sig.ret.mentions(&mut names);
            for n in names {
                if reg.is_module_enum_name(n) {
                    return Err(format!(
                        "{what} mentions the module enum `{n}`; a module's functions return the erased `Error` (a module enum is recovered with `is` and `as`), and no signature can name a module enum"
                    ));
                }
                reg.resolve(module, n)
                    .map_err(|why| format!("{what} mentions the type `{n}`: {why}"))?;
            }
            Ok(())
        };
        for f in &self.host_fns {
            check(&f.module, &f.sig, &format!("the function `{}`", f.name))?;
        }
        for c in &reg.classes {
            let module = c.module.as_deref().unwrap_or(DEFAULT_MODULE);
            for m in &c.methods {
                check(
                    module,
                    &m.sig,
                    &format!("the method `{}.{}`", c.name, m.name),
                )?;
            }
        }
        for vm in &reg.value_methods {
            let Some(idx) = reg.decl_rust.iter().position(|r| *r == Some(vm.any)) else {
                continue;
            };
            let module = vm.scope.as_deref().unwrap_or(DEFAULT_MODULE);
            let type_name = reg.decls[idx].name();
            for m in &vm.methods {
                check(
                    module,
                    &m.sig,
                    &format!("the method `{type_name}.{}`", m.name),
                )?;
            }
        }
        for (i, d) in reg.decls.iter().enumerate() {
            let module = reg.decl_scope[i].as_deref().unwrap_or(DEFAULT_MODULE);
            match d {
                crate::types::TypeDecl::Struct { name, fields, .. } => {
                    for (field, ty) in fields {
                        let sig = crate::types::SigDesc {
                            params: vec![ty.clone()],
                            ret: crate::types::TypeDesc::Unit,
                        };
                        check(module, &sig, &format!("the field `{name}.{field}`"))?;
                    }
                }
                crate::types::TypeDecl::Enum { name, variants, .. } => {
                    for v in variants {
                        let check_ty = |ty: &TypeDesc| {
                            let sig = crate::types::SigDesc {
                                params: vec![ty.clone()],
                                ret: crate::types::TypeDesc::Unit,
                            };
                            check(module, &sig, &format!("the variant `{name}.{}`", v.name))
                        };
                        match &v.payload {
                            crate::types::VariantPayloadDesc::Unit => {}
                            crate::types::VariantPayloadDesc::Positional(tys) => {
                                for ty in tys {
                                    check_ty(ty)?;
                                }
                            }
                            crate::types::VariantPayloadDesc::Named(fields) => {
                                for (_, ty) in fields {
                                    check_ty(ty)?;
                                }
                            }
                        }
                    }
                }
                crate::types::TypeDecl::Class { .. } => {}
            }
        }
        Ok(())
    }

    /// Whether the host function `name` of `module` never waits for anything outside the
    /// program (a pure one): the VM calls it from a coroutine without a native stack of its
    /// own, which any other function gets so that the coroutine can wait inside it.
    fn is_no_await(&self, module: &str, name: &str) -> bool {
        let class = name.split_once('.').map(|(c, _)| format!("{c}.*"));
        self.no_await.iter().any(|(m, waiting)| {
            m == module
                && !waiting
                    .iter()
                    .any(|w| w == name || class.as_deref() == Some(w.as_str()))
        })
    }

    /// Declares that the functions of the standard module `name` never wait for anything
    /// outside the program, except the ones in `waiting` (a function name, or `Class.*` for
    /// the methods of a class). A host function of any other module may wait. For the
    /// `colibri-std` crate; not part of the embedding API, hence hidden.
    #[doc(hidden)]
    pub fn no_await_module(&mut self, name: &str, waiting: &[&str]) {
        self.no_await.push((
            format!("{}{name}", colibri_check::host::STD_PREFIX),
            waiting.iter().map(|w| w.to_string()).collect(),
        ));
    }

    /// The raw function that implements the host function or method `name` (`World.step`), the
    /// capability it needs, and whether it never suspends its caller.
    pub(super) fn find_raw(
        &self,
        module: &str,
        name: &str,
    ) -> Option<(crate::host::RawHostFn, Option<Cap>, bool)> {
        let pure = self.is_no_await(module, name);
        let marked = |e: &HostFnEntry| e.no_await || pure;
        if let Some(entry) = self
            .host_fns
            .iter()
            .find(|e| e.module == module && e.name == name)
        {
            return Some((entry.raw.clone(), entry.requires, marked(entry)));
        }
        let (class, method) = name.split_once('.')?;
        if let Some(found) = self
            .registry
            .classes
            .iter()
            .find(|c| c.name == class && c.module.as_deref().unwrap_or(DEFAULT_MODULE) == module)
            .and_then(|c| c.methods.iter().find(|m| m.name == method))
        {
            return Some((found.raw.clone(), None, pure || found.no_await));
        }
        let found = self.registry.find_value_method(module, class, method)?;
        Some((found.raw.clone(), None, pure || found.no_await))
    }

    pub(crate) fn set_typed(&mut self, index: usize) -> Result<(), Error> {
        let Some(entry) = self.host_fns.get_mut(index) else {
            return Ok(());
        };
        let mut generics = Vec::new();
        for t in entry.sig.params.iter().chain([&entry.sig.ret]) {
            t.params(&mut generics);
        }
        if generics.is_empty() {
            return Err(Error::Registration {
                name: entry.name.clone(),
                message: "`typed` is for a generic function: a parameter or the result must be a `Value`, which stands for the type `T`".to_string(),
            });
        }
        entry.typed = true;
        Ok(())
    }

    pub(crate) fn set_type_param(&mut self, index: usize, name: &str) {
        if let Some(entry) = self.host_fns.get_mut(index) {
            if !entry.extra_generics.iter().any(|n| n == name) {
                entry.extra_generics.push(name.to_string());
            }
            entry.typed = true;
        }
    }

    /// Registers the constant `name` in `module`.
    fn register_const_in(
        &mut self,
        module: &str,
        name: &str,
        value: ConstValue,
    ) -> Result<(), Error> {
        let fail = |message: String| Error::Registration {
            name: name.to_string(),
            message,
        };
        if self.program.is_some() && !self.bulk {
            return Err(Error::AlreadyLoaded);
        }
        Self::check_module_name(module).map_err(fail)?;
        if module == DEFAULT_MODULE {
            return Err(fail(
                "constants belong to a named module (`vm.module(..)`)".to_string(),
            ));
        }
        if let ConstValue::Float(v) = value
            && float_literal(v).is_none()
        {
            return Err(fail(format!(
                "{v:?} cannot be written as a constant: use a finite number that is not negative, between 1e-4 and 1e15"
            )));
        }
        let taken = self
            .host_fns
            .iter()
            .any(|e| e.module == module && e.name == name)
            || self
                .host_consts
                .iter()
                .any(|e| e.module == module && e.name == name);
        if taken {
            return Err(fail(format!(
                "the module `{module}` already has an item with this name"
            )));
        }
        self.host_consts.push(ConstEntry {
            module: module.to_string(),
            name: name.to_string(),
            value,
            doc: None,
        });
        let added = self.note_module(module);
        if let Err(message) = self.validate_registration(module) {
            self.host_consts.pop();
            self.forget_module(module, added);
            return Err(fail(message));
        }
        Ok(())
    }

    pub(crate) fn set_deprecated(&mut self, index: usize, message: &str) {
        if let Some(entry) = self.host_fns.get_mut(index) {
            entry.deprecated = Some(message.to_string());
        }
    }

    pub(crate) fn set_realtime(&mut self, index: usize) {
        if let Some(entry) = self.host_fns.get_mut(index) {
            entry.realtime = true;
        }
    }

    pub(crate) fn set_op(&mut self, index: usize, name: &str) -> Result<(), Error> {
        let Some(entry) = self.host_fns.get_mut(index) else {
            return Ok(());
        };
        let fail = |message: String| Error::Registration {
            name: entry.name.clone(),
            message,
        };
        if !colibri_check::host::is_std_module_name(&entry.module) {
            return Err(fail(
                "only a function of a standard module can be an `op`".into(),
            ));
        }
        let Some(f) = colibri_check::hir::MathFn::from_name(name) else {
            return Err(fail(format!("`{name}` is not an operation of the VM")));
        };
        let floats = entry.sig.params.len() == f.arity()
            && entry
                .sig
                .params
                .iter()
                .chain([&entry.sig.ret])
                .all(|t| matches!(t, crate::types::TypeDesc::Float));
        if !floats {
            return Err(fail(format!(
                "the operation `{name}` takes {} `float`(s) and returns a `float`",
                f.arity()
            )));
        }
        entry.op = Some(name.to_string());
        Ok(())
    }

    pub(crate) fn set_no_await(&mut self, index: usize) {
        if let Some(entry) = self.host_fns.get_mut(index) {
            entry.no_await = true;
        }
    }

    pub(crate) fn set_requires(&mut self, index: usize, cap: Cap) {
        if let Some(entry) = self.host_fns.get_mut(index) {
            entry.requires = Some(cap);
        }
    }

    pub(crate) fn set_doc(&mut self, index: usize, doc: String) {
        if let Some(entry) = self.host_fns.get_mut(index) {
            entry.doc = Some(doc);
        }
    }

    pub(crate) fn set_default(
        &mut self,
        index: usize,
        param: &str,
        value: crate::iface::DefaultValue,
    ) -> Result<(), Error> {
        let Some(entry) = self.host_fns.get(index) else {
            return Ok(());
        };
        let fn_name = entry.name.clone();
        let module = entry.module.clone();
        let fail = |message: String| Error::Registration {
            name: fn_name.clone(),
            message,
        };
        if self.program.is_some() && !self.bulk {
            return Err(Error::AlreadyLoaded);
        }
        let pos = match &entry.names {
            Some(names) => names.iter().position(|n| n == param),
            None => (0..entry.sig.params.len()).find(|&i| {
                let mut buf = [0u8; 4];
                crate::iface::param_name(i).encode_utf8(&mut buf) == param
            }),
        };
        let Some(pos) = pos else {
            return Err(fail(format!("unknown parameter `{param}`")));
        };
        value
            .check_compatible(&entry.sig.params[pos])
            .map_err(|msg| fail(format!("parameter `{param}`: {msg}")))?;
        let old = self.host_fns[index].defaults[pos].clone();
        self.host_fns[index].defaults[pos] = Some(value);
        if let Err(message) = self.validate_registration(&module) {
            self.host_fns[index].defaults[pos] = old;
            return Err(fail(message));
        }
        Ok(())
    }

    // ---- interface files ----

    fn rendered(&self) -> Rendered {
        self.rendered_module(DEFAULT_MODULE)
    }

    pub(super) fn rendered_module(&self, module: &str) -> Rendered {
        iface::render(&self.registry, &self.host_fns, &self.host_consts, module)
    }

    /// Refuses a function or method marked realtime whose signature `@realtime` code could not
    /// call (real-time design 6.2: numbers, bools, buffers, views and host objects in; a number,
    /// a bool, a view or a host object out). `module` limits the check to one module. The marks
    /// are set after the function is registered, so the check runs when the program is loaded
    /// and when an interface is written, not at the registration.
    pub(super) fn check_realtime_marks(&self, module: Option<&str>) -> Result<(), Error> {
        let mine = |m: &str| module.is_none_or(|only| only == m);
        let refuse = |name: String, problem: String| Error::Registration {
            message: format!(
                "it is marked realtime but {problem}: a realtime function takes numbers, bools, buffers, views and host objects, and returns a number, a bool, a view or a host object that already exists"
            ),
            name,
        };
        for f in self
            .host_fns
            .iter()
            .filter(|f| f.realtime && mine(&f.module))
        {
            if let Some(problem) = f.sig.realtime_problem() {
                return Err(refuse(f.name.clone(), problem));
            }
        }
        for c in &self.registry.classes {
            if !mine(c.module.as_deref().unwrap_or(DEFAULT_MODULE)) {
                continue;
            }
            for m in c.methods.iter().filter(|m| m.realtime) {
                if let Some(problem) = m.sig.realtime_problem() {
                    return Err(refuse(format!("{}.{}", c.name, m.name), problem));
                }
            }
        }
        Ok(())
    }

    /// The canonical interface (`.cbi`) text of what the host registered: the text the checker
    /// reads, and what [`Vm::write_interface`] writes.
    pub fn interface_text(&self) -> String {
        self.rendered().text
    }

    /// The hash of the interface: FNV-1a 64 over its canonical body, as sixteen hex digits. It
    /// changes whenever a registered signature or type does, and only then.
    pub fn interface_hash(&self) -> String {
        self.rendered().hash
    }

    /// Writes the interface text to `path` unless the file already holds exactly that, so a
    /// build that regenerates it does not touch an unchanged file. Whether it wrote.
    pub fn write_interface(&self, path: impl AsRef<Path>) -> Result<bool, Error> {
        self.check_realtime_marks(None)?;
        iface::write_if_changed(path.as_ref(), &self.interface_text())
    }

    /// Checks that the file at `path` is the interface of what the host registered, for a CI
    /// check that a committed `.cbi` is current: [`Error::InterfaceMismatch`] when it is not.
    pub fn verify_interface(&self, path: impl AsRef<Path>) -> Result<(), Error> {
        self.check_realtime_marks(None)?;
        self.verify_text(path.as_ref(), &self.rendered())
    }

    fn verify_text(&self, path: &Path, rendered: &Rendered) -> Result<(), Error> {
        let found = std::fs::read_to_string(path).map_err(|e| Error::Io {
            path: path.display().to_string(),
            message: e.to_string(),
        })?;
        if found == rendered.text {
            return Ok(());
        }
        Err(Error::InterfaceMismatch {
            path: path.display().to_string(),
            expected: rendered.hash.clone(),
            found: iface::declared_hash(&found),
        })
    }

    /// The text of the interface of each host module, as the checker reads it.
    pub(super) fn iface_texts(&self) -> Vec<(String, String)> {
        self.module_names()
            .into_iter()
            .map(|module| {
                let text = self.rendered_module(&module).text;
                (module, text)
            })
            .collect()
    }

    /// The interface as the checker reads it, with the host's grants.
    pub(super) fn host_env_from(&self, iface: &[(String, String)]) -> Result<HostEnv, Error> {
        let mut env = HostEnv::new();
        for (_, text) in iface {
            let one = HostEnv::from_text(text).map_err(Error::Internal)?;
            env.merge(one);
        }
        for cap in self.caps.iter() {
            env.grant(cap.name());
        }
        env.set_web(self.cfg.os == colibri_check::package::WEB_OS);
        Ok(env)
    }
}

/// The name a binding crate gives the type of its registration function's parameter
/// (`fn physics(m: &mut colibri::Module<'_>)`, see `#[colibri::module]`).
pub type Module<'a> = HostModule<'a>;

/// A host module: a namespace of functions and types that scripts reach with `import`
/// ([`Vm::module`]).
pub struct HostModule<'vm> {
    vm: &'vm mut Vm,
    name: String,
    /// Made by [`Vm::std_module`].
    std: bool,
}

/// The error for registering into the reserved module name `std` (or `std.x`) through
/// [`Vm::module`]: only [`Vm::std_module`] makes those.
fn reserved(name: &str) -> Option<Error> {
    (name == "std" || name.starts_with("std.")).then(|| Error::Registration {
        name: name.to_string(),
        message: "the module name `std` is reserved for the standard library".to_string(),
    })
}

impl HostModule<'_> {
    /// The module's name, as `import` writes it (`std.math` for a standard library module,
    /// which `import math` also reaches).
    pub fn name(&self) -> &str {
        &self.name
    }

    fn guard(&self) -> Result<(), Error> {
        match reserved(&self.name) {
            Some(e) if !self.std => Err(e),
            _ => Ok(()),
        }
    }

    /// Registers the constant `NAME: float = value` in this module (`math.PI`). The value must
    /// be finite, not negative and writable as a plain decimal literal.
    pub fn register_const_float(&mut self, name: &str, value: f64) -> Result<(), Error> {
        self.guard()?;
        self.vm
            .register_const_in(&self.name, name, ConstValue::Float(value))
    }

    /// Registers the constant `NAME: int = value` in this module.
    pub fn register_const_int(&mut self, name: &str, value: i64) -> Result<(), Error> {
        self.guard()?;
        let Ok(value) = u64::try_from(value) else {
            return Err(Error::Registration {
                name: name.to_string(),
                message: "a constant cannot be negative".to_string(),
            });
        };
        self.vm
            .register_const_in(&self.name, name, ConstValue::Int(value))
    }

    /// Registers the host class `T` in this module: [`HostModule::register_type`] under the
    /// name a binding crate uses (`m.add_class::<World>()?`).
    pub fn add_class<T: crate::IntoColibri>(&mut self) -> Result<(), Error> {
        self.register_type::<T>()
    }

    /// Registers an exported function in this module: the `export` item that
    /// `#[colibri::export] fn name` writes next to the function (`m.add_fn(name::export)?`).
    pub fn add_fn(
        &mut self,
        export: impl FnOnce(&mut HostModule<'_>) -> Result<(), Error>,
    ) -> Result<(), Error> {
        self.guard()?;
        export(self)
    }

    /// Like [`Vm::register_fn`], into this module.
    pub fn register_fn<Marker, F: HostFn<Marker>>(
        &mut self,
        name: &str,
        f: F,
    ) -> Result<Registration<'_>, Error> {
        self.guard()?;
        self.vm.register_inner(&self.name, name, None, f)
    }

    /// Like [`Vm::register_fn_named`], into this module.
    pub fn register_fn_named<Marker, F: HostFn<Marker>, const N: usize>(
        &mut self,
        name: &str,
        params: [&str; N],
        f: F,
    ) -> Result<Registration<'_>, Error> {
        self.guard()?;
        let names = params.iter().map(ToString::to_string).collect();
        self.vm.register_inner(&self.name, name, Some(names), f)
    }

    /// Like [`Vm::register_type`], into this module. A type belongs to the module that first
    /// describes it, and a module's signatures may mention only its own types and those of the
    /// default `host` module (anything else is [`Error::Registration`]).
    pub fn register_type<T: crate::IntoColibri>(&mut self) -> Result<(), Error> {
        self.guard()?;
        self.vm.register_type_in::<T>(&self.name)
    }

    /// Registers the exported methods and static functions of a `#[colibri::export(value)]`
    /// struct or enum (`#[colibri::export] impl ValueType { .. }`) into this module, along with
    /// the type itself.
    pub fn register_value_methods<
        T: crate::class::ExportedMethods + crate::FromColibri + crate::IntoColibri,
    >(
        &mut self,
    ) -> Result<(), Error> {
        self.guard()?;
        self.vm.register_value_methods_in::<T>(&self.name)
    }

    /// Like [`HostModule::register_value_methods`], under the name a binding crate uses
    /// (`m.add_value_methods::<Vec3>()?`).
    pub fn add_value_methods<
        T: crate::class::ExportedMethods + crate::FromColibri + crate::IntoColibri,
    >(
        &mut self,
    ) -> Result<(), Error> {
        self.register_value_methods::<T>()
    }

    /// Registers methods and static functions for a `#[colibri::export(value)]` struct or enum
    /// into this module using a [`crate::ValueBuilder`].
    pub fn register_value_methods_with<T: crate::FromColibri + crate::IntoColibri + 'static>(
        &mut self,
        describe: impl FnOnce(&mut crate::class::ValueBuilder<'_, T>),
    ) -> Result<(), Error> {
        self.guard()?;
        self.vm
            .register_value_methods_with_in::<T>(&self.name, describe)
    }

    /// Declares that this module's interface names types of the module `module` (`std.json`
    /// for the standard library's, as [`Vm::module`] and [`Vm::std_module`] name them): a
    /// function or method of this module may then take or return its classes (a class that
    /// the Rust type implements, found by [`TypeRegistry::define_host_type`] and written
    /// `json.Value` in the interface) and its structs ([`TypeRegistry::foreign_type`]).
    /// Without this declaration, registering a signature that mentions another module's type is
    /// an [`Error::Registration`] that names the missing declaration.
    ///
    /// The module `module` must have something registered: one of the standard library that
    /// was declared and not registered yet is registered now, so a program that imports only
    /// this module still gets both, and before this module's own items, so that the types
    /// exist when they are mentioned. The module's interface file lists what it uses
    /// (`uses = ["std.json"]` in the header), and `colibri check --interface` then needs the
    /// other file too. Not for the default module, whose names are in every module's scope.
    pub fn uses(&mut self, module: &str) -> Result<(), Error> {
        self.guard()?;
        self.vm.declare_use(&self.name, module)
    }

    /// Declares the payload-free enum `name` with these variants as this module's own type
    /// (`fs.Error`): scripts write `fs.Error` and `.NotFound`, and another module may declare
    /// an enum of the same name. Host functions return an error that carries one of its
    /// variants with [`TypedError`], and a script recovers it with `e.is[fs.Error]()` and
    /// `e.as[fs.Error]()`. The module's signatures cannot mention the enum.
    ///
    /// Refused with [`Error::Registration`]: the default module (`vm.module("host")`, whose
    /// names every script sees: it has no `fs.` to tell two `Error`s apart), a name the
    /// language or its prelude already declares (`Option`, `Result`, `Show`, ..; only `Error`
    /// is for modules to reuse), a name that another host type of any module already uses (or
    /// uses later: a module enum's bare name is its own), no variants, a variant twice, and a
    /// name or variant that is not an identifier.
    pub fn register_module_enum(&mut self, name: &str, variants: &[&str]) -> Result<(), Error> {
        self.guard()?;
        let fail = |message: String| Error::Registration {
            name: name.to_string(),
            message,
        };
        if self.name == DEFAULT_MODULE {
            return Err(fail(
                "a module enum belongs to a named module (`vm.module(\"disk\")`): the default module's names are in every script's scope without a module name to tell them apart".to_string(),
            ));
        }
        if !is_module_name(name) {
            return Err(fail("this is not a type name".to_string()));
        }
        if name != "Error" && colibri_check::is_reserved_type_name(name) {
            return Err(fail(format!(
                "`{name}` is a type of the language or its prelude and cannot be redefined"
            )));
        }
        if variants.is_empty() {
            return Err(fail("an enum needs at least one variant".to_string()));
        }
        for (i, v) in variants.iter().enumerate() {
            if !is_module_name(v) {
                return Err(fail(format!("`{v}` is not a variant name")));
            }
            if variants[..i].contains(v) {
                return Err(fail(format!("the variant `{v}` is declared twice")));
            }
        }
        self.vm.describe_in(&self.name, name, |reg| {
            let _ = reg.define_module_enum(name, variants);
        })
    }

    /// The canonical interface (`.cbi`) text of this module (see [`Vm::interface_text`]).
    pub fn interface_text(&self) -> String {
        self.vm.rendered_module(&self.name).text
    }

    /// The hash of this module's interface (see [`Vm::interface_hash`]).
    pub fn interface_hash(&self) -> String {
        self.vm.rendered_module(&self.name).hash
    }

    /// Writes this module's interface to `path` unless it already holds exactly that.
    pub fn write_interface(&self, path: impl AsRef<Path>) -> Result<bool, Error> {
        self.vm.check_realtime_marks(Some(&self.name))?;
        iface::write_if_changed(path.as_ref(), &self.interface_text())
    }

    /// Checks that the file at `path` is this module's interface (see
    /// [`Vm::verify_interface`]).
    pub fn verify_interface(&self, path: impl AsRef<Path>) -> Result<(), Error> {
        self.vm.check_realtime_marks(Some(&self.name))?;
        self.vm
            .verify_text(path.as_ref(), &self.vm.rendered_module(&self.name))
    }
}

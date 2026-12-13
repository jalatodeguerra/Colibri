//! Program loading, installation, hot reload, teardown, and leak detection.

use std::collections::HashMap;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::path::Path;
use std::rc::Rc;
use std::sync::Arc;

use colibri_check::HostEnv;
use colibri_check::hir::{HostFnId, Program};
use colibri_check::host::DEFAULT_MODULE;
use colibri_check::package::{DiskFs, Entry, MemoryFs, RecordingFs, SourceFs};
use colibri_core::host::HostFault;
use colibri_core::leaks::Leak;
use colibri_core::value::Value as InterpValue;
use colibri_syntax::SourceMap;

use crate::cap::Cap;
use crate::convert::Value;
use crate::ctx::{Ctx, panic_error};
use crate::engine::{ClassHooks, HostCx, HostFnImpl};
use crate::error::{Error, Report};
use crate::host::payload_message;
use crate::reload::{Fingerprint, OwnedEntry, ReloadOptions, ReloadOutcome, ReloadState, reads_of};
use crate::tasks::ProgramImage;

use super::{Checked, LoadMode, Vm};

impl Vm {
    /// Tells the interpreter which type of the loaded program each host class is, by the Rust
    /// type that implements it: a class is found by that and never by its bare name, which
    /// two modules may share.
    pub(super) fn install_host_classes(&mut self) {
        // The structs and enums are found by their Rust type too (a type of one name can be
        // two Rust types in two modules).
        let values: Vec<_> = (0..self.registry.decls.len())
            .filter_map(|j| {
                let any = self.registry.decl_rust[j]?;
                let owner = self.registry.owner_of(j);
                Some((
                    any,
                    self.engine
                        .core()
                        .host_type_in(owner, self.registry.decls[j].name())?,
                ))
            })
            .collect();
        let classes = self
            .registry
            .classes
            .iter()
            .filter_map(|c| {
                let module = c.module.as_deref().unwrap_or(DEFAULT_MODULE);
                Some((c.any, self.engine.core().host_type_in(module, &c.name)?))
            })
            .chain(values)
            .collect();
        self.engine.core_mut().set_host_classes(classes);
        // A type of a module that another named module shares (or uses) is its bare name
        // there too: the type a host function of `render` means by `Pos` is `physics.Pos`.
        let mut aliases = HashMap::new();
        for (user, used) in &self.registry.uses {
            for home in used {
                for (decl, m) in self.registry.decls.iter().zip(&self.registry.decl_modules) {
                    let m = m.as_deref().unwrap_or(DEFAULT_MODULE);
                    if m != home || decl.is_module_local() {
                        continue;
                    }
                    let name = decl.name();
                    if self.registry.find_decl(user, name).is_some()
                        || self.registry.find_decl(DEFAULT_MODULE, name).is_some()
                    {
                        continue;
                    }
                    if let Some(id) = self.engine.core().host_type_in(home, name) {
                        aliases
                            .entry((user.clone(), name.to_string()))
                            .or_insert(id);
                    }
                }
            }
        }
        // The same Rust type registered by several modules: each names it by its own module.
        for (user, name, j, _) in &self.registry.aliases {
            let owner = self.registry.owner_of(*j);
            if let Some(id) = self.engine.core().host_type_in(owner, name) {
                aliases.insert((user.clone(), name.clone()), id);
            }
        }
        self.engine.core_mut().set_host_type_aliases(aliases);
        for c in &self.registry.classes {
            if c.hooks.show.is_none() && c.hooks.eq.is_none() && c.hooks.hash.is_none() {
                continue;
            }
            let module = c.module.as_deref().unwrap_or(DEFAULT_MODULE);
            let Some(ty) = self.engine.core().host_type_in(module, &c.name) else {
                continue;
            };
            let wrap = |what: &str, raw: &Option<crate::host::RawHostFn>| {
                raw.as_ref()
                    .map(|raw| trampoline(&format!("{}.{what}", c.name), module, raw.clone()))
            };
            self.engine.set_host_class_hooks(
                ty,
                ClassHooks {
                    show: wrap("show", &c.hooks.show),
                    eq: wrap("eq", &c.hooks.eq),
                    hash: wrap("hash", &c.hooks.hash),
                },
            );
        }
        let mut shared_classes = HashMap::new();
        for c in &self.registry.classes {
            let Some(hooks) = c.shared else {
                continue;
            };
            let module = c.module.as_deref().unwrap_or(DEFAULT_MODULE);
            let Some(ty) = self.engine.core().host_type_in(module, &c.name) else {
                continue;
            };
            shared_classes.insert(
                ty,
                SharedClassInfo {
                    any: c.any,
                    module: module.to_string(),
                    hooks,
                },
            );
        }
        if shared_classes.is_empty() {
            self.engine
                .core_mut()
                .remove_state::<colibri_core::portable::SharedHostExtractor>();
        } else {
            self.engine
                .core_mut()
                .insert_state(colibri_core::portable::SharedHostExtractor(Box::new(
                    move |core, r| {
                        let Some(info) = shared_classes.get(&r.ty) else {
                            return Ok(None);
                        };
                        let guard = core
                            .host_borrow(None, r.index, r.generation, info.any, false)
                            .map_err(|err| err.message())?;
                        let Some((addr, payload)) = (info.hooks.extract)(&guard) else {
                            return Err(format!(
                                "`{}` could not be extracted for another thread",
                                info.hooks.name
                            ));
                        };
                        Ok(Some(Arc::new(SharedHostHandle {
                            any: info.any,
                            module: info.module.clone(),
                            addr,
                            payload,
                            hooks: info.hooks,
                        })))
                    },
                )));
        }
    }

    /// Installs the host functions the program uses. One whose capability was not granted
    /// stays a trap: the checker already refused every call of it.
    #[allow(unsafe_code)] // the one `unsafe` block, the `extern` binding below
    pub(super) fn install_host_fns(&mut self, program: &Program) -> Result<(), Error> {
        for (i, def) in program.host_fns.iter().enumerate() {
            // A function of an `extern` block is bound to its C library now, so a missing
            // library or symbol is a load error and not a surprise at the first call.
            if let Some(ext) = &def.ext {
                if !self.caps.contains(Cap::Ffi) {
                    continue;
                }
                let name = program.fns[def.f.0 as usize].name.clone();
                // SAFETY: the host granted the `ffi` capability (checked just above), which is
                // its decision to trust the native code the program's `extern` blocks name; the
                // checker accepted those blocks under the same capability
                // (`tests/ffi.rs`: `without_cap_ffi_a_program_with_extern_does_not_load`).
                unsafe { self.engine.bind_extern(HostFnId(i as u32), &name, ext) }
                    .map_err(Error::Ffi)?;
                continue;
            }
            let Some((raw, requires, pure)) = self.find_raw(&def.module, &def.name) else {
                continue;
            };
            if requires.is_some_and(|cap| !self.caps.contains(cap)) {
                continue;
            }
            let imp = trampoline(&def.name, &def.module, raw);
            self.engine.set_host_fn(HostFnId(i as u32), imp, pure);
        }
        Ok(())
    }

    // ---- loading and running ----

    /// Reads, checks and runs a script file: module-level values are initialised, then its
    /// top-level statements run. `fn main` is not called; use [`Vm::run_main`].
    ///
    /// The file's folder is its implicit package (DESIGN §13): `import helpers` finds
    /// `helpers.colibri` next to it, `import util.strings` finds `util/strings.colibri`, and
    /// every file reached that way is checked together with it. A `colibri.toml` in the folder
    /// supplies the dependencies `import` may name.
    pub fn load_file(&mut self, path: impl AsRef<Path>) -> Result<(), Error> {
        self.load_entry(
            &DiskFs,
            Entry::File(path.as_ref()),
            LoadMode::Run,
            Some(OwnedEntry::File(path.as_ref().to_path_buf())),
        )
    }

    /// Reads, checks and runs the package in folder `dir`: its `colibri.toml` names it and lists
    /// its dependencies, its `main.colibri` is the entry (module values are initialised in
    /// dependency order, then the top-level statements of `main.colibri` run). `fn main` is not
    /// called; use [`Vm::run_main`].
    pub fn load_package(&mut self, dir: impl AsRef<Path>) -> Result<(), Error> {
        self.load_entry(
            &DiskFs,
            Entry::Package(dir.as_ref()),
            LoadMode::Run,
            Some(OwnedEntry::Package(dir.as_ref().to_path_buf())),
        )
    }

    /// Reads and checks a program for running its tests, and runs nothing: not the module
    /// initialisers, not the top-level statements (each test starts from freshly initialised
    /// module values, see [`Vm::run_test`]). `path` is a script file or a package folder; for a
    /// package every `.colibri` file under its root is loaded, also the ones `main.colibri` does
    /// not import, so that every `test` block is found (ARCHITECTURE §15). Then
    /// [`Vm::tests`] lists the tests.
    pub fn load_tests(&mut self, path: impl AsRef<Path>) -> Result<(), Error> {
        let path = path.as_ref();
        let entry = if path.is_dir() {
            Entry::Package(path)
        } else {
            Entry::File(path)
        };
        self.load_entry(&DiskFs, entry, LoadMode::Tests, None)
    }

    /// [`Vm::load_package`] for a folder, [`Vm::load_file`] for anything else: what
    /// `colibri run <path>` does.
    pub fn load_path(&mut self, path: impl AsRef<Path>) -> Result<(), Error> {
        let path = path.as_ref();
        if path.is_dir() {
            self.load_package(path)
        } else {
            self.load_file(path)
        }
    }

    /// Like [`Vm::load_file`] for source text; `name` is what diagnostics call the file.
    ///
    /// On a compile error nothing is loaded. If the top-level code panics, the program is
    /// discarded (its module state is half-built) and the `Vm` can load another. The source has
    /// no siblings, so `import` can only name a host module.
    pub fn load_source(&mut self, name: &str, source: &str) -> Result<(), Error> {
        self.load_sources(&[(name, source)])
    }

    /// Loads a program given as text: `(path, text)` pairs, as if the files were on disk. The
    /// first is the entry, and the folder it is in is the root that `import` paths start from,
    /// so `[("app/main.colibri", ..), ("app/jobs/worker.colibri", ..)]` lets `main.colibri`
    /// `import jobs.worker`. Paths are what diagnostics and stack traces call the files. For
    /// tests and hosts that keep their scripts in memory.
    pub fn load_sources(&mut self, files: &[(&str, &str)]) -> Result<(), Error> {
        let Some((entry, _)) = files.first() else {
            return Err(Error::Io {
                path: String::new(),
                message: "no source files were given".to_string(),
            });
        };
        let mut fs = MemoryFs::new();
        for (path, text) in files {
            fs.insert(path, *text);
        }
        self.load_entry(&fs, Entry::File(Path::new(entry)), LoadMode::Run, None)
    }

    /// Reads, checks and runs the program that starts at `entry` in the files of `fs`, as
    /// [`Vm::load_file`] and [`Vm::load_package`] do for the disk: a host that keeps a whole
    /// program somewhere else (packed into its own executable) gives it as a [`SourceFs`]. The
    /// program is not watched for changes.
    pub fn load_from(&mut self, fs: &dyn SourceFs, entry: Entry<'_>) -> Result<(), Error> {
        self.load_entry(fs, entry, LoadMode::Run, None)
    }

    /// [`Vm::load_from`] for a host that cannot block (the web): the modules are initialised, but
    /// the script's top-level statements and `main` do not run. [`Vm::start_entry`] starts them as
    /// a coroutine, so that a `wait` in them suspends to the host's own loop, and the host drives
    /// them with [`Vm::tick`] and [`Vm::entry_step`]. A thread-free `Vm`
    /// ([`crate::VmBuilder::thread_free`]) can start no such entry, so it refuses this with
    /// [`Error::ThreadFree`] before it reads anything.
    pub fn load_from_deferred(&mut self, fs: &dyn SourceFs, entry: Entry<'_>) -> Result<(), Error> {
        self.refuse_thread_free("Vm::load_from_deferred")?;
        self.load_entry(fs, entry, LoadMode::Deferred, None)
    }

    /// `watch` is set for programs read from disk by `load_file` and `load_package`: it makes
    /// the `Vm` remember the files, for [`Vm::reload_changed`].
    fn load_entry(
        &mut self,
        fs: &dyn SourceFs,
        entry: Entry<'_>,
        mode: LoadMode,
        watch: Option<OwnedEntry>,
    ) -> Result<(), Error> {
        if self.program.is_some() {
            return Err(Error::AlreadyLoaded);
        }
        let checked = match watch {
            Some(owned) => {
                let recorder = RecordingFs::new(fs);
                let checked = self.check_entry(&recorder, entry, mode);
                self.reload = Some(ReloadState::new(owned, reads_of(recorder)));
                checked
            }
            None => {
                self.reload = None;
                self.check_entry(fs, entry, mode)
            }
        }?;
        self.warn(&checked);
        self.install(checked, mode)?;
        self.entry_pending = mode == LoadMode::Deferred;
        Ok(())
    }

    /// Hands the warnings of a checked program to the [`Vm::on_warnings`] hook.
    fn warn(&mut self, checked: &Checked) {
        if !checked.warnings.is_empty()
            && let Some(mut hook) = self.warning_hook.take()
        {
            hook(&Report {
                sources: checked.sources.clone(),
                diagnostics: checked.warnings.clone(),
                realtime: None,
            });
            self.warning_hook = Some(hook);
        }
    }

    /// Reads and checks a program without touching the loaded one. The lazy standard modules
    /// the program imports are registered first.
    fn check_entry(
        &mut self,
        fs: &dyn SourceFs,
        entry: Entry<'_>,
        mode: LoadMode,
    ) -> Result<Checked, Error> {
        // Whatever the load reads is what a thread task's worker will read.
        let recorder = RecordingFs::new(fs);
        let (sources, loaded) = self.read_program(&recorder, entry, mode)?;
        // The loader only probes for a binding's `<key>.cbi`; a worker's load must find it in the
        // image too, or it would report the binding as having no interface.
        for binding in &loaded.rust_bindings {
            if recorder.is_file(&binding.interface) {
                let _ = recorder.read(&binding.interface);
            }
        }
        self.materialize_imports(&loaded)?;
        let mut checked = self.check_loaded(sources, loaded, mode)?;
        if matches!(mode, LoadMode::Run | LoadMode::Deferred | LoadMode::Tests) {
            let mut files = MemoryFs::new();
            for read in recorder.into_files() {
                files.insert_named(&read.path, read.name, read.text);
            }
            checked.image = Some(ProgramImage {
                files,
                entry: match entry {
                    Entry::File(p) => OwnedEntry::File(p.to_path_buf()),
                    Entry::Package(p) => OwnedEntry::Package(p.to_path_buf()),
                },
                cfg: self.cfg.clone(),
                iface: checked.iface.clone(),
                all_modules: mode == LoadMode::Tests,
            });
        }
        Ok(checked)
    }

    /// Reads the files of a program: the syntax trees and what each `import` names.
    pub(super) fn read_program(
        &self,
        fs: &dyn SourceFs,
        entry: Entry<'_>,
        mode: LoadMode,
    ) -> Result<(SourceMap, colibri_check::package::Loaded), Error> {
        let mut sources = SourceMap::new();
        let options = colibri_check::package::LoadOptions {
            all_modules: mode == LoadMode::Tests,
            enclosing_package: mode == LoadMode::Tests,
            cfg: self.cfg.clone(),
            std_sources: self.source_modules.clone(),
        };
        let names: Vec<String> = self.modules.clone();
        let mut loaded =
            colibri_check::package::load_with(fs, &mut sources, entry, &names, options).map_err(
                |e| Error::Io {
                    path: e.path,
                    message: e.message,
                },
            )?;
        if loaded.library && matches!(mode, LoadMode::Run | LoadMode::Deferred) {
            let root = match entry {
                Entry::Package(dir) => dir,
                Entry::File(path) => path.parent().unwrap_or(path),
            };
            return Err(Error::Library {
                path: fs.display_name(root),
            });
        }
        refuse_unregistered_bindings(&mut loaded, &names);
        Ok((sources, loaded))
    }

    /// Checks a program that was read, against the host as it is now.
    pub(super) fn check_loaded(
        &self,
        sources: SourceMap,
        loaded: colibri_check::package::Loaded,
        mode: LoadMode,
    ) -> Result<Checked, Error> {
        self.check_realtime_marks(None)?;
        let iface = self.iface_texts();
        let env = self.host_env_from(&iface)?;
        self.check_loaded_in(&env, iface, sources, loaded, mode)
    }

    /// [`Vm::check_loaded`] against the host interface `env` (the text `iface`).
    pub(super) fn check_loaded_in(
        &self,
        env: &HostEnv,
        iface: Vec<(String, String)>,
        sources: SourceMap,
        loaded: colibri_check::package::Loaded,
        mode: LoadMode,
    ) -> Result<Checked, Error> {
        let mut diagnostics = loaded.diagnostics.clone();
        let mut program = None;
        // A tree with syntax errors would only produce follow-on errors.
        if !loaded.has_errors() {
            let checked = colibri_check::check_modules_with(
                &loaded.inputs(),
                &loaded.packages,
                env,
                self.native_stack_budget,
                colibri_check::CheckOptions {
                    dependency_order: mode == LoadMode::Session,
                    ..colibri_check::CheckOptions::default()
                },
            );
            // The loader's own warnings (an unknown `allow-ffi` name) stay.
            diagnostics.extend(checked.diagnostics);
            program = checked.program;
        }
        match program {
            Some(program) => Ok(Checked {
                sources,
                program,
                warnings: diagnostics,
                iface,
                image: None,
            }),
            None => Err(Error::Compile(Report {
                sources,
                diagnostics,
                realtime: None,
            })),
        }
    }

    /// Makes a checked program the loaded one: runs the module initialisers and top-level
    /// statements. The previous program must be gone already.
    fn install(&mut self, checked: Checked, mode: LoadMode) -> Result<(), Error> {
        let Checked {
            sources,
            program,
            warnings,
            image,
            ..
        } = checked;
        self.launch.set_image(image.map(Arc::new));
        self.sources = Rc::new(sources);
        self.sync_debug_locator();
        self.warnings = warnings;
        self.epoch += 1;
        self.engine.load(&program);
        // The initialisers and the script may start thread tasks, so the program is the pool's
        // from here on.
        let program = Rc::new(program);
        self.launch.set_program(Some(Rc::clone(&program)));
        self.install_host_classes();
        if let Err(error) = self.install_host_fns(&program) {
            self.launch.set_program(None);
            self.drain_and_cancel();
            self.epoch += 1;
            self.engine.shutdown();
            self.engine.core_mut().set_owner(
                (self.id, self.epoch),
                false,
                Rc::clone(&self.sources),
            );
            return Err(error);
        }
        self.engine
            .core_mut()
            .set_owner((self.id, self.epoch), true, Rc::clone(&self.sources));
        let outcome = match mode {
            LoadMode::Run => self.engine.run_module(),
            LoadMode::Deferred => self.engine.run_module_inits(),
            LoadMode::Tests | LoadMode::Session => Ok(()),
        };
        self.engine.core_mut().flush();
        match outcome {
            Ok(()) => {
                self.program = Some(program);
                Ok(())
            }
            Err(info) => {
                self.launch.set_program(None);
                let error = panic_error(self.engine.core(), *info);
                self.drain_and_cancel();
                self.epoch += 1;
                self.engine.shutdown();
                self.engine.core_mut().set_owner(
                    (self.id, self.epoch),
                    false,
                    Rc::clone(&self.sources),
                );
                Err(error)
            }
        }
    }

    // ---- hot reload ----

    /// Notices source files that changed since the program was loaded (or last reloaded),
    /// re-checks the whole program and puts the new code to work (DESIGN §16.3, ARCHITECTURE
    /// §17). Only programs loaded with [`Vm::load_file`], [`Vm::load_package`] or
    /// [`Vm::load_path`] have files to watch; for any other this returns
    /// [`ReloadOutcome::Unchanged`]. Call it at a safe point: between ticks or
    /// requests, never from inside a script call.
    ///
    /// * [`ReloadOutcome::Patched`]: only function bodies changed (same functions and
    ///   signatures, same types, same module-level declarations and initialisers), so the new
    ///   bodies replace the old ones and the next call uses them. Nothing is re-initialised,
    ///   function handles stay valid, and a coroutine suspended in an old body keeps running
    ///   it.
    /// * [`ReloadOutcome::Restarted`]: anything else changed. If the old program defines
    ///   `fn save_state() -> str` it is called first, and its text goes to the new program's
    ///   `fn restore_state(s: str)` once the new program is initialised. Coroutines are
    ///   cancelled, module values released, function handles and callbacks go stale (the epoch
    ///   moves), and `main` is not called again: the host decides.
    /// * [`ReloadOutcome::CheckFailed`]: the new sources do not check; the old program keeps
    ///   running unchanged.
    ///
    /// `Err` is an I/O problem (a file vanished mid-save, so the next call tries again), a
    /// panic in `save_state`, or a panic while the new program initialises or restores its
    /// state. A failed `save_state` leaves the old program running; a panic in the new
    /// program's initialisers leaves the `Vm` with no program, and the next edit loads again.
    pub fn reload_changed(&mut self) -> Result<ReloadOutcome, Error> {
        self.reload_changed_with(ReloadOptions::default())
    }

    /// [`Vm::reload_changed`] with options.
    pub fn reload_changed_with(&mut self, options: ReloadOptions) -> Result<ReloadOutcome, Error> {
        let Some(state) = self.reload.as_mut() else {
            return Ok(ReloadOutcome::Unchanged);
        };
        if !state.poll_changed() {
            return Ok(ReloadOutcome::Unchanged);
        }
        let owned = state.entry.clone();
        let recorder = RecordingFs::new(&DiskFs);
        let checked = match self.check_entry(&recorder, owned.as_entry(), LoadMode::Run) {
            Ok(checked) => checked,
            Err(Error::Compile(report)) => {
                self.accept_reads(recorder);
                return Ok(ReloadOutcome::CheckFailed(report));
            }
            // A file vanished mid-save, say: not accepted, so the next call tries again.
            Err(e) => return Err(e),
        };
        self.accept_reads(recorder);
        let fingerprint = Fingerprint::of(&checked.program);
        let Some(old) = self.program.clone() else {
            // The last load failed in its initialisers: nothing to patch.
            return self.restart(
                checked,
                fingerprint,
                "no program was running".to_string(),
                None,
            );
        };
        if self
            .reload
            .as_ref()
            .is_some_and(|r| r.fingerprint.is_none())
        {
            let current = Fingerprint::of(&old);
            if let Some(r) = self.reload.as_mut() {
                r.fingerprint = Some(current);
            }
        }
        let current = self
            .reload
            .as_ref()
            .and_then(|r| r.fingerprint.clone())
            .ok_or_else(|| Error::Internal("no fingerprint".to_string()))?;
        let difference = current.declaration_difference(&fingerprint);
        if options.force_restart || difference.is_some() {
            let reason = match difference {
                Some(what) if !options.force_restart => format!("{what} changed"),
                _ => "a restart was asked for".to_string(),
            };
            return self.restart(checked, fingerprint, reason, Some(&old));
        }
        let functions = current.changed_bodies(&fingerprint);
        // Swap in every body, also the unchanged ones: their spans point into the new sources.
        if let Err(why) = self.engine.patch(&checked.program) {
            // The engine cannot swap the bodies under what runs: start over instead.
            return self.restart(checked, fingerprint, why, Some(&old));
        }
        self.sources = Rc::new(checked.sources);
        self.sync_debug_locator();
        self.warnings = checked.warnings;
        self.engine
            .core_mut()
            .set_owner((self.id, self.epoch), true, Rc::clone(&self.sources));
        let program = Rc::new(checked.program);
        self.program = Some(Rc::clone(&program));
        self.launch.set_program(Some(program));
        self.launch.set_image(checked.image.map(Arc::new));
        if let Some(r) = self.reload.as_mut() {
            r.fingerprint = Some(fingerprint);
        }
        self.engine.core_mut().flush();
        Ok(if functions == 0 {
            ReloadOutcome::Unchanged
        } else {
            ReloadOutcome::Patched { functions }
        })
    }

    /// Records what a reload attempt read as the new baseline.
    fn accept_reads(&mut self, recorder: RecordingFs<'_>) {
        if let Some(r) = self.reload.as_mut() {
            r.set_files(reads_of(recorder));
        }
    }

    fn restart(
        &mut self,
        checked: Checked,
        fingerprint: Fingerprint,
        reason: String,
        old: Option<&Rc<Program>>,
    ) -> Result<ReloadOutcome, Error> {
        // The old program's state, before anything is torn down. A failure here keeps the old
        // program running.
        let saved = if old.is_some() {
            match self.find_fn::<(), String>("save_state")? {
                Some(save) => Some(save.call(self, ())?),
                None => None,
            }
        } else {
            None
        };
        self.drain_and_cancel();
        self.teardown();
        if let Some(r) = self.reload.as_mut() {
            r.fingerprint = None;
        }
        self.warn(&checked);
        self.install(checked, LoadMode::Run)?;
        if let Some(r) = self.reload.as_mut() {
            r.fingerprint = Some(fingerprint);
        }
        let mut state_carried = false;
        if let Some(text) = saved
            && let Some(restore) = self.find_fn::<(String,), ()>("restore_state")?
        {
            restore.call(self, (text,))?;
            state_carried = true;
        }
        Ok(ReloadOutcome::Restarted {
            reason,
            state_carried,
        })
    }

    /// Ends the program's life: callbacks go stale, module-level values are released in
    /// reverse initialisation order (DESIGN §11.2). Done automatically when the `Vm` is
    /// dropped; call it to see the effects (and the drop trace) at a chosen moment. The program
    /// is gone afterwards, and function handles with it.
    pub fn shutdown(&mut self) {
        self.reload = None;
        self.teardown_run();
    }

    pub(super) fn drain_and_cancel(&mut self) {
        self.launch.set_image(None);
        if self.track_leaks {
            // The leak detector runs in every isolate, and a worker's report comes to this `Vm`
            // when its thread ends: the pool shuts down (what runs is cancelled), and what the
            // workers found is kept for `find_leaks`.
            self.worker_leaks
                .extend(self.launch.pool().shutdown_and_collect_leaks());
        } else {
            self.launch.pool().drain_and_cancel();
        }
    }

    /// Tears down the current program run — cancelling coroutines, draining worker tasks, and
    /// releasing module-level values in reverse initialisation order — while keeping the reload
    /// watch state (`reload_changed` / `reload_changed_with`) intact so callers like watch mode
    /// can free open resources while idling for edits and hot-reload afterward.
    pub fn teardown_run(&mut self) {
        if let Some(r) = self.reload.as_mut() {
            r.fingerprint = None;
        }
        self.drain_and_cancel();
        self.teardown();
    }

    /// Lets go of the handle of the entry's coroutine, if the entry has not ended.
    pub(super) fn release_entry(&mut self) {
        if let Some(run) = self.entry.take()
            && let Some(handle) = run.handle
        {
            self.engine.release_in_entry(handle);
        }
    }

    pub(super) fn teardown(&mut self) {
        self.release_entry();
        self.drop_main_loop();
        self.entry_pending = false;
        self.engine.shutdown();
        self.engine.core_mut().flush();
        if self.program.take().is_some() {
            self.epoch += 1;
        }
        self.launch.set_program(None);
        self.engine
            .core_mut()
            .set_owner((self.id, self.epoch), false, Rc::clone(&self.sources));
    }

    /// The reference cycles that nothing reaches: garbage that reference counting can never
    /// free. Works at any moment: mid-run it finds the cycles that no frame, temporary,
    /// global, suspended coroutine or host-held value reaches (a cycle that is still in use is
    /// not reported); after [`Vm::shutdown`] (or at the end of `colibri run`) every cycle
    /// that is left is a leak. `weak` references are not edges. It reports and frees nothing,
    /// and finds only objects made while [`VmBuilder::track_leaks`] was on; without it the
    /// result is empty. The cost is linear in the live objects. See ARCHITECTURE §18.
    pub fn find_leaks(&self) -> Vec<Leak> {
        let mut found = self.engine.find_leaks();
        found.extend(self.worker_leaks.iter().cloned());
        found
    }
}

/// Wraps a host function for the interpreter: arguments are handed over as a slice, and panics
/// become Colibri panics. The interpreter releases the arguments when this returns.
fn trampoline(name: &str, module: &str, raw: crate::host::RawHostFn) -> HostFnImpl {
    let name = name.to_string();
    let module: Rc<str> = Rc::from(module);
    Rc::new(move |eng: &mut dyn HostCx, args: &[InterpValue]| {
        let args = Value::slice_of(args);
        let mut cx = Ctx::in_module(eng, Rc::clone(&module));
        let outcome = catch_unwind(AssertUnwindSafe(|| raw(&mut cx, args)));
        match outcome {
            Ok(Ok(value)) => Ok(value.0),
            Ok(Err(fault)) => Err(match fault {
                HostFault::Panic(message) => {
                    HostFault::Panic(format!("host function `{name}`: {message}"))
                }
                // Worded by the host layer, shown as is.
                HostFault::Message(message) => HostFault::Message(message),
                HostFault::Cancel => HostFault::Cancel,
                HostFault::Failure(info) => HostFault::Failure(info),
                HostFault::MemoryLimit => HostFault::MemoryLimit,
                other => other,
            }),
            Err(payload) => Err(match payload.downcast::<crate::ctx::RaisedPanic>() {
                Ok(raised) => HostFault::Message(raised.0),
                Err(payload) => match payload.downcast::<crate::ctx::RaisedCancel>() {
                    Ok(_) => HostFault::Cancel,
                    Err(payload) => match payload.downcast::<crate::ctx::RaisedFailure>() {
                        Ok(failure) => HostFault::Failure(failure.0),
                        Err(payload) => match payload.downcast::<crate::ctx::RaisedMemory>() {
                            Ok(_) => HostFault::MemoryLimit,
                            Err(payload) => HostFault::Panic(format!(
                                "host function `{name}` panicked: {}",
                                payload_message(payload.as_ref())
                            )),
                        },
                    },
                },
            }),
        }
    })
}

/// A package that declares a Rust binding can only run in the project runner, which registers
/// the binding module. A `Vm` that does not have the module says so at the import, instead of
/// leaving the checker to report an unknown name.
fn refuse_unregistered_bindings(
    loaded: &mut colibri_check::package::Loaded,
    registered: &[String],
) {
    use colibri_check::package::ImportTarget;
    use colibri_syntax::ast::{ItemKind, TopLevel};
    let mut problems = Vec::new();
    for (file, meta) in loaded.files.iter().zip(&loaded.metas) {
        for top in &file.items {
            let TopLevel::Item(item) = top else { continue };
            let ItemKind::Import(imp) = &item.kind else {
                continue;
            };
            if let Some(ImportTarget::Host(name)) = meta.imports.get(&item.id)
                && !registered.contains(name)
                && loaded.rust_bindings.iter().any(|b| b.key == *name)
            {
                problems.push(
                    colibri_syntax::Diagnostic::error(
                        format!("`{name}` is a Rust binding: a program that uses it runs in the project runner"),
                        match (imp.path.first(), imp.path.last()) {
                            (Some(a), Some(b)) => a.span.to(b.span),
                            _ => item.span,
                        },
                    )
                    .with_hint(
                        "the project runner (built from `[rust-dependencies]`) is not available yet; `colibri check` works without it",
                    ),
                );
            }
        }
    }
    loaded.diagnostics.extend(problems);
}

#[derive(Clone)]
struct SharedClassInfo {
    any: std::any::TypeId,
    module: String,
    hooks: crate::class::SharedHooks,
}

struct SharedHostHandle {
    any: std::any::TypeId,
    module: String,
    addr: usize,
    payload: Arc<dyn std::any::Any + Send + Sync>,
    hooks: crate::class::SharedHooks,
}

impl std::fmt::Debug for SharedHostHandle {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SharedHostHandle")
            .field("module", &self.module)
            .field("name", &self.hooks.name)
            .finish_non_exhaustive()
    }
}

impl colibri_core::portable::CrossesAsIs for SharedHostHandle {
    fn try_materialise(&self, core: &mut colibri_core::Core) -> Result<InterpValue, &'static str> {
        let ty = core.host_class(self.any).ok_or(self.hooks.name)?;
        let obj = (self.hooks.install)(&self.payload).ok_or(self.hooks.name)?;
        Ok(core.host_new_object(ty, self.any, self.hooks.name, obj))
    }

    fn materialise(&self, core: &mut colibri_core::Core) -> InterpValue {
        self.try_materialise(core).unwrap_or_else(|name| {
            panic!(
                "the shared host class `{name}` is not available on this thread (register it in `worker_setup`)"
            )
        })
    }

    fn address(&self) -> usize {
        self.addr
    }
}

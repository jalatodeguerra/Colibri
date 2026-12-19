//! Assembling the typed HIR `Program`.

use std::rc::Rc;

use colibri_syntax::ast::BindKind;

use crate::hir::{
    Block, Body, FnDef, FnId, GlobalDef, GlobalId, HostFnDef, HostFnId, ImplDef, Program, TestDef,
};
use crate::modules::{BASE, ModKind};
use crate::prelude;
use crate::types::{FnSig, Ty};

use super::{Checker, FnInfo};

/// The body of a host function in [`Program::fns`]: empty, since the host runs it. It names the
/// function in stack traces.
fn host_stub_body(f: &FnInfo<'_>) -> Body {
    Body {
        name: f.name.clone(),
        span: f.span,
        param_count: f.params.len() as u32,
        locals: Vec::new(),
        block: Block {
            locals: Vec::new(),
            stmts: Vec::new(),
            tail: None,
            ty: Ty::Unit,
            span: f.span,
        },
        ret: f.ret.clone(),
        mutates_self: false,
        captures: Vec::new(),
    }
}

impl<'a> Checker<'a> {
    // ---- output ----

    pub(super) fn assemble(
        &mut self,
        init_order: Vec<GlobalId>,
        script_from: usize,
        main: Option<FnId>,
    ) -> Option<Program> {
        let mut program = self.assemble_program(init_order, script_from, main)?;
        // Generic code that reads a type argument at run time gets it passed in (`tydesc`).
        let generics = self
            .fns
            .iter()
            .map(|f| f.generics.iter().map(|g| g.id).collect())
            .collect();
        let mut diags = crate::tydesc::run(&mut program, generics);
        // The `@realtime` allow-list runs on the finished program, and only for a program that
        // asked for it.
        if diags.is_empty() && self.realtime_seen {
            let report = crate::realtime::run(&program, self.realtime_since);
            diags = report.diagnostics();
            self.realtime_report = Some(report);
        }
        if diags.is_empty() {
            Some(program)
        } else {
            self.error_count += diags.iter().filter(|d| d.is_error()).count();
            self.diags.extend(diags);
            self.diags.sort_by_key(|d| (d.span.file.0, d.span.start));
            None
        }
    }

    fn assemble_program(
        &mut self,
        init_order: Vec<GlobalId>,
        script_from: usize,
        main: Option<FnId>,
    ) -> Option<Program> {
        let mut fns = Vec::new();
        let mut host_fns: Vec<(HostFnId, HostFnDef)> = Vec::new();
        for (i, f) in self.fns.iter_mut().enumerate() {
            let f = Rc::make_mut(f);
            let body = match &f.host {
                Some(h) => {
                    host_fns.push((
                        h.id,
                        HostFnDef {
                            name: f.name.clone(),
                            module: self.mods[f.module.0 as usize].name.clone(),
                            f: FnId(i as u32),
                            type_params: f.generics.iter().map(|g| g.id).collect(),
                            typed: self
                                .host_typed
                                .get(h.id.0 as usize)
                                .copied()
                                .unwrap_or(false),
                            requires: h.requires.clone(),
                            ext: self.host_ext.get(&h.id.0).cloned(),
                            realtime: f.realtime,
                            io: h.io,
                            receiver: match (&f.receiver, &f.self_ty) {
                                (Some(_), Some(Ty::Adt(t, _))) => Some(*t),
                                _ => None,
                            },
                        },
                    ));
                    Rc::new(host_stub_body(f))
                }
                None => f.body.take()?,
            };
            fns.push(FnDef {
                name: f.name.clone(),
                sig: FnSig {
                    params: f.params.iter().map(|p| p.ty.clone()).collect(),
                    ret: f.ret.clone(),
                },
                span: f.span,
                body,
                type_params: f.generics.len() as u32,
                host: f.host.as_ref().map(|h| h.id),
                realtime: f.realtime && f.host.is_none(),
            });
        }
        host_fns.sort_by_key(|(id, _)| id.0);
        let host_fns = host_fns.into_iter().map(|(_, d)| d).collect();
        let mut globals = Vec::new();
        for g in &mut self.globals {
            globals.push(GlobalDef {
                name: g.name.clone(),
                ty: g.ty.clone()?,
                mutable: g.mutable,
                constant: g.kind == BindKind::Const,
                span: g.span,
                init: g.body.take()?,
            });
        }
        let impls = self
            .impls
            .iter()
            .map(|i| ImplDef {
                iface: i.iface,
                iface_args: i.iface_args.clone(),
                target: i.target.clone(),
                key: i.key,
                rhs: crate::types::is_binary_operator(i.iface)
                    .then(|| i.iface_args.first().and_then(crate::traits::key_of))
                    .flatten(),
                methods: i
                    .methods
                    .iter()
                    .enumerate()
                    .map(|(m, own)| {
                        own.or_else(|| {
                            self.ifaces
                                .get(&i.iface)
                                .and_then(|info| info.methods.get(m))
                                .and_then(|m| m.default)
                        })
                    })
                    .collect(),
                derived: i.derived,
                span: i.span,
            })
            .collect();
        Some(Program {
            impls,
            fns,
            globals,
            init_order,
            script_from,
            script: self.script_body.take()?,
            main,
            tests: self.assemble_tests(false),
            skipped_tests: self.assemble_tests(true),
            types: self.types.clone(),
            host_fns,
            builtin_fns: prelude::BUILTIN_FNS
                .iter()
                .filter_map(|(b, name)| {
                    let i = self
                        .fns
                        .iter()
                        .position(|f| f.name == *name && prelude::in_prelude(f.name_span))?;
                    Some((*b, FnId(i as u32)))
                })
                .collect(),
            host_types: self.host_type_count,
            host_type_modules: self
                .type_extra
                .iter()
                .skip(crate::types::FIRST_USER_TYPE as usize)
                .take(self.host_type_count as usize)
                .map(|x| self.mods[x.module.unwrap_or(BASE).0 as usize].name.clone())
                .collect(),
            type_modules: (0..self.types.len())
                .map(|i| {
                    let m = self.type_extra.get(i)?.module?;
                    let info = &self.mods[m.0 as usize];
                    (info.kind == ModKind::Source && !info.entry).then(|| info.name.clone())
                })
                .collect(),
            c_layouts: self.c_layouts.clone(),
        })
    }

    /// The tests that run (`skipped` false) or the ones of an inert script module, which do not.
    fn assemble_tests(&self, skipped: bool) -> Vec<TestDef> {
        self.tests
            .iter()
            .filter(|t| self.inert_mods.contains(&t.module) == skipped)
            .map(|t| {
                let m = &self.mods[t.module.0 as usize];
                TestDef {
                    name: t.decl.name.clone(),
                    module: m.name.clone(),
                    root: m.root,
                    f: t.f,
                    span: t.span,
                }
            })
            .collect()
    }
}

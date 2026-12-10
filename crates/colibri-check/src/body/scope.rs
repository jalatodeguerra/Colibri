//! Scopes, locals, frame swapping for closures, and unused-`mut` lints.

use colibri_syntax::{Diagnostic, Span};

use crate::hir::{LocalId, LocalInfo, Storage};
use crate::suggest;
use crate::types::Ty;

use super::{FnCtx, Frame, LocalFlags, LocalKind, MutLint, Scope};

impl<'c, 'a> FnCtx<'c, 'a> {
    // ---- scopes and locals ----

    pub fn push_scope(&mut self) {
        self.scopes.push(Scope::default());
    }

    /// Closes the innermost scope and returns its locals (the block's drop list).
    pub fn pop_scope(&mut self) -> Vec<LocalId> {
        let locals = self.scopes.pop().map(|s| s.locals).unwrap_or_default();
        // Only the program's own packages are linted, not a dependency's code.
        let own = self.ck.mods[self.ck.cur_mod.0 as usize].root;
        for l in &locals {
            let f = self.flags[l.0 as usize];
            if own && f.lint_unused && !f.read {
                let info = &self.locals[l.0 as usize];
                let span = info.span;
                let name = info.name.clone();
                let diag = Diagnostic::warning(format!("unused variable `{name}`"), span)
                    .with_hint(format!(
                        "use it, or rename it `_{name}` to say it is unused on purpose"
                    ))
                    .with_lint("unused_variable");
                self.ck.report_lint(diag);
            }
        }
        locals
    }

    /// Whether the unused-`mut` warning applies to code in the module being checked: the
    /// program's own packages are linted, not a dependency's code.
    pub(crate) fn lints_own_code(&self) -> bool {
        self.ck.mods[self.ck.cur_mod.0 as usize].root
    }

    /// Asks for the unused-`mut` warning on `locals`, declared with one `mut` at `span`.
    pub(crate) fn note_mut_binding(&mut self, locals: Vec<LocalId>, span: Span) {
        if locals.is_empty() || !self.lints_own_code() {
            return;
        }
        self.mut_lints.push(MutLint {
            frame: self.frame_id,
            locals,
            span,
        });
    }

    /// Warns about every `mut` that nothing needs, once the whole body is known (the writes of
    /// closures count for the variables they capture, see `settle_storage`).
    pub(crate) fn lint_unused_muts(&mut self) {
        // A body with an error may have lost the write that needed the `mut` (a refused
        // assignment is not recorded), so the warning would be a wrong second complaint.
        if self.ck.error_count() > self.errors_at_start {
            self.mut_lints.clear();
            return;
        }
        for lint in std::mem::take(&mut self.mut_lints) {
            let flags = if lint.frame == self.frame_id {
                &self.flags
            } else if let Some(d) = self.done.iter().find(|d| d.frame.id == lint.frame) {
                &d.frame.flags
            } else {
                continue;
            };
            let flag = |l: &LocalId| flags.get(l.0 as usize).copied().unwrap_or_default();
            // A variable that nothing reads already gets the unused-variable warning; a second
            // one about its `mut` would only repeat it.
            let written = lint.locals.iter().any(|l| flag(l).assigned);
            let silent = lint
                .locals
                .iter()
                .all(|l| flag(l).lint_unused && !flag(l).read);
            if written || silent {
                continue;
            }
            let names: Vec<String> = lint
                .locals
                .iter()
                .map(|l| format!("`{}`", self.name_in(lint.frame, *l)))
                .collect();
            let message = match names.as_slice() {
                [one] => format!("unused `mut`: {one} is never assigned to or changed"),
                _ => format!(
                    "unused `mut`: none of {} is ever assigned to or changed",
                    names.join(", ")
                ),
            };
            let passed = lint
                .locals
                .iter()
                .find_map(|l| self.passed_to_mut_param.get(&(lint.frame, *l)));
            let hint = match passed {
                Some((callee, _)) => format!(
                    "`{callee}` has a `mut` parameter, and a struct is copied into it, so whatever `{callee}` changes in it stays in its copy; if the change is wanted here, return the struct from `{callee}` and assign the result"
                ),
                None => "remove `mut`; it is needed only to assign to the variable or to change the fields of a struct held in it".to_string(),
            };
            let mut diag = Diagnostic::warning(message, lint.span)
                .with_hint(hint)
                .with_lint("unused_mut");
            if let Some((callee, arg)) = passed {
                diag = diag.with_label(
                    *arg,
                    format!("copied into the `mut` parameter of `{callee}` here"),
                );
            }
            self.ck.report_lint(diag);
        }
    }

    fn name_in(&self, frame: usize, local: LocalId) -> String {
        let locals = if frame == self.frame_id {
            &self.locals
        } else if let Some(d) = self.done.iter().find(|d| d.frame.id == frame) {
            &d.frame.locals
        } else {
            return String::new();
        };
        locals
            .get(local.0 as usize)
            .map(|l| l.name.clone())
            .unwrap_or_default()
    }

    /// Declares a binding in the innermost scope and returns its slot.
    pub fn declare(&mut self, name: &str, span: Span, ty: Ty, kind: LocalKind) -> LocalId {
        let id = LocalId(self.locals.len() as u32);
        self.locals.push(LocalInfo {
            name: name.to_string(),
            ty,
            mutable: kind == LocalKind::Var,
            storage: Storage::Slot,
            span,
        });
        self.kinds.push(kind);
        self.flags.push(LocalFlags::default());
        if let Some(scope) = self.scopes.last_mut() {
            let previous = if kind == LocalKind::Temp {
                None
            } else {
                scope.names.insert(name.to_string(), id)
            };
            scope.locals.push(id);
            if let Some(prev) = previous {
                let prev_info = &self.locals[prev.0 as usize];
                let prev_span = prev_info.span;
                let is_param = self.kinds[prev.0 as usize] == LocalKind::Param;
                if !is_param {
                    self.ck.report(
                        Diagnostic::warning(
                            format!("`{name}` shadows an earlier binding in the same block"),
                            span,
                        )
                        .with_label(prev_span, "the earlier binding")
                        .with_hint("use a different name, or assign to the existing `let mut` binding instead")
                        .with_lint("shadowed_binding"),
                    );
                }
            }
        }
        id
    }

    /// A hidden local (used to fix evaluation order).
    pub fn declare_temp(&mut self, ty: Ty, span: Span) -> LocalId {
        self.declare("<temp>", span, ty, LocalKind::Temp)
    }

    /// The local `name` of the live frame, if it has one (no capture).
    fn lookup_own(&self, name: &str) -> Option<LocalId> {
        self.scopes[self.scope_floor.min(self.scopes.len())..]
            .iter()
            .rev()
            .find_map(|s| s.names.get(name).copied())
    }

    /// The local a name refers to. In a closure, a name found only in an enclosing frame is
    /// captured: the closure gets a local of its own for it (ARCHITECTURE §1), and so does every
    /// closure in between.
    pub fn lookup_local(&mut self, name: &str) -> Option<LocalId> {
        if let Some(id) = self.lookup_own(name) {
            if let Some(f) = self.flags.get_mut(id.0 as usize) {
                f.names = f.names.wrapping_add(1);
            }
            return Some(id);
        }
        if self.parents.is_empty() {
            return None;
        }
        self.enter_parent();
        let outer = self.lookup_local(name);
        self.leave_parent();
        outer.map(|o| self.capture_local(o))
    }

    /// Swaps the live frame with the innermost enclosing one, so the enclosing frame can be
    /// searched or changed. [`FnCtx::leave_parent`] swaps back.
    pub(crate) fn enter_parent(&mut self) {
        if let Some(mut parent) = self.parents.pop() {
            self.swap_frame(&mut parent);
            self.children.push(parent);
        }
    }

    pub(crate) fn leave_parent(&mut self) {
        if let Some(mut child) = self.children.pop() {
            self.swap_frame(&mut child);
            self.parents.push(child);
        }
    }

    /// Exchanges the live frame with `other`.
    pub(crate) fn swap_frame(&mut self, other: &mut Frame) {
        std::mem::swap(&mut self.locals, &mut other.locals);
        std::mem::swap(&mut self.kinds, &mut other.kinds);
        std::mem::swap(&mut self.flags, &mut other.flags);
        std::mem::swap(&mut self.scopes, &mut other.scopes);
        std::mem::swap(&mut self.scope_floor, &mut other.scope_floor);
        std::mem::swap(&mut self.loops, &mut other.loops);
        std::mem::swap(&mut self.next_loop, &mut other.next_loop);
        std::mem::swap(&mut self.broken_loops, &mut other.broken_loops);
        std::mem::swap(&mut self.ret, &mut other.ret);
        std::mem::swap(&mut self.defer_depth, &mut other.defer_depth);
        std::mem::swap(&mut self.captures, &mut other.captures);
        std::mem::swap(&mut self.frame_id, &mut other.id);
    }

    /// Makes `name` resolve to `id` in the live frame's outermost scope.
    pub(crate) fn insert_name(&mut self, name: &str, id: LocalId) {
        if let Some(scope) = self.scopes.first_mut() {
            scope.names.insert(name.to_string(), id);
        }
    }

    /// Whether the name resolves to a local in this frame or an enclosing one, without
    /// capturing it.
    pub fn is_local(&self, name: &str) -> bool {
        self.lookup_own(name).is_some()
            || self.parents.iter().rev().any(|p| {
                p.scopes[p.scope_floor.min(p.scopes.len())..]
                    .iter()
                    .any(|s| s.names.contains_key(name))
            })
    }

    pub fn local_ty(&self, id: LocalId) -> Ty {
        self.locals[id.0 as usize].ty.clone()
    }

    /// Candidate names for "did you mean": visible locals and module-level names.
    pub fn suggestion(&self, name: &str) -> Option<String> {
        let locals = self.scopes[self.scope_floor.min(self.scopes.len())..]
            .iter()
            .flat_map(|s| s.names.keys().map(String::as_str));
        suggest::closest(name, locals.chain(self.ck.module_names())).map(str::to_string)
    }
}

//! Lent numeric buffers are second-class (real-time design §3.3).
//!
//! `Slice[T]` and `SliceMut[T]` are views of memory that something else owns for the length of
//! one call. At run time in the Vm they are the object of an owned `Buffer[T]`, so nothing
//! stops one from being stored: the checker does. A lent value may be a parameter or a local,
//! and may be read, indexed, passed to a function that takes a lent parameter, and given to a
//! method. It cannot outlive the call it was lent for, so it cannot be returned, stored in a
//! field, a collection, a global or any generic type, captured by a closure, handed to a
//! coroutine, or sent to another thread (a `Channel` or `Shared` of one is a generic type).
//!
//! [`Checker::is_lent_ty`] is the type predicate (`is_lent_ty` of the design): it walks a type the
//! way `sendable.rs` does and names the first lent type and where it sits. The rules that use
//! it, and where each is applied:
//!
//! | Position | Where |
//! |---|---|
//! | field of a struct, class or enum variant | `decls.rs`, through [`Checker::check_field_lent`] |
//! | return type of a user function, method or interface method | `generics.rs` (`resolve_sig`); a host function declared in an interface file may return one |
//! | module-level `let`, `let mut`, `const` | `checker/items.rs` (`ensure_global`) |
//! | element of a list, map, set, option, tuple, range, `Dyn` and any generic type; a function type's result | `zonk.rs`: the type of every expression and local, after inference, so what is inferred is covered too |
//! | type argument of a generic function | `zonk.rs`, on each call and function value |
//! | closure capture | `zonk.rs`, at each closure |
//! | `go` and `group.go` | `call.rs` (`check_go_call`) |
//!
//! `task.run` takes a closure (a capture), `Channel[T]` and `Shared(x)` take a type argument,
//! so they need no rule of their own.
//!
//! The walks only run once a slice type exists (`Checker::slices_named`): one written in a type
//! (`instantiate_type`), the source parameter of a buffer method, or a coercion to a slice.
//! Before that no type can hold one, which is the whole of most programs and of the prelude, and
//! the rules cost a load. Debug builds check every type the zonker sees against the flag.

use colibri_syntax::{Diagnostic, Span};

use crate::checker::Checker;
use crate::sendable::{MAX_TYPE_SIZE, MAX_TYPES_VISITED, type_size};
use crate::types::{Ty, is_slice_type};

/// A lent type found inside a type, and where.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct LentHit {
    /// The lent type as written: `Slice[f32]`.
    pub shown: String,
    /// The steps from the type that was looked at down to it, as in the sendability paths:
    /// `.0`, `[_]`, `[entry _].value`. Empty when the type is the lent type itself.
    pub path: String,
}

impl LentHit {
    /// Whether the type that was looked at is itself the lent type (as opposed to holding one).
    pub fn is_whole(&self) -> bool {
        self.path.is_empty()
    }
}

/// Whether `ty` may be or hold a `Slice` or `SliceMut`: `false` is certain, `true` may be a
/// false alarm (a type too big to look through in `budget` steps is let through to the full
/// walk). Allocates nothing; the full walk, which names the path, allocates.
fn may_hold_slice(ty: &Ty, budget: &mut u32) -> bool {
    if *budget == 0 {
        return true;
    }
    *budget -= 1;
    match ty {
        Ty::Adt(id, args) => is_slice_type(*id) || args.iter().any(|t| may_hold_slice(t, budget)),
        Ty::Dyn(_, args) => args.iter().any(|t| may_hold_slice(t, budget)),
        Ty::Tuple(items) => items.iter().any(|t| may_hold_slice(t, budget)),
        Ty::Option(t) | Ty::Range(t) | Ty::Ptr(t) | Ty::List(t) | Ty::Set(t) => {
            may_hold_slice(t, budget)
        }
        Ty::Map(k, v) => may_hold_slice(k, budget) || may_hold_slice(v, budget),
        Ty::Fn(_, ret) => may_hold_slice(ret, budget),
        _ => false,
    }
}

/// Where a lent type was found where it must not be, for the wording of the error.
pub(crate) enum LentSite {
    /// A field: its owner's name and its own.
    Field(String, String),
    /// The return type of a function.
    Return,
    /// A module-level binding.
    Global(String),
    /// A closure's capture of a variable of this name.
    Capture(String),
    /// An argument of `go`.
    Go,
    /// A value made into an interface value of this type.
    Dyn(String),
    /// A type argument of a generic function.
    TypeArg,
    /// A part of a type that is not itself lent (an element, a payload, a type argument), seen
    /// in a local, an expression or a parameter: the whole type is shown.
    Part(String),
}

const WHY: &str = "a `Slice` or `SliceMut` is lent for the length of one call: use it where it was given, as a parameter or a local, and copy what must be kept into a `Buffer[T]`";

impl Checker<'_> {
    /// The design's `is_lent_ty`: the first lent type in `ty` (`Slice` or `SliceMut`, or one that
    /// a struct, tuple, collection or generic holds), and where it is; `None` when `ty` is not
    /// lent. It is `ty` itself or a part of it. A function type holds the lent types
    /// of its result, and not of its parameters (a callback that takes a `Slice` is fine: the
    /// slice is lent to it for the call).
    #[inline]
    pub(crate) fn is_lent_ty(&self, ty: &Ty) -> Option<LentHit> {
        if !self.lent_possible(ty) {
            return None;
        }
        self.find_lent(ty)
    }

    #[inline(never)]
    fn find_lent(&self, ty: &Ty) -> Option<LentHit> {
        // Almost every type has no slice anywhere in it: say so without allocating.
        let mut budget = 256u32;
        if !may_hold_slice(ty, &mut budget) {
            return None;
        }
        let mut path = String::new();
        let mut done = std::collections::HashSet::new();
        self.lent_walk(ty, &mut path, &mut done)
    }

    /// `false` when no `Slice` or `SliceMut` type has been made yet, so that `ty` cannot hold one
    /// (`Checker::slices_named`): the common case, which costs a load. Debug builds check that
    /// the flag is right.
    #[inline]
    pub(crate) fn lent_possible(&self, ty: &Ty) -> bool {
        if !self.slices_named {
            debug_assert!(
                {
                    let mut budget = 4096u32;
                    !may_hold_slice(ty, &mut budget) || budget == 0
                },
                "a slice type that no flagged site made: {ty:?}"
            );
            return false;
        }
        true
    }

    fn lent_walk(
        &self,
        ty: &Ty,
        path: &mut String,
        done: &mut std::collections::HashSet<Ty>,
    ) -> Option<LentHit> {
        let step = |this: &Self, ty: &Ty, text: &str, path: &mut String, done: &mut _| {
            let at = path.len();
            path.push_str(text);
            let r = this.lent_walk(ty, path, done);
            path.truncate(at);
            r
        };
        match ty {
            Ty::Adt(id, args) if is_slice_type(*id) => Some(LentHit {
                shown: self.show_ty(ty),
                path: path.clone(),
            }),
            Ty::Tuple(items) => items
                .iter()
                .enumerate()
                .find_map(|(i, t)| step(self, t, &format!(".{i}"), path, done)),
            Ty::Option(t) => step(self, t, ".some", path, done),
            Ty::Range(t) | Ty::Ptr(t) => step(self, t, "[_]", path, done),
            Ty::List(t) | Ty::Set(t) => step(self, t, "[_]", path, done),
            Ty::Map(k, v) => step(self, k, "[entry _].key", path, done)
                .or_else(|| step(self, v, "[entry _].value", path, done)),
            Ty::Fn(_, ret) => step(self, ret, "()->", path, done),
            Ty::Dyn(id, args) => {
                let name = self.type_name_of(*id);
                args.iter()
                    .enumerate()
                    .find_map(|(i, t)| step(self, t, &format!(" in {name}[{i}]"), path, done))
            }
            Ty::Adt(id, args) => {
                if done.len() >= MAX_TYPES_VISITED
                    || type_size(ty, MAX_TYPE_SIZE) > MAX_TYPE_SIZE
                    || self.out_of_stack()
                    || !done.insert(ty.clone())
                {
                    return None;
                }
                // Every way a lent type can be inside a user type is through a type argument:
                // a field cannot be lent (`check_field_lent`), so a `Box[Slice[f32]]` is the
                // only way to hold one.
                let name = self.type_name_of(*id);
                args.iter()
                    .enumerate()
                    .find_map(|(i, t)| step(self, t, &format!(".{name}[{i}]"), path, done))
            }
            _ => None,
        }
    }

    fn type_name_of(&self, id: crate::types::TypeId) -> String {
        self.types
            .get(id.0 as usize)
            .map(|d| d.display_name().into_owned())
            .unwrap_or_default()
    }

    /// Reports `hit` found at `site`.
    pub(crate) fn report_lent(&mut self, site: &LentSite, hit: &LentHit, span: Span) {
        let diag = self.lent_diagnostic(site, hit, span);
        if self.lent_seen.insert((diag.span, diag.message.clone())) {
            self.report(diag);
        }
    }

    /// The same, for a pass that collects its diagnostics itself (the zonker).
    pub(crate) fn report_lent_to(
        &mut self,
        diags: &mut Vec<Diagnostic>,
        site: &LentSite,
        hit: &LentHit,
        span: Span,
    ) {
        let diag = self.lent_diagnostic(site, hit, span);
        if self.lent_seen.insert((diag.span, diag.message.clone())) {
            diags.push(diag);
        }
    }

    fn lent_diagnostic(&self, site: &LentSite, hit: &LentHit, span: Span) -> Diagnostic {
        let at = if hit.is_whole() {
            String::new()
        } else {
            format!(" (at `{}`)", hit.path)
        };
        let shown = &hit.shown;
        let message = match site {
            LentSite::Field(owner, field) => {
                format!(
                    "the field `{owner}.{field}` cannot hold a `{shown}`{at}: a field outlives every call"
                )
            }
            LentSite::Return => {
                format!(
                    "a function cannot return a `{shown}`{at}: it only lives as long as the call that was given it"
                )
            }
            LentSite::Global(name) => {
                format!(
                    "`{name}` cannot hold a `{shown}`{at}: a module-level value outlives every call"
                )
            }
            LentSite::Capture(name) => format!(
                "a closure cannot capture `{name}`, a `{shown}`: it only lives as long as the call that was given it"
            ),
            LentSite::Go => format!(
                "`go` cannot be given a `{shown}`{at}: the coroutine would outlive the call that lent it"
            ),
            LentSite::Dyn(iface) => format!(
                "a `{shown}`{at} cannot be made a `{iface}`: the interface value could keep it past the call"
            ),
            LentSite::TypeArg => format!(
                "a type argument cannot be a `{shown}`{at}: a generic function or type could store it"
            ),
            LentSite::Part(whole) => format!(
                "a `{shown}` cannot be part of a `{whole}`{at}: it is lent for one call and cannot be stored"
            ),
        };
        let hint = match site {
            LentSite::Capture(_) => {
                "pass the slice to the closure as a parameter instead".to_string()
            }
            LentSite::Field(..) => {
                "keep a `Buffer[T]` in the field and copy into it with `copy_from`".to_string()
            }
            _ => WHY.to_string(),
        };
        Diagnostic::error(message, span).with_hint(hint)
    }

    /// A field type may not be, or hold, a lent type.
    pub(crate) fn check_field_lent(&mut self, ty: &Ty, owner: &str, field: &str, span: Span) {
        if let Some(hit) = self.is_lent_ty(ty) {
            self.report_lent(
                &LentSite::Field(owner.to_string(), field.to_string()),
                &hit,
                span,
            );
        }
    }
}

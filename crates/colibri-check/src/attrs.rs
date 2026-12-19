//! Attribute vocabulary: which attributes exist and the message for one that does not.

use colibri_syntax::Diagnostic;
use colibri_syntax::ast::{Attr, Item, ItemKind};

use crate::checker::Checker;

/// Where an attribute was written.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum AttrSite {
    /// A declaration at module level.
    Item,
    /// A method or interface member inside an `impl` or `interface`.
    Member,
    /// A field of a struct or class.
    Field,
    /// A function declared in an `extern` block.
    ExternFn,
}

/// The warnings `@allow(name)` can silence, with what each one is about.
pub const LINTS: &[(&str, &str)] = &[
    ("unused_variable", "a variable that is never read"),
    ("unused_mut", "a `mut` that nothing needs"),
    (
        "unused_import",
        "an import, or a name of one, that is never used",
    ),
    (
        "unused_value",
        "an expression whose value is dropped and that has no effect",
    ),
    ("unused_result", "a `Result` that is dropped"),
    (
        "unreachable_code",
        "code after a `return`, `break` or `panic`",
    ),
    (
        "unreachable_arm",
        "a `match` arm that an earlier arm already covers",
    ),
    (
        "shadowed_binding",
        "a `let` that hides one of the same block",
    ),
    ("deprecated", "a use of something marked `@deprecated`"),
];

impl Checker<'_> {
    /// Reads the `@allow(name, ..)` of `items` and of the methods of their `impl` and
    /// `interface` blocks. It runs before the items are declared, so that a warning about a
    /// signature or a field type is silenced too.
    pub(crate) fn record_allows(&mut self, items: &[&Item]) {
        for item in items {
            for attr in item.attrs.iter().filter(|a| a.name.name == "allow") {
                self.record_allow(attr, item.span);
            }
            let members: &[Item] = match &item.kind {
                ItemKind::Impl(decl) => &decl.items,
                ItemKind::Interface(decl) => &decl.items,
                _ => &[],
            };
            for member in members.iter().filter(|m| matches!(m.kind, ItemKind::Fn(_))) {
                for attr in member.attrs.iter().filter(|a| a.name.name == "allow") {
                    self.record_allow(attr, member.span);
                }
            }
        }
    }

    /// Reads `@allow(name, ..)` on `item` and silences those warnings inside the item.
    fn record_allow(&mut self, attr: &Attr, item_span: colibri_syntax::Span) {
        let mut names: Vec<&'static str> = Vec::new();
        for arg in &attr.args {
            let name = match &arg.kind {
                colibri_syntax::ast::ExprKind::Ident(id) => Some(id.name.as_str()),
                _ => None,
            };
            match name.and_then(|n| LINTS.iter().find(|(l, _)| *l == n)) {
                Some((lint, _)) => names.push(lint),
                None => {
                    let shown = name.map_or_else(|| "this".to_string(), |n| format!("`{n}`"));
                    let known: Vec<String> = LINTS.iter().map(|(l, _)| format!("`{l}`")).collect();
                    self.report(
                        Diagnostic::error(
                            format!("{shown} is not the name of a warning"),
                            arg.span,
                        )
                        .with_hint(format!(
                            "`@allow` takes the names of warnings: {}",
                            known.join(", ")
                        )),
                    );
                }
            }
        }
        if attr.args.is_empty() {
            self.report(
                Diagnostic::error("`@allow` needs the name of a warning", attr.span).with_hint(
                    "write `@allow(unused_variable)`; several names are separated by commas",
                ),
            );
        }
        if !names.is_empty() {
            self.allows.push((item_span, names));
        }
    }

    /// Whether `@allow` silences the warning `lint` at `span`.
    pub(crate) fn allowed(&self, lint: &str, span: colibri_syntax::Span) -> bool {
        self.allows.iter().any(|(at, names)| {
            at.file == span.file
                && at.start <= span.start
                && span.end <= at.end
                && names.contains(&lint)
        })
    }

    /// Reports an attribute that does not exist (or not here), with the ones that do.
    pub(crate) fn unknown_attribute(&mut self, attr: &Attr, site: AttrSite) {
        let name = attr.name.name.as_str();
        let (what, known) = match site {
            AttrSite::Item => (
                "",
                "`@when(cond)`, `@deprecated(\"msg\")` and `@allow(warning)` on a declaration, `@realtime` on a function, `@repr(C)` on a struct, `@link(\"lib\")` on an `extern` block",
            ),
            AttrSite::Member => (
                " on a method",
                "`@deprecated(\"msg\")`, `@allow(warning)` and `@realtime`",
            ),
            AttrSite::Field => (
                " on a field",
                "`@rename(\"key\")`, `@skip`, `@skip_none`, `@describe(\"text\")` and `@deprecated(\"msg\")`",
            ),
            AttrSite::ExternFn => (" on an extern function", "`@deprecated(\"msg\")`"),
        };
        if name == "when" && site != AttrSite::Item {
            let hint = match site {
                AttrSite::Field => {
                    "a field cannot be left out of one build: the struct would have a different shape in each; put `@when` on the whole struct, or keep the field and decide its value in code"
                }
                AttrSite::ExternFn => {
                    "put the function in an `extern` block of its own that has the attribute"
                }
                _ => {
                    "put the method in its own `impl` block that has the attribute, or the code that needs the condition in a function that does"
                }
            };
            self.report(
                Diagnostic::error("`@when` applies to top-level items only", attr.span)
                    .with_hint(hint),
            );
            return;
        }
        let mut diag = Diagnostic::error(format!("unknown attribute `@{name}`{what}"), attr.span)
            .with_hint(format!("the attributes are {known}"));
        if name == "inline" {
            diag = diag.with_hint(format!(
                "`@inline` was removed: inlining is the engine's decision, so there is nothing to write; the attributes are {known}"
            ));
        }
        if name == "io" {
            diag = diag.with_hint(
                "`@io` declares an io class and its accessors, and appears only in a host interface file (`@io @host class` and `@io(accessor)` on its methods)",
            );
        }
        self.report(diag);
    }

    /// Checks the attributes of a method or interface member.
    pub(crate) fn check_member_attrs(&mut self, item: &Item) {
        for attr in &item.attrs {
            match (&item.kind, attr.name.name.as_str()) {
                (ItemKind::Fn(_), "deprecated") => {}
                // Read with the item's own (`record_allows`).
                (ItemKind::Fn(_), "allow") => {}
                // Read when the method is declared (`realtime_attr`).
                (ItemKind::Fn(_), "realtime") => {}
                _ => self.unknown_attribute(attr, AttrSite::Member),
            }
        }
    }

    /// Whether `attrs` has `@realtime` (real-time design §6.1). It takes no arguments and is
    /// written once; a malformed one is reported and still counts as written.
    pub(crate) fn realtime_attr(&mut self, attrs: &[Attr]) -> bool {
        let mut found = false;
        for attr in attrs.iter().filter(|a| a.name.name == "realtime") {
            if !attr.args.is_empty() {
                self.report(
                    Diagnostic::error("`@realtime` takes no arguments", attr.span)
                        .with_hint("write `@realtime` on its own line above the function"),
                );
            }
            if found {
                self.report(Diagnostic::error(
                    "a function has one `@realtime`",
                    attr.span,
                ));
            }
            found = true;
        }
        // A host interface marks its functions `@realtime` for the code that calls them; only a
        // program's own mark asks for the pass.
        if found && !self.collecting_host && self.extern_lib.is_none() {
            self.realtime_seen = true;
        }
        found
    }
}

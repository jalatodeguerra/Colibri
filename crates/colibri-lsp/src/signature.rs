//! `textDocument/signatureHelp`: parameter hints and docs at call sites.

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::Arc;

use colibri_check::insight::MemberKind;
use colibri_check::package::ImportTarget;
use colibri_syntax::ast::{ExprKind, FnDecl, ImportKind, ItemKind, TopLevel, TypeExpr, TypeKind};
use colibri_syntax::{FileId, Span, StrPart, Token, TokenKind, lex};
use lsp_types::{
    Documentation, MarkupContent, MarkupKind, ParameterInformation, ParameterLabel, SignatureHelp,
    SignatureInformation,
};

use crate::analysis::{Analysis, Overlay, Settings, analyze};
use crate::completion::{self, Env};
use crate::rename;
use crate::resolve::{DefKind, ModRef, Target, scope_at};

/// The enclosing call at the cursor.
#[derive(Debug, PartialEq, Eq)]
pub struct CallSite {
    /// Byte offset of the opening `(`.
    pub open_paren: usize,
    /// Zero-based index of the active argument (top-level commas since `open_paren`).
    pub active_param: u32,
    /// Byte range of the trailing identifier of the callee (e.g. `scale` in `p.scale(`).
    pub callee_ident: (usize, usize),
    /// If the callee is `receiver.member(`, the byte range of `receiver`.
    pub receiver: Option<(usize, usize)>,
}

/// Computes signature help at byte `offset` in `env.text`.
pub fn signature_help(
    env: &Env<'_>,
    buffers: &HashMap<PathBuf, Arc<str>>,
    settings: &Settings,
    offset: usize,
) -> Option<SignatureHelp> {
    let mut offset = offset.min(env.text.len());
    while !env.text.is_char_boundary(offset) {
        offset -= 1;
    }
    let site = find_call_site(env.text, offset)?;
    let (label, doc) = resolve_call(env, buffers, settings, &site, offset)?;
    let parameters = parse_parameters(&label);
    let documentation = doc.map(|value| {
        Documentation::MarkupContent(MarkupContent {
            kind: MarkupKind::Markdown,
            value,
        })
    });
    Some(SignatureHelp {
        signatures: vec![SignatureInformation {
            label,
            documentation,
            parameters: Some(parameters),
            active_parameter: Some(site.active_param),
        }],
        active_signature: Some(0),
        active_parameter: Some(site.active_param),
    })
}

/// Finds the enclosing call `(`, active parameter index, and callee span at `offset`.
pub fn find_call_site(text: &str, offset: usize) -> Option<CallSite> {
    let (slice_start, slice_end) = active_slice(text, offset)?;
    let (tokens, _) = lex(FileId(0), &text[slice_start..slice_end]);

    #[derive(Clone, Copy)]
    enum Delim {
        Paren { open: usize, commas: u32 },
        Bracket,
        Brace,
    }

    let mut stack: Vec<Delim> = Vec::new();
    for t in &tokens {
        match t.kind {
            TokenKind::LParen => stack.push(Delim::Paren {
                open: slice_start + t.span.start as usize,
                commas: 0,
            }),
            TokenKind::LBracket => stack.push(Delim::Bracket),
            TokenKind::LBrace => stack.push(Delim::Brace),
            TokenKind::RParen => {
                if matches!(stack.last(), Some(Delim::Paren { .. })) {
                    stack.pop();
                }
            }
            TokenKind::RBracket => {
                if matches!(stack.last(), Some(Delim::Bracket)) {
                    stack.pop();
                }
            }
            TokenKind::RBrace => {
                if matches!(stack.last(), Some(Delim::Brace)) {
                    stack.pop();
                }
            }
            TokenKind::Comma => {
                if let Some(Delim::Paren { commas, .. }) = stack.last_mut() {
                    *commas += 1;
                }
            }
            TokenKind::Eof => break,
            _ => {}
        }
    }

    for delim in stack.iter().rev() {
        let &Delim::Paren { open, commas } = delim else {
            continue;
        };
        match call_site_for_paren(text, &tokens, slice_start, open, commas) {
            CallMatch::Found(site) => return Some(site),
            CallMatch::FnHeader => return None,
            CallMatch::NotACall => {}
        }
    }
    None
}

enum CallMatch {
    Found(CallSite),
    FnHeader,
    NotACall,
}

fn call_site_for_paren(
    text: &str,
    tokens: &[Token],
    slice_start: usize,
    open: usize,
    commas: u32,
) -> CallMatch {
    let before: Vec<&Token> = tokens
        .iter()
        .filter(|t| {
            slice_start + t.span.end as usize <= open
                && !matches!(
                    t.kind,
                    TokenKind::Newline | TokenKind::DocComment(_) | TokenKind::Eof
                )
        })
        .collect();
    let Some(mut idx) = before.len().checked_sub(1) else {
        return CallMatch::NotACall;
    };

    // Skip optional generic arguments `callee[T, U](`.
    if before[idx].kind == TokenKind::RBracket {
        let mut depth = 1usize;
        while idx > 0 {
            idx -= 1;
            match before[idx].kind {
                TokenKind::RBracket => depth += 1,
                TokenKind::LBracket => {
                    depth -= 1;
                    if depth == 0 {
                        break;
                    }
                }
                _ => {}
            }
        }
        if depth != 0 || idx == 0 {
            return CallMatch::NotACall;
        }
        idx -= 1;
    }

    if !is_callee_token(&before[idx].kind) {
        return CallMatch::NotACall;
    }

    // Do not trigger inside a function declaration header (`fn f(` / `fn Point.scale(`).
    let mut k = idx;
    while k >= 2 && before[k - 1].kind == TokenKind::Dot && is_callee_token(&before[k - 2].kind) {
        k -= 2;
    }
    if k > 0 && before[k - 1].kind == TokenKind::Fn {
        return CallMatch::FnHeader;
    }

    let callee_ident = (
        slice_start + before[idx].span.start as usize,
        slice_start + before[idx].span.end as usize,
    );
    let receiver = if idx > 0 && before[idx - 1].kind == TokenKind::Dot {
        let dot_pos = slice_start + before[idx - 1].span.start as usize;
        let recv_end = text[..dot_pos].trim_end().len();
        let Some(recv_start) = completion::receiver_start(text, recv_end) else {
            return CallMatch::NotACall;
        };
        Some((recv_start, recv_end))
    } else {
        None
    };

    CallMatch::Found(CallSite {
        open_paren: open,
        active_param: commas,
        callee_ident,
        receiver,
    })
}

fn is_callee_token(kind: &TokenKind) -> bool {
    matches!(
        kind,
        TokenKind::Ident(_) | TokenKind::Some | TokenKind::Ok | TokenKind::Err
    )
}

/// Returns the `(slice_start, offset)` range to lex (recursing into string interpolation
/// holes), or `None` when `offset` is inside a comment.
fn active_slice(text: &str, offset: usize) -> Option<(usize, usize)> {
    let mut slice_start = 0usize;
    let mut slice_end = text.len();
    for _ in 0..64 {
        let (tokens, _) = lex(FileId(0), &text[slice_start..slice_end]);
        let mut prev_end = slice_start;
        let mut nested = None;
        for t in &tokens {
            let s = slice_start + t.span.start as usize;
            let e = slice_start + t.span.end as usize;
            match &t.kind {
                TokenKind::DocComment(_) if s <= offset && offset <= e => return None,
                TokenKind::Str(lit) if s < offset && offset <= e => {
                    for p in &lit.parts {
                        if let StrPart::Interp { expr, .. } = p {
                            let es = slice_start + expr.start as usize;
                            let ee = slice_start + expr.end as usize;
                            if es <= offset && offset <= ee {
                                nested = Some((es, ee));
                                break;
                            }
                        }
                    }
                    if nested.is_none() {
                        prev_end = offset;
                    }
                    break;
                }
                _ => {}
            }
            if e <= offset {
                prev_end = e;
            }
        }
        if let Some((ns, ne)) = nested {
            slice_start = ns;
            slice_end = ne;
            continue;
        }
        if offset_in_comment_gap(&text[prev_end.min(offset)..offset]) {
            return None;
        }
        return Some((slice_start, offset));
    }
    None
}

fn offset_in_comment_gap(gap: &str) -> bool {
    let bytes = gap.as_bytes();
    let mut i = 0;
    let mut in_line = false;
    let mut block_depth = 0usize;
    while i < bytes.len() {
        if in_line {
            if bytes[i] == b'\n' {
                in_line = false;
            }
            i += 1;
        } else if block_depth > 0 {
            if bytes[i..].starts_with(b"/*") {
                block_depth += 1;
                i += 2;
            } else if bytes[i..].starts_with(b"*/") {
                block_depth -= 1;
                i += 2;
            } else {
                i += 1;
            }
        } else if bytes[i..].starts_with(b"//") {
            in_line = true;
            i += 2;
        } else if bytes[i..].starts_with(b"/*") {
            block_depth = 1;
            i += 2;
        } else {
            i += 1;
        }
    }
    in_line || block_depth > 0
}

fn resolve_call(
    env: &Env<'_>,
    buffers: &HashMap<PathBuf, Arc<str>>,
    settings: &Settings,
    site: &CallSite,
    offset: usize,
) -> Option<(String, Option<String>)> {
    let callee_name = env.text.get(site.callee_ident.0..site.callee_ident.1)?;
    let file = env.analysis.file_of(env.path)?;

    // 1. Direct lookup from Insight when the call already checked cleanly.
    if !env.analysis.insight.facts().is_empty()
        && let Some(fact) = env
            .analysis
            .insight
            .at(file, site.callee_ident.0 as u32, callee_name)
        && fact.text.starts_with("fn ")
    {
        let res = env.analysis.resolved();
        let value_receiver = site.receiver.is_some_and(|recv| {
            !is_module_or_type_receiver(env.analysis, res, file, env.text, recv)
        });
        let label = if value_receiver {
            strip_self_param(&fact.text)
        } else {
            fact.text.clone()
        };
        let doc = doc_for_fact(env.analysis, res, file, env.text, fact, site);
        return Some((label, doc));
    }

    // 2. Receiver-qualified calls: `module.fn(`, `Type.fn(`, `module.Type.fn(`, or `value.method(`.
    if let Some(recv) = site.receiver {
        if let Some(found) = resolve_qualified_call(env.analysis, file, env.text, recv, callee_name)
        {
            return Some(found);
        }
        if let Some(found) = resolve_value_method(env, buffers, settings, recv, callee_name, offset)
        {
            return Some(found);
        }
        return None;
    }

    // 3. Unqualified calls: local fn-typed bindings, module-level fns, imported fns, builtins.
    resolve_direct_call(env, file, site.callee_ident.0, callee_name)
}

fn is_module_or_type_receiver(
    analysis: &Analysis,
    res: &crate::resolve::Resolution,
    file: FileId,
    text: &str,
    recv: (usize, usize),
) -> bool {
    let recv_text = text.get(recv.0..recv.1).map(str::trim).unwrap_or_default();
    if recv_text.is_empty() {
        return false;
    }
    let end_pos = recv.1.saturating_sub(1) as u32;
    if let Some(occ_idx) = rename::occ_at(res, file, end_pos) {
        match &res.occs[occ_idx].target {
            Target::Def(d) => {
                if let Some(info) = res.defs.get(d)
                    && matches!(info.kind, DefKind::Module | DefKind::Type)
                {
                    return true;
                }
            }
            Target::External(ext) => {
                let has_module = |m: &str| !analysis.host.module_syntax(m).is_empty();
                let has_module_type = |m: &str, ty: &str| {
                    analysis
                        .host
                        .module_syntax(m)
                        .iter()
                        .any(|f| has_type_named(f, ty))
                };
                if let Some((module, ty)) = ext.rsplit_once('.')
                    && ty.chars().next().is_some_and(char::is_uppercase)
                {
                    if has_module_type(module, ty)
                        || (!module.starts_with("std.")
                            && has_module_type(&format!("std.{module}"), ty))
                    {
                        return true;
                    }
                } else if has_module(ext)
                    || (!ext.starts_with("std.") && has_module(&format!("std.{ext}")))
                {
                    return true;
                }
            }
        }
    }
    false
}

fn has_type_named(file: &colibri_syntax::ast::File, name: &str) -> bool {
    file.items.iter().any(|top| {
        let TopLevel::Item(it) = top else {
            return false;
        };
        match &it.kind {
            ItemKind::Struct(s) => s.name.name == name,
            ItemKind::Enum(e) => e.name.name == name,
            ItemKind::Interface(i) => i.name.name == name,
            ItemKind::TypeAlias(t) => t.name.name == name,
            _ => false,
        }
    })
}

fn doc_for_fact(
    analysis: &Analysis,
    res: &crate::resolve::Resolution,
    file: FileId,
    text: &str,
    fact: &colibri_check::insight::Fact,
    site: &CallSite,
) -> Option<String> {
    if let Some(def) = fact.def {
        return analysis.doc_comment(def).map(str::to_string);
    }
    if let Some(occ_idx) = rename::occ_at(res, file, site.callee_ident.0 as u32)
        && let Target::External(ext) = &res.occs[occ_idx].target
        && let Some(doc) = std_doc_from_external(ext)
    {
        return Some(doc.to_string());
    }
    if let Some(recv) = site.receiver {
        let member = text.get(site.callee_ident.0..site.callee_ident.1)?;
        if let Some(ty_name) = receiver_std_type(analysis, res, file, text, recv)
            && let Some((module, ty)) = ty_name.split_once('.')
            && let Some(doc) = lookup_std_doc(module, &format!("{ty}.{member}"))
        {
            return Some(doc.to_string());
        }
    }
    None
}

fn receiver_std_type(
    analysis: &Analysis,
    res: &crate::resolve::Resolution,
    file: FileId,
    text: &str,
    recv: (usize, usize),
) -> Option<String> {
    if recv.1 > 0
        && let Some(occ_idx) = rename::occ_at(res, file, (recv.1 - 1) as u32)
    {
        match &res.occs[occ_idx].target {
            Target::External(ext) => {
                if let Some(rest) = ext.strip_prefix("std.") {
                    return Some(rest.to_string());
                }
            }
            Target::Def(decl) => {
                if let Some(ty) = analysis.insight.binding_type(*decl) {
                    let base = ty
                        .strip_prefix("std.")
                        .unwrap_or(ty)
                        .trim_end_matches('?')
                        .split('[')
                        .next()
                        .unwrap_or(ty);
                    return Some(base.to_string());
                }
            }
        }
    }
    let ty = analysis
        .insight
        .type_at(Span::new(file, recv.0 as u32, recv.1 as u32))
        .or_else(|| {
            let raw = text.get(recv.0..recv.1)?;
            let inner = raw.strip_prefix('(')?.strip_suffix(')')?;
            let lead = inner.len() - inner.trim_start().len();
            let s = recv.0 + 1 + lead;
            let e = s + inner.trim().len();
            analysis
                .insight
                .type_at(Span::new(file, s as u32, e as u32))
        })?;
    let base = ty
        .strip_prefix("std.")
        .unwrap_or(ty)
        .trim_end_matches('?')
        .split('[')
        .next()
        .unwrap_or(ty);
    Some(base.to_string())
}

fn resolve_qualified_call(
    analysis: &Analysis,
    file: FileId,
    text: &str,
    recv: (usize, usize),
    callee_name: &str,
) -> Option<(String, Option<String>)> {
    let recv_text = text.get(recv.0..recv.1)?.trim();
    if recv_text.is_empty() {
        return None;
    }
    let res = analysis.resolved();
    let module_idx = analysis.module_of(file)?;
    let module_scope = res.module_scope_of(module_idx);
    let detail = completion::details(analysis);

    if recv_text.chars().all(|c| c.is_alphanumeric() || c == '_') {
        // `module.fn(`
        if let Some(target) = module_scope
            .iter()
            .find(|(n, k, _)| n == recv_text && *k == DefKind::Module)
            .and_then(|(_, _, s)| res.module_refs.get(s))
        {
            return module_fn_signature(analysis, &detail, target, callee_name);
        }
        // `Type.fn(`
        if let Some((_, _, type_span)) = module_scope
            .iter()
            .find(|(n, k, _)| n == recv_text && *k == DefKind::Type)
        {
            if let Some(m) = res
                .type_members
                .get(type_span)
                .into_iter()
                .flatten()
                .find(|m| m.name == callee_name && m.kind == DefKind::Method && !m.receiver)
            {
                let sig = detail.get(&m.span).cloned().or_else(|| {
                    fn_decl_signature_by_span(analysis, m.span, Some(recv_text), false)
                })?;
                let doc = analysis.doc_comment(m.span).map(str::to_string);
                return Some((sig, doc));
            }
            // Imported host type (`import rand.{Rng}; Rng.new(`).
            if let Some(found) = host_imported_type_fn(analysis, module_idx, recv_text, callee_name)
            {
                return Some(found);
            }
        }
        return None;
    }

    // `module.Type.fn(`
    if let Some((module, ty_name)) = recv_text.split_once('.')
        && !ty_name.contains('.')
        && module.chars().all(|c| c.is_alphanumeric() || c == '_')
        && ty_name.chars().all(|c| c.is_alphanumeric() || c == '_')
        && let Some(target) = module_scope
            .iter()
            .find(|(n, k, _)| n == module && *k == DefKind::Module)
            .and_then(|(_, _, s)| res.module_refs.get(s))
    {
        return qualified_type_fn_signature(analysis, res, &detail, target, ty_name, callee_name);
    }

    None
}

fn module_fn_signature(
    analysis: &Analysis,
    detail: &HashMap<Span, String>,
    target: &ModRef,
    fn_name: &str,
) -> Option<(String, Option<String>)> {
    match target {
        ModRef::Source(m) => {
            let file = analysis.program.files.get(*m)?;
            for top in &file.items {
                let TopLevel::Item(it) = top else { continue };
                match &it.kind {
                    ItemKind::Fn(f) if f.name.name == fn_name => {
                        let sig = detail
                            .get(&f.name.span)
                            .cloned()
                            .unwrap_or_else(|| format_fn_decl(f, None, false));
                        let doc = analysis.doc_comment(f.name.span).map(str::to_string);
                        return Some((sig, doc));
                    }
                    ItemKind::Extern(block) => {
                        for m_item in &block.items {
                            if let ItemKind::Fn(f) = &m_item.kind
                                && f.name.name == fn_name
                            {
                                let sig = detail
                                    .get(&f.name.span)
                                    .cloned()
                                    .unwrap_or_else(|| format_fn_decl(f, None, false));
                                let doc = analysis.doc_comment(f.name.span).map(str::to_string);
                                return Some((sig, doc));
                            }
                        }
                    }
                    _ => {}
                }
            }
            None
        }
        ModRef::Host(host_name) => host_fn_signature(analysis, host_name, fn_name),
    }
}

fn host_fn_signature(
    analysis: &Analysis,
    host_name: &str,
    fn_name: &str,
) -> Option<(String, Option<String>)> {
    for file in analysis.host.module_syntax(host_name) {
        for top in &file.items {
            let TopLevel::Item(it) = top else { continue };
            if let ItemKind::Fn(f) = &it.kind
                && f.name.name == fn_name
            {
                let sig = format_fn_decl(f, None, false);
                let doc = host_name
                    .strip_prefix("std.")
                    .and_then(|m| lookup_std_doc(m, fn_name))
                    .map(str::to_string);
                return Some((sig, doc));
            }
        }
    }
    None
}

fn host_type_fn_signature(
    analysis: &Analysis,
    host_name: &str,
    ty_name: &str,
    fn_name: &str,
) -> Option<(String, Option<String>)> {
    for file in analysis.host.module_syntax(host_name) {
        for top in &file.items {
            let TopLevel::Item(it) = top else { continue };
            if let ItemKind::Impl(imp) = &it.kind
                && imp.interface.is_none()
                && matches!(&imp.target.kind, TypeKind::Named { path, .. }
                    if path.len() == 1 && path[0].name == ty_name)
            {
                for m in &imp.items {
                    if let ItemKind::Fn(f) = &m.kind
                        && f.name.name == fn_name
                        && f.receiver.is_none()
                    {
                        let sig = format_fn_decl(f, Some(ty_name), false);
                        let doc = host_name
                            .strip_prefix("std.")
                            .and_then(|m| lookup_std_doc(m, &format!("{ty_name}.{fn_name}")))
                            .map(str::to_string);
                        return Some((sig, doc));
                    }
                }
            }
        }
    }
    None
}

fn host_imported_type_fn(
    analysis: &Analysis,
    module_idx: usize,
    ty_alias: &str,
    fn_name: &str,
) -> Option<(String, Option<String>)> {
    let file = analysis.program.files.get(module_idx)?;
    let imports = &analysis.program.metas.get(module_idx)?.imports;
    for top in &file.items {
        let TopLevel::Item(it) = top else { continue };
        let ItemKind::Import(imp) = &it.kind else {
            continue;
        };
        let Some(ImportTarget::Host(host_name)) = imports.get(&it.id) else {
            continue;
        };
        if let ImportKind::Names(names) = &imp.kind {
            for n in names {
                let bound = n.alias.as_ref().unwrap_or(&n.name);
                if bound.name == ty_alias
                    && let Some(found) =
                        host_type_fn_signature(analysis, host_name, &n.name.name, fn_name)
                {
                    return Some(found);
                }
            }
        }
    }
    None
}

fn qualified_type_fn_signature(
    analysis: &Analysis,
    res: &crate::resolve::Resolution,
    detail: &HashMap<Span, String>,
    target: &ModRef,
    ty_name: &str,
    fn_name: &str,
) -> Option<(String, Option<String>)> {
    match target {
        ModRef::Source(m) => {
            let (def, _) = res
                .defs
                .iter()
                .filter(|(span, d)| {
                    d.kind == DefKind::Type
                        && d.module == *m
                        && d.name == ty_name
                        && res.type_members.contains_key(*span)
                })
                .min_by_key(|(span, _)| (span.file, span.start))?;
            let member = res.type_members[def]
                .iter()
                .find(|m| m.name == fn_name && m.kind == DefKind::Method && !m.receiver)?;
            let sig = detail.get(&member.span).cloned().or_else(|| {
                fn_decl_signature_by_span(analysis, member.span, Some(ty_name), false)
            })?;
            let doc = analysis.doc_comment(member.span).map(str::to_string);
            Some((sig, doc))
        }
        ModRef::Host(host_name) => host_type_fn_signature(analysis, host_name, ty_name, fn_name),
    }
}

fn resolve_value_method(
    env: &Env<'_>,
    buffers: &HashMap<PathBuf, Arc<str>>,
    settings: &Settings,
    recv: (usize, usize),
    method_name: &str,
    offset: usize,
) -> Option<(String, Option<String>)> {
    // 1. Try current analysis if it checked.
    if !env.analysis.insight.facts().is_empty()
        && let Some(file) = env.analysis.file_of(env.path)
    {
        let span = Span::new(file, recv.0 as u32, recv.1 as u32);
        if let Some(found) = method_from_analysis(env.analysis, span, method_name) {
            return Some(found);
        }
    }

    // 2. Repair the incomplete call (`p.scale(1, ` -> `p `) and analyze.
    if let Some(repaired) = repair_call(env.text, recv.1, offset) {
        let mut buf = buffers.clone();
        buf.insert(env.path.to_path_buf(), Arc::from(repaired.as_str()));
        let (repaired_analysis, _) = analyze(env.path, &Overlay::new(&buf), settings);
        if let Some(file) = repaired_analysis.file_of(env.path) {
            let span = Span::new(file, recv.0 as u32, recv.1 as u32);
            if let Some(found) = method_from_analysis(&repaired_analysis, span, method_name) {
                return Some(found);
            }
        }
    }

    // 3. Fall back to the last good analysis.
    let (old, good_analysis) = env.good?;
    let good_file = good_analysis.file_of(env.path)?;
    if let Some(mapped) = completion::map_span(old, env.text, recv) {
        let span = Span::new(good_file, mapped.0 as u32, mapped.1 as u32);
        if let Some(found) = method_from_analysis(good_analysis, span, method_name) {
            return Some(found);
        }
    }
    None
}

fn repair_call(text: &str, recv_end: usize, offset: usize) -> Option<String> {
    if recv_end > offset || offset > text.len() {
        return None;
    }
    let after = &text[offset..];
    let trimmed = after.trim_start();
    let rest = if let Some(after_paren) = trimmed.strip_prefix(')') {
        after_paren
    } else {
        after
    };
    Some(format!("{} {}", &text[..recv_end], rest))
}

fn method_from_analysis(
    analysis: &Analysis,
    recv_span: Span,
    method_name: &str,
) -> Option<(String, Option<String>)> {
    let members = analysis.insight.members_at(recv_span);
    let member = members
        .iter()
        .find(|m| m.name == method_name && m.kind == MemberKind::Method)?;
    let sig = strip_self_param(&member.detail);
    let doc = analysis
        .insight
        .type_at(recv_span)
        .and_then(|ty| method_doc(analysis, ty, method_name));
    Some((sig, doc))
}

fn method_doc(analysis: &Analysis, recv_ty: &str, method_name: &str) -> Option<String> {
    let base = recv_ty
        .strip_prefix("std.")
        .unwrap_or(recv_ty)
        .trim_end_matches('?')
        .split('[')
        .next()
        .unwrap_or(recv_ty);
    if let Some((module, ty)) = base.split_once('.')
        && let Some(doc) = lookup_std_doc(module, &format!("{ty}.{method_name}"))
    {
        return Some(doc.to_string());
    }
    let res = analysis.resolved();
    let short_name = base.rsplit('.').next().unwrap_or(base);
    let def = res
        .defs
        .iter()
        .filter(|(span, d)| {
            d.kind == DefKind::Type && d.name == short_name && res.type_members.contains_key(*span)
        })
        .min_by_key(|(span, _)| (span.file, span.start))
        .map(|(span, _)| *span)?;
    let m = res.type_members[&def]
        .iter()
        .find(|m| m.name == method_name && m.kind == DefKind::Method)?;
    analysis.doc_comment(m.span).map(str::to_string)
}

fn resolve_direct_call(
    env: &Env<'_>,
    file: FileId,
    ident_start: usize,
    name: &str,
) -> Option<(String, Option<String>)> {
    let analysis = env.analysis;
    let res = analysis.resolved();
    let detail = completion::details(analysis);

    // 1. Local or parameter in scope (including closure-typed variables).
    let scope = scope_at(analysis, file, ident_start as u32);
    if let Some(local) = scope.iter().find(|l| l.name == name) {
        if let Some(ty) = analysis.insight.binding_type(local.span)
            && let Some(sig) = fn_type_to_sig(name, ty)
        {
            return Some((sig, None));
        }
        if let Some((old, good)) = env.good
            && let Some(good_file) = good.file_of(env.path)
            && let Some(mapped) = completion::map_span(
                old,
                env.text,
                (local.span.start as usize, local.span.end as usize),
            )
            && let Some(ty) =
                good.insight
                    .binding_type(Span::new(good_file, mapped.0 as u32, mapped.1 as u32))
            && let Some(sig) = fn_type_to_sig(name, ty)
        {
            return Some((sig, None));
        }
    }

    // 2. Module scope: functions, globals, imported source names, or import aliases.
    if let Some(module_idx) = analysis.module_of(file) {
        let module_scope = res.module_scope_of(module_idx);
        if let Some((_, kind, def_span)) = module_scope.iter().find(|(n, _, _)| n == name) {
            match kind {
                DefKind::Function => {
                    let sig = detail
                        .get(def_span)
                        .cloned()
                        .or_else(|| fn_decl_signature_by_span(analysis, *def_span, None, false))?;
                    let doc = analysis.doc_comment(*def_span).map(str::to_string);
                    return Some((sig, doc));
                }
                DefKind::Global => {
                    if let Some(ty) = analysis.insight.binding_type(*def_span)
                        && let Some(sig) = fn_type_to_sig(name, ty)
                    {
                        let doc = analysis.doc_comment(*def_span).map(str::to_string);
                        return Some((sig, doc));
                    }
                }
                DefKind::ImportAlias => {
                    if let Some(found) =
                        resolve_import_alias(analysis, &detail, module_idx, *def_span)
                    {
                        return Some(found);
                    }
                }
                _ => {}
            }
        }

        // 3. Unaliased host import (`import math.{clamp}`).
        if let Some(found) = resolve_unaliased_host_import(analysis, module_idx, name) {
            return Some(found);
        }
    }

    // 4. Default host module functions.
    if let Some(found) = host_fn_signature(analysis, colibri_check::host::DEFAULT_MODULE, name) {
        return Some(found);
    }

    // 5. Fallback to last good analysis for locals/globals if current failed to load.
    if let Some((_, good)) = env.good
        && let Some(good_file) = good.file_of(env.path)
    {
        let good_res = good.resolved();
        let good_detail = completion::details(good);
        if let Some(m) = good.module_of(good_file)
            && let Some((_, DefKind::Function, def_span)) = good_res
                .module_scope_of(m)
                .iter()
                .find(|(n, _, _)| n == name)
        {
            let sig = good_detail
                .get(def_span)
                .cloned()
                .or_else(|| fn_decl_signature_by_span(good, *def_span, None, false))?;
            let doc = good.doc_comment(*def_span).map(str::to_string);
            return Some((sig, doc));
        }
    }

    // 6. Built-in prelude functions.
    builtin_signature(name).map(|s| (s.to_string(), None))
}

fn resolve_import_alias(
    analysis: &Analysis,
    detail: &HashMap<Span, String>,
    module_idx: usize,
    alias_span: Span,
) -> Option<(String, Option<String>)> {
    let file = analysis.program.files.get(module_idx)?;
    let imports = &analysis.program.metas.get(module_idx)?.imports;
    for top in &file.items {
        let TopLevel::Item(it) = top else { continue };
        let ItemKind::Import(imp) = &it.kind else {
            continue;
        };
        let ImportKind::Names(names) = &imp.kind else {
            continue;
        };
        for n in names {
            if n.alias.as_ref().is_some_and(|a| a.span == alias_span) {
                return match imports.get(&it.id) {
                    Some(ImportTarget::Module(m)) => {
                        module_fn_signature(analysis, detail, &ModRef::Source(*m), &n.name.name)
                    }
                    Some(ImportTarget::Host(h)) => host_fn_signature(analysis, h, &n.name.name),
                    Some(ImportTarget::Failed) | None => None,
                };
            }
        }
    }
    None
}

fn resolve_unaliased_host_import(
    analysis: &Analysis,
    module_idx: usize,
    name: &str,
) -> Option<(String, Option<String>)> {
    let file = analysis.program.files.get(module_idx)?;
    let imports = &analysis.program.metas.get(module_idx)?.imports;
    for top in &file.items {
        let TopLevel::Item(it) = top else { continue };
        let ItemKind::Import(imp) = &it.kind else {
            continue;
        };
        let Some(ImportTarget::Host(host_name)) = imports.get(&it.id) else {
            continue;
        };
        if let ImportKind::Names(names) = &imp.kind
            && names
                .iter()
                .any(|n| n.alias.is_none() && n.name.name == name)
            && let Some(found) = host_fn_signature(analysis, host_name, name)
        {
            return Some(found);
        }
    }
    None
}

fn fn_type_to_sig(name: &str, ty: &str) -> Option<String> {
    let rest = ty.strip_prefix("fn(")?;
    Some(format!("fn {name}({rest}"))
}

fn fn_decl_signature_by_span(
    analysis: &Analysis,
    span: Span,
    prefix: Option<&str>,
    skip_receiver: bool,
) -> Option<String> {
    let m = analysis.module_of(span.file)?;
    let file = analysis.program.files.get(m)?;
    for top in &file.items {
        let TopLevel::Item(it) = top else { continue };
        match &it.kind {
            ItemKind::Fn(f) if f.name.span == span => {
                return Some(format_fn_decl(f, prefix, skip_receiver));
            }
            ItemKind::Interface(i) => {
                for m_item in &i.items {
                    if let ItemKind::Fn(f) = &m_item.kind
                        && f.name.span == span
                    {
                        return Some(format_fn_decl(f, prefix, skip_receiver));
                    }
                }
            }
            ItemKind::Impl(imp) => {
                for m_item in &imp.items {
                    if let ItemKind::Fn(f) = &m_item.kind
                        && f.name.span == span
                    {
                        return Some(format_fn_decl(f, prefix, skip_receiver));
                    }
                }
            }
            ItemKind::Extern(block) => {
                for m_item in &block.items {
                    if let ItemKind::Fn(f) = &m_item.kind
                        && f.name.span == span
                    {
                        return Some(format_fn_decl(f, prefix, skip_receiver));
                    }
                }
            }
            _ => {}
        }
    }
    None
}

fn format_fn_decl(f: &FnDecl, prefix: Option<&str>, skip_receiver: bool) -> String {
    let mut out = String::from("fn ");
    if let Some(p) = prefix {
        out.push_str(p);
        out.push('.');
    }
    out.push_str(&f.name.name);
    if !f.generics.is_empty() {
        let gs: Vec<&str> = f.generics.iter().map(|g| g.name.name.as_str()).collect();
        out.push('[');
        out.push_str(&gs.join(", "));
        out.push(']');
    }
    let mut params = Vec::new();
    if !skip_receiver && let Some(r) = f.receiver {
        params.push(if r.mutable {
            "mut self".to_string()
        } else {
            "self".to_string()
        });
    }
    for p in &f.params {
        let mut part = String::new();
        if p.mutable {
            part.push_str("mut ");
        }
        part.push_str(&p.name.name);
        if let Some(ty) = &p.ty {
            part.push_str(": ");
            part.push_str(&render_type(ty));
        }
        params.push(part);
    }
    out.push('(');
    out.push_str(&params.join(", "));
    out.push(')');
    if let Some(ret) = &f.ret {
        out.push_str(" -> ");
        out.push_str(&render_type(ret));
    }
    out
}

fn render_type(ty: &TypeExpr) -> String {
    match &ty.kind {
        TypeKind::Named { path, args } => {
            let base = path
                .iter()
                .map(|id| id.name.as_str())
                .collect::<Vec<_>>()
                .join(".");
            if args.is_empty() {
                base
            } else {
                let rendered: Vec<String> = args.iter().map(render_type).collect();
                format!("{base}[{}]", rendered.join(", "))
            }
        }
        TypeKind::Optional(inner) => format!("{}?", render_type(inner)),
        TypeKind::Weak(inner) => format!("weak {}", render_type(inner)),
        TypeKind::Tuple(items) => {
            let rendered: Vec<String> = items.iter().map(render_type).collect();
            format!("({})", rendered.join(", "))
        }
        TypeKind::Array { elem, len } => {
            let n = match &len.kind {
                ExprKind::Int(v) => v.to_string(),
                _ => "_".to_string(),
            };
            format!("[{}; {n}]", render_type(elem))
        }
        TypeKind::Fn { params, ret } => {
            let ps: Vec<String> = params.iter().map(render_type).collect();
            match ret {
                Some(r) => format!("fn({}) -> {}", ps.join(", "), render_type(r)),
                None => format!("fn({})", ps.join(", ")),
            }
        }
        TypeKind::Never => "!".to_string(),
        TypeKind::Error => "_".to_string(),
    }
}

fn builtin_signature(name: &str) -> Option<&'static str> {
    Some(match name {
        "print" => "fn print(value: Show)",
        "panic" => "fn panic(msg: str) -> !",
        "assert" => "fn assert(cond: bool, msg: str)",
        "assert_eq" => "fn assert_eq[T: Eq](actual: T, expected: T)",
        "assert_ne" => "fn assert_ne[T: Eq](left: T, right: T, message: str = \"\")",
        "assert_ok" => "fn assert_ok[T, E](result: Result[T, E], message: str = \"\") -> T",
        "assert_err" => "fn assert_err[T, E](result: Result[T, E], message: str = \"\") -> E",
        "assert_panics" => "fn assert_panics(f: fn(), message: str = \"\") -> str",
        "assert_near" => {
            "fn assert_near(actual: float, expected: float, eps: float = 0.000001, message: str = \"\")"
        }
        "compare" => "fn compare[T: Ord](a: T, b: T) -> int",
        "wait" => "fn wait(seconds: float)",
        "wait_real" => "fn wait_real(seconds: float)",
        "wait_until" => "fn wait_until(cond: fn() -> bool)",
        "wait_for" => "fn wait_for(signal: Signal)",
        "some" => "fn some[T](value: T) -> T?",
        "ok" => "fn ok[T](value: T) -> Result[T]",
        "err" => "fn err[T](message: str) -> Result[T]",
        _ => return None,
    })
}

/// Strips a leading `self` or `mut self` parameter from a signature label for value-receiver
/// method calls so `activeParameter` lines up with the call-site arguments.
fn strip_self_param(sig: &str) -> String {
    let Some((open, close)) = param_paren_range(sig) else {
        return sig.to_string();
    };
    let inner = sig[open + 1..close].trim();
    let new_inner = if inner == "self" || inner == "mut self" {
        ""
    } else if let Some(rest) = inner.strip_prefix("mut self,") {
        rest.trim_start()
    } else if let Some(rest) = inner.strip_prefix("self,") {
        rest.trim_start()
    } else {
        return sig.to_string();
    };
    format!("{}{new_inner}{}", &sig[..open + 1], &sig[close..])
}

/// Splits the parameter list inside `(...)` of `sig` into [`ParameterInformation`] entries.
pub fn parse_parameters(sig: &str) -> Vec<ParameterInformation> {
    let Some((open, close)) = param_paren_range(sig) else {
        return Vec::new();
    };
    let inner = sig[open + 1..close].trim();
    if inner.is_empty() {
        return Vec::new();
    }
    let mut out = Vec::new();
    let mut depth = 0usize;
    let mut start = 0usize;
    for (i, c) in inner.char_indices() {
        match c {
            '(' | '[' | '{' => depth += 1,
            ')' | ']' | '}' => depth = depth.saturating_sub(1),
            ',' if depth == 0 => {
                let part = inner[start..i].trim();
                if !part.is_empty() {
                    out.push(ParameterInformation {
                        label: ParameterLabel::Simple(part.to_string()),
                        documentation: None,
                    });
                }
                start = i + 1;
            }
            _ => {}
        }
    }
    let tail = inner[start..].trim();
    if !tail.is_empty() {
        out.push(ParameterInformation {
            label: ParameterLabel::Simple(tail.to_string()),
            documentation: None,
        });
    }
    out
}

fn param_paren_range(sig: &str) -> Option<(usize, usize)> {
    let mut bracket_depth = 0usize;
    let mut open = None;
    for (i, c) in sig.char_indices() {
        match c {
            '[' => bracket_depth += 1,
            ']' => bracket_depth = bracket_depth.saturating_sub(1),
            '(' if bracket_depth == 0 => {
                open = Some(i);
                break;
            }
            _ => {}
        }
    }
    let open = open?;
    let mut depth = 0usize;
    for (i, c) in sig[open..].char_indices() {
        match c {
            '(' | '[' | '{' => depth += 1,
            ')' | ']' | '}' => {
                depth = depth.saturating_sub(1);
                if depth == 0 {
                    return Some((open, open + i));
                }
            }
            _ => {}
        }
    }
    None
}

fn lookup_std_doc(module: &str, key: &str) -> Option<&'static str> {
    colibri_std::docs(module)
        .iter()
        .find(|(k, _)| *k == key)
        .map(|(_, doc)| *doc)
}

fn std_doc_from_external(ext: &str) -> Option<&'static str> {
    let rest = ext.strip_prefix("std.")?;
    let (module, key) = rest.split_once('.')?;
    lookup_std_doc(module, key)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn site_at(text: &str) -> Option<CallSite> {
        let at = text.find('|').unwrap();
        let clean = text.replace('|', "");
        find_call_site(&clean, at)
    }

    #[test]
    fn call_site_handles_nesting_strings_and_comments() {
        let s = site_at("add(|)").unwrap();
        assert_eq!(s.active_param, 0);
        assert!(s.receiver.is_none());

        let s = site_at("add(1, |)").unwrap();
        assert_eq!(s.active_param, 1);

        let s = site_at("add(foo(1, 2), |)").unwrap();
        assert_eq!(s.active_param, 1);
        assert_eq!(
            &"add(foo(1, 2), )"[s.callee_ident.0..s.callee_ident.1],
            "add"
        );

        let s = site_at("add(foo(1, |)").unwrap();
        assert_eq!(s.active_param, 1);
        assert_eq!(&"add(foo(1, )"[s.callee_ident.0..s.callee_ident.1], "foo");

        let s = site_at("add(\"a, (b)\", |)").unwrap();
        assert_eq!(s.active_param, 1);

        let s = site_at("add([1, 2], |)").unwrap();
        assert_eq!(s.active_param, 1);

        // String literals containing `//` or `/*` are not treated as comment gaps.
        let s = site_at("http.get(\"https://|\")").unwrap();
        assert_eq!(s.active_param, 0);
        assert_eq!(
            &"http.get(\"https://\")"[s.callee_ident.0..s.callee_ident.1],
            "get"
        );
        let s = site_at("http.get(\"https://\"|)").unwrap();
        assert_eq!(s.active_param, 0);
        let s = site_at("http.get(\"https://\", |)").unwrap();
        assert_eq!(s.active_param, 1);

        // Nested grouping, tuple, list, and struct literal arguments keep enclosing call.
        let s = site_at("f((1 + |))").unwrap();
        assert_eq!(s.active_param, 0);
        assert_eq!(&"f((1 + ))"[s.callee_ident.0..s.callee_ident.1], "f");

        let s = site_at("f(1, (2, |))").unwrap();
        assert_eq!(s.active_param, 1);
        assert_eq!(&"f(1, (2, ))"[s.callee_ident.0..s.callee_ident.1], "f");

        let s = site_at("f([1, |])").unwrap();
        assert_eq!(s.active_param, 0);
        assert_eq!(&"f([1, ])"[s.callee_ident.0..s.callee_ident.1], "f");

        let s = site_at("f(1, [2, 3, |])").unwrap();
        assert_eq!(s.active_param, 1);
        assert_eq!(&"f(1, [2, 3, ])"[s.callee_ident.0..s.callee_ident.1], "f");

        let s = site_at("f(P { x: | })").unwrap();
        assert_eq!(s.active_param, 0);
        assert_eq!(&"f(P { x:  })"[s.callee_ident.0..s.callee_ident.1], "f");

        let s = site_at("p.scale(1.0, |)").unwrap();
        assert_eq!(s.active_param, 1);
        assert_eq!(s.receiver.map(|r| &"p.scale(1.0, )"[r.0..r.1]), Some("p"));
        assert_eq!(
            &"p.scale(1.0, )"[s.callee_ident.0..s.callee_ident.1],
            "scale"
        );

        // Function declaration header and comments do not trigger signature help.
        assert!(site_at("fn add(a: int, |)").is_none());
        assert!(site_at("fn Point.scale(self, |)").is_none());
        assert!(site_at("add(1, // comment |\n)").is_none());
        assert!(site_at("add(1, /* comment | */)").is_none());

        // Inside string interpolation hole.
        let s = site_at("print(\"x={add(1, |)}\")").unwrap();
        assert_eq!(s.active_param, 1);
        assert_eq!(
            &"print(\"x={add(1, )}\")"[s.callee_ident.0..s.callee_ident.1],
            "add"
        );
    }

    #[test]
    fn parameter_parsing_respects_nested_types() {
        let params = parse_parameters("fn map[U](f: fn(int, str) -> (int, U), init: U) -> List[U]");
        let labels: Vec<&str> = params
            .iter()
            .map(|p| match &p.label {
                ParameterLabel::Simple(s) => s.as_str(),
                ParameterLabel::LabelOffsets(_) => "",
            })
            .collect();
        assert_eq!(labels, ["f: fn(int, str) -> (int, U)", "init: U"]);

        assert_eq!(
            strip_self_param("fn Point.scale(self, k: float) -> Point"),
            "fn Point.scale(k: float) -> Point"
        );
        assert_eq!(
            strip_self_param("fn Vec.len(mut self) -> int"),
            "fn Vec.len() -> int"
        );
        assert!(parse_parameters("fn origin() -> Point").is_empty());
    }

    #[test]
    fn non_std_host_type_receiver_recognized_for_external_target() {
        struct Entity {
            hp: i64,
        }
        impl colibri_runtime::HostType for Entity {
            const NAME: &'static str = "Entity";
            fn describe(d: &mut colibri_runtime::TypeBuilder<'_, Self>) {
                d.static_fn("spawn", ["hp", "name"], |hp: i64, _name: String| Entity {
                    hp,
                });
                d.method_mut("heal", ["by"], |this: &mut Entity, by: i64| this.hp += by);
            }
        }

        let mut vm = colibri_runtime::Vm::builder().build();
        vm.module("engine").register_type::<Entity>().unwrap();

        let root = crate::analysis::canon(&if cfg!(windows) {
            PathBuf::from(r"C:\__colibri_sig_test__")
        } else {
            PathBuf::from("/__colibri_sig_test__")
        });
        let cbi_path = crate::analysis::canon(&root.join("engine.cbi"));
        let doc_path = crate::analysis::canon(&root.join("main.colibri"));
        let src_with_cursor = "import engine\nfn main() {\n    let e = engine.Entity.spawn(10, |\"hero\")\n    e.heal(5)\n}\n";
        let spawn_offset = src_with_cursor.find('|').unwrap();
        let src = src_with_cursor.replace('|', "");
        let heal_offset = src.find("5)").unwrap();

        let mut buffers: HashMap<PathBuf, Arc<str>> = HashMap::new();
        buffers.insert(
            cbi_path.clone(),
            Arc::from(vm.module("engine").interface_text()),
        );
        buffers.insert(doc_path.clone(), Arc::from(src.as_str()));

        let settings = Settings {
            stack_budget: colibri_check::DEFAULT_STACK_BUDGET,
            interfaces: vec![cbi_path],
            roots: vec![root.clone()],
            roots_shown: vec![root],
            sealed: true,
        };
        let overlay = Overlay::sealed(&buffers);
        let (analysis, problems) = analyze(&doc_path, &overlay, &settings);
        assert!(problems.is_empty(), "{problems:?}");
        assert!(
            analysis.diagnostics.iter().all(|d| !d.is_error()),
            "{:?}",
            analysis.diagnostics
        );

        let file = analysis.file_of(&doc_path).unwrap();
        let res = analysis.resolved();
        let recv_start = src.find("engine.Entity").unwrap();
        let recv_end = recv_start + "engine.Entity".len();
        assert!(is_module_or_type_receiver(
            &analysis,
            res,
            file,
            &src,
            (recv_start, recv_end)
        ));

        let env = Env {
            path: &doc_path,
            analysis: &analysis,
            text: &src,
            good: None,
        };
        let spawn_help =
            signature_help(&env, &buffers, &settings, spawn_offset).expect("spawn help");
        assert_eq!(spawn_help.active_parameter, Some(1));
        assert_eq!(
            spawn_help.signatures[0].parameters.as_ref().unwrap().len(),
            2,
            "{:?}",
            spawn_help.signatures[0]
        );

        let heal_help = signature_help(&env, &buffers, &settings, heal_offset).expect("heal help");
        assert_eq!(heal_help.active_parameter, Some(0));
        let heal_params = heal_help.signatures[0].parameters.as_ref().unwrap();
        assert_eq!(heal_params.len(), 1, "{:?}", heal_help.signatures[0]);
    }

    #[test]
    fn assert_near_and_new_assert_builtins_have_fallback_signatures() {
        let root = crate::analysis::canon(&if cfg!(windows) {
            PathBuf::from(r"C:\__colibri_sig_test__")
        } else {
            PathBuf::from("/__colibri_sig_test__")
        });
        let doc_path = crate::analysis::canon(&root.join("main.colibri"));
        let src_with_cursor = "fn main() {\n    assert_near(1.0, |\n}\n";
        let offset = src_with_cursor.find('|').unwrap();
        let src = src_with_cursor.replace('|', "");

        let mut buffers: HashMap<PathBuf, Arc<str>> = HashMap::new();
        buffers.insert(doc_path.clone(), Arc::from(src.as_str()));

        let settings = Settings {
            stack_budget: colibri_check::DEFAULT_STACK_BUDGET,
            interfaces: Vec::new(),
            roots: vec![root.clone()],
            roots_shown: vec![root],
            sealed: true,
        };
        let overlay = Overlay::sealed(&buffers);
        let (analysis, _) = analyze(&doc_path, &overlay, &settings);
        let env = Env {
            path: &doc_path,
            analysis: &analysis,
            text: &src,
            good: None,
        };

        let help = signature_help(&env, &buffers, &settings, offset).expect("assert_near help");
        assert_eq!(help.active_parameter, Some(1));
        assert!(help.signatures[0].label.contains("fn assert_near("));
        assert_eq!(
            help.signatures[0].parameters.as_ref().unwrap().len(),
            4,
            "{:?}",
            help.signatures[0]
        );

        assert!(builtin_signature("assert_ne").is_some());
        assert!(builtin_signature("assert_ok").is_some());
        assert!(builtin_signature("assert_err").is_some());
        assert!(builtin_signature("assert_panics").is_some());
        assert!(builtin_signature("assert_near").is_some());
    }
}

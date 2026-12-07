//! Initialisation ordering, script order checks, and thread-task module-state reachability.

use std::collections::{HashMap, HashSet};

use colibri_syntax::ast::BindKind;
use colibri_syntax::{Diagnostic, Span};

use crate::hir::{FnId, GlobalId};

use super::{Checker, Dep, ScriptStep, TaskSite};

/// Cached reachability from a single function through function calls to globals: each value it
/// reaches with the length of the shortest chain. The chain itself is searched again when an
/// error needs it (see [`Checker::reach_path`]), so the cache holds one small entry per value
/// reached, not the whole search.
pub(super) struct FnReach {
    hits: Vec<(GlobalId, u32)>,
}

impl<'a> Checker<'a> {
    // ---- initialisation order ----

    /// Orders the module-level initialisers so each runs after the values it uses, directly or
    /// through the functions it calls (DESIGN §4.2). A cycle through a value is an error naming
    /// the chain; recursion between functions alone is fine. The values in `script` are left
    /// out: the script initialises them in source order (see [`Checker::check_script_order`]).
    pub(super) fn init_order(&mut self, script: &[GlobalId]) -> Vec<GlobalId> {
        #[derive(Clone, Copy, PartialEq, Eq)]
        enum State {
            White,
            Visiting,
            Done,
        }
        let nf = self.fns.len();
        let node_index = |d: Dep| match d {
            Dep::Fn(f) => f.0 as usize,
            Dep::Global(g) => nf + g.0 as usize,
        };
        let mut state = vec![State::White; nf + self.globals.len()];
        // Done already: they are not ordered here, and a use of one is checked elsewhere.
        for g in script {
            state[node_index(Dep::Global(*g))] = State::Done;
        }
        let mut order = Vec::new();
        let mut reported: HashSet<GlobalId> = HashSet::new();
        for start in 0..self.globals.len() {
            let start = Dep::Global(GlobalId(start as u32));
            if state[node_index(start)] != State::White {
                continue;
            }
            state[node_index(start)] = State::Visiting;
            // (node, next dependency to visit)
            let mut stack: Vec<(Dep, usize)> = vec![(start, 0)];
            while let Some(&(node, next)) = stack.last() {
                let deps = match node {
                    Dep::Fn(f) => &self.fns[f.0 as usize].deps,
                    Dep::Global(g) => &self.globals[g.0 as usize].deps,
                };
                let Some(&(dep, _)) = deps.get(next) else {
                    stack.pop();
                    state[node_index(node)] = State::Done;
                    if let Dep::Global(g) = node {
                        order.push(g);
                    }
                    continue;
                };
                if let Some(top) = stack.last_mut() {
                    top.1 += 1;
                }
                match state[node_index(dep)] {
                    State::White => {
                        state[node_index(dep)] = State::Visiting;
                        stack.push((dep, 0));
                    }
                    State::Done => {}
                    State::Visiting => {
                        let from = stack.iter().position(|&(n, _)| n == dep).unwrap_or(0);
                        let cycle: Vec<Dep> = stack[from..].iter().map(|&(n, _)| n).collect();
                        self.report_cycle(&cycle, &mut reported);
                    }
                }
            }
        }
        order
    }

    fn report_cycle(&mut self, cycle: &[Dep], reported: &mut HashSet<GlobalId>) {
        let globals: Vec<GlobalId> = cycle
            .iter()
            .filter_map(|d| match d {
                Dep::Global(g) => Some(*g),
                Dep::Fn(_) => None,
            })
            .collect();
        // A cycle of functions only is plain recursion.
        if globals.is_empty() || globals.iter().all(|g| reported.contains(g)) {
            return;
        }
        reported.extend(globals.iter().copied());
        let name = |d: &Dep| match d {
            Dep::Fn(f) => format!("`{}()`", self.fns[f.0 as usize].name),
            Dep::Global(g) => format!("`{}`", self.globals[g.0 as usize].name),
        };
        let mut chain: Vec<String> = cycle.iter().map(name).collect();
        chain.push(name(&cycle[0]));
        let first = self.globals[globals[0].0 as usize].name_span;
        let mut diag = Diagnostic::error(
            format!("initialisation cycle: {}", chain.join(" -> ")),
            first,
        )
        .with_hint("module-level values are initialised in dependency order, so they cannot depend on each other in a loop; compute one of them inside a function instead");
        for g in &globals[1..] {
            let info = &self.globals[g.0 as usize];
            diag = diag.with_label(
                info.name_span,
                format!("`{}` is part of the cycle", info.name),
            );
        }
        self.report(diag);
    }

    /// In a script, every value is initialised when execution reaches its line, so a step must
    /// not use (directly or through the functions it refers to) a script value declared at or
    /// after it, and a value initialised before the script must not use any (DESIGN §4.2).
    pub(super) fn check_script_order(&mut self, reach_cache: &mut HashMap<FnId, FnReach>) {
        let mut position: HashMap<GlobalId, usize> = HashMap::new();
        for (i, step) in self.script.iter().enumerate() {
            if let ScriptStep::Global(g) = step {
                position.insert(*g, i);
            }
        }
        if position.is_empty() {
            return;
        }
        let mut reported: HashSet<GlobalId> = HashSet::new();
        let script_deps = std::mem::take(&mut self.script_deps);
        for (i, deps) in script_deps.iter().enumerate() {
            for &(dep, span) in deps {
                let later = |g: GlobalId| position.get(&g).is_some_and(|&j| j >= i);
                let Some(path) = self.reach_global_cached(reach_cache, dep, span, &later) else {
                    continue;
                };
                let g = path.last().map(|&(d, _)| d);
                let Some(Dep::Global(g)) = g else { continue };
                if reported.insert(g) {
                    let own = position.get(&g) == Some(&i);
                    self.report_early_use(&path, None, own);
                }
            }
        }
        self.script_deps = script_deps;
        for g in 0..self.globals.len() as u32 {
            let g = GlobalId(g);
            if position.contains_key(&g) {
                continue;
            }
            let deps = self.globals[g.0 as usize].deps.clone();
            for (dep, span) in deps {
                let in_script = |g: GlobalId| position.contains_key(&g);
                if let Some(path) = self.reach_global_cached(reach_cache, dep, span, &in_script) {
                    self.report_early_use(&path, Some(g), false);
                    break;
                }
            }
        }
    }

    /// The module-state rule (DESIGN §4.2): module-level values belong to the main thread, and a
    /// worker does not run their initialisers, so a `task.run` whose function (or closure, or the
    /// functions they call) uses a value that is not a `const` is an error that shows the chain.
    ///
    /// Followed: the functions, methods and operator impls that a body names or calls, directly
    /// or through other bodies, and what a closure written in the call uses. Not followed: a call
    /// through a function value, an interface value or a type parameter (the checker does not know
    /// the callee); the worker's own read of the value panics at run time instead.
    pub(super) fn check_task_state(&mut self, reach_cache: &mut HashMap<FnId, FnReach>) {
        let sites = std::mem::take(&mut self.task_sites);
        for site in &sites {
            let mut best: HashMap<GlobalId, (u32, usize, bool)> = HashMap::new();
            for (dep_idx, &(dep, _)) in site.deps.iter().enumerate() {
                match dep {
                    Dep::Global(g) => {
                        if self.globals[g.0 as usize].kind != BindKind::Const {
                            best.entry(g).or_insert((0, dep_idx, false));
                        }
                    }
                    Dep::Fn(f) => {
                        let reach = reach_cache
                            .entry(f)
                            .or_insert_with(|| self.build_fn_reach(f));
                        for &(g, depth) in &reach.hits {
                            if self.globals[g.0 as usize].kind != BindKind::Const {
                                best.entry(g)
                                    .and_modify(|cur| {
                                        if (depth, dep_idx, true) < *cur {
                                            *cur = (depth, dep_idx, true);
                                        }
                                    })
                                    .or_insert((depth, dep_idx, true));
                            }
                        }
                    }
                }
            }
            if best.is_empty() {
                continue;
            }
            let mut ordered: Vec<_> = best.into_iter().collect();
            ordered.sort_by_key(|&(g, key)| (key, g.0));
            for (g, (_, dep_idx, through_fn)) in ordered {
                let (dep, span) = site.deps[dep_idx];
                let path = if let (Dep::Fn(f), true) = (dep, through_fn) {
                    self.reach_path(f, g, span)
                } else {
                    vec![(dep, span)]
                };
                self.report_main_thread_use(site, &path);
            }
        }
    }

    /// Reports that a thread task reaches a value of the main thread; `path` leads from what the
    /// task refers to (each item with the span where the one before it uses it) to the value.
    fn report_main_thread_use(&mut self, site: &TaskSite, path: &[(Dep, Span)]) {
        let Some(&(Dep::Global(g), last_use)) = path.last() else {
            return;
        };
        let info = &self.globals[g.0 as usize];
        let (name, decl) = (info.name.clone(), info.name_span);
        let mut chain: Vec<String> = Vec::new();
        if site.closure {
            chain.push("closure".to_string());
        }
        for &(d, _) in path {
            chain.push(match d {
                Dep::Fn(f) => self.fns[f.0 as usize].name.clone(),
                Dep::Global(g) => self.globals[g.0 as usize].name.clone(),
            });
        }
        let (verb, past) = if self.global_writes.contains(&last_use) {
            ("writes", "written")
        } else {
            ("reads", "read")
        };
        let in_script = self
            .script
            .iter()
            .any(|s| matches!(s, ScriptStep::Global(x) if *x == g));
        let hint = if verb == "writes" {
            format!(
                "a thread task cannot change the main thread's values: `{name}` stays as it is. Return what the task computed (`t.join()`) or send it on a `Channel`, and let the main thread store it"
            )
        } else if in_script {
            format!(
                "`{name}` is a value of the script, so it belongs to the main thread even when the task seems to capture it; copy it into a local inside a block or a function first (`{{ let mine = {name}.clone(); task.run(fn() => mine.len()) }}`), or make it a `const`"
            )
        } else {
            format!(
                "a thread task has its own copy of the program and no module-level state except `const`s; make `{name}` a `const`, or pass what the task needs through a captured variable, a `Channel` or a `Shared`"
            )
        };
        let diag = Diagnostic::error(
            format!(
                "`{}` {verb} `{name}`, which belongs to the main thread",
                chain.join(" -> ")
            ),
            site.span,
        )
        .with_label(decl, format!("`{name}` is declared here"))
        .with_label(last_use, format!("`{name}` is {past} here"))
        .with_hint(hint);
        self.report(diag);
    }

    /// The search from `start` through the functions it calls: the whole queue (node, how it was
    /// reached: the span of the use and the index of the node before it, the length of the chain).
    fn search_reach(&self, start: FnId) -> Vec<(Dep, Span, Option<usize>, u32)> {
        let mut visited: HashSet<Dep> = HashSet::new();
        let start_dep = Dep::Fn(start);
        visited.insert(start_dep);
        let mut queue: Vec<(Dep, Span, Option<usize>, u32)> =
            vec![(start_dep, Span::new(self.file.span.file, 0, 0), None, 0)];
        let mut head = 0;
        while head < queue.len() {
            let (node, _, _, depth) = queue[head];
            if let Dep::Fn(f) = node {
                for &(next, use_span) in &self.fns[f.0 as usize].deps {
                    if visited.insert(next) {
                        queue.push((next, use_span, Some(head), depth + 1));
                    }
                }
            }
            head += 1;
        }
        queue
    }

    fn build_fn_reach(&self, start: FnId) -> FnReach {
        let hits = self
            .search_reach(start)
            .into_iter()
            .filter_map(|(node, _, _, depth)| match node {
                Dep::Global(g) => Some((g, depth)),
                Dep::Fn(_) => None,
            })
            .collect();
        FnReach { hits }
    }

    /// The shortest chain from `start` (used at `root_span`) to the value `target` it reaches:
    /// each item with the span where the one before it uses it.
    fn reach_path(&self, start: FnId, target: GlobalId, root_span: Span) -> Vec<(Dep, Span)> {
        let queue = self.search_reach(start);
        let idx = queue
            .iter()
            .position(|&(node, ..)| node == Dep::Global(target))
            .expect("a reached value is in the search");
        let mut path = Vec::new();
        let mut at = Some(idx);
        while let Some(k) = at {
            let s = if k == 0 { root_span } else { queue[k].1 };
            path.push((queue[k].0, s));
            at = queue[k].2;
        }
        path.reverse();
        path
    }

    /// The shortest path from `start` (used at `span`) through functions to a value for which
    /// `wanted` holds: each item with the span where the one before it uses it. Reading a value
    /// does not run its initialiser, so the search does not go through values.
    fn reach_global_cached(
        &self,
        cache: &mut HashMap<FnId, FnReach>,
        start: Dep,
        span: Span,
        wanted: &dyn Fn(GlobalId) -> bool,
    ) -> Option<Vec<(Dep, Span)>> {
        match start {
            Dep::Global(g) => wanted(g).then(|| vec![(start, span)]),
            Dep::Fn(f) => {
                let reach = cache.entry(f).or_insert_with(|| self.build_fn_reach(f));
                let &(g, _) = reach.hits.iter().find(|&&(g, _)| wanted(g))?;
                Some(self.reach_path(f, g, span))
            }
        }
    }

    /// Reports a use of a script value before its line runs. `path` leads from what the step
    /// (or the initialiser of `early`, a value initialised before the script) uses to the
    /// value; `own` means the step is the value's own line.
    fn report_early_use(&mut self, path: &[(Dep, Span)], early: Option<GlobalId>, own: bool) {
        let Some(&(Dep::Global(g), _)) = path.last() else {
            return;
        };
        let use_span = path[0].1;
        let info = &self.globals[g.0 as usize];
        let (name, decl) = (info.name.clone(), info.name_span);
        let through: Vec<String> = path[..path.len() - 1]
            .iter()
            .map(|&(d, _)| match d {
                Dep::Fn(f) => format!("`{}()`", self.fns[f.0 as usize].name),
                Dep::Global(g) => format!("`{}`", self.globals[g.0 as usize].name),
            })
            .collect();
        let via = if through.is_empty() {
            String::new()
        } else {
            format!(" (through {})", through.join(" -> "))
        };
        let mut diag = match early {
            None if own => Diagnostic::error(
                format!("`{name}` is used in its own initialiser{via}"),
                use_span,
            )
            .with_label(decl, format!("`{name}` is initialised here"))
            .with_hint(format!(
                "`{name}` has no value until its initialiser finishes; compute it without reading `{name}`"
            )),
            None => Diagnostic::error(
                format!("`{name}` is used before it is initialised{via}"),
                use_span,
            )
            .with_label(decl, format!("`{name}` is initialised here, further down"))
            .with_hint(format!(
                "a script runs top to bottom; move `{name}` above its first use, or move this code into a function that is called after it"
            )),
            Some(e) => {
                let early_name = self.globals[e.0 as usize].name.clone();
                Diagnostic::error(
                    format!(
                        "`{early_name}` is initialised before the script runs, so it cannot use `{name}`{via}"
                    ),
                    use_span,
                )
                .with_label(decl, format!("`{name}` is initialised by the script, here"))
                .with_hint(
                    "imported modules' values and `const`s are initialised before the script's first line; compute this inside a function instead",
                )
            }
        };
        if path.len() > 1 {
            let &(_, last_use) = path.last().unwrap_or(&path[0]);
            diag = diag.with_label(last_use, format!("`{name}` is used here"));
        }
        self.report(diag);
    }
}

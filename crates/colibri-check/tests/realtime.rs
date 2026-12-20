//! The `@realtime` pass (real-time design §6): the attribute, the allow-list, the impl-site rule,
//! module state, host functions, the milestones, and the object graph. One test for each rule;
//! `tests/realtime/alloc_rows.toml` (run by the `realtime_rows` test of the CLI) checks the pass
//! against the 6.2 table row by row.

use colibri_check::host::{body_hash, header_line};
use colibri_check::realtime::{COMPILED_SINCE, Form, Kind, Since};
use colibri_check::{CheckOptions, HostEnv, ModuleInput, package};
use colibri_syntax::{FileId, Severity, parse_file};

struct Found {
    errors: Vec<(String, Option<String>)>,
    kinds: Vec<Kind>,
    forms: Vec<Form>,
    has_report: bool,
    program: bool,
    /// The `calls` and the `host_calls` of every function in the report.
    calls: Vec<String>,
    host_calls: Vec<String>,
}

fn check_with(src: &str, env: &HostEnv, since: Option<Since>) -> Found {
    let (ast, parse) = parse_file(FileId(0), src);
    assert!(parse.is_empty(), "{parse:?}");
    let meta = package::ModuleMeta {
        name: String::new(),
        package: 0,
        entry: true,
        script: false,
        dependency: false,
        ffi: true,
        std: false,
        imports: std::collections::HashMap::new(),
        excluded: Vec::new(),
        std_modules: Vec::new(),
    };
    let packages = [package::PackageNode {
        name: String::new(),
    }];
    let inputs = [ModuleInput {
        file: &ast,
        meta: &meta,
    }];
    let checked = colibri_check::check_modules_with(
        &inputs,
        &packages,
        env,
        1 << 20,
        CheckOptions {
            realtime_since: since,
            ..CheckOptions::default()
        },
    );
    let errors = checked
        .diagnostics
        .iter()
        .filter(|d| d.severity == Severity::Error)
        .map(|d| (d.message.clone(), d.hint.clone()))
        .collect();
    let (kinds, forms) = match &checked.realtime {
        Some(r) => (
            r.refusals().map(|x| x.kind).collect(),
            r.forms().into_iter().collect(),
        ),
        None => (Vec::new(), Vec::new()),
    };
    let calls_of = |pick: fn(&colibri_check::realtime::FnReport) -> &Vec<String>| -> Vec<String> {
        checked
            .realtime
            .iter()
            .flat_map(|r| r.fns.iter().flat_map(|f| pick(f).clone()))
            .collect()
    };
    let (calls, host_calls) = (calls_of(|f| &f.calls), calls_of(|f| &f.host_calls));
    Found {
        errors,
        calls,
        host_calls,
        kinds,
        forms,
        has_report: checked.realtime.is_some(),
        program: checked.program.is_some(),
    }
}

fn check(src: &str) -> Found {
    check_with(src, &HostEnv::new(), None)
}

/// The program is accepted.
#[track_caller]
fn accepted(src: &str) -> Found {
    let f = check(src);
    assert!(f.errors.is_empty(), "{:?}", f.errors);
    assert!(f.program, "no program");
    f
}

/// The program is refused, and the pass reports exactly these kinds (in any order, each once).
#[track_caller]
fn refused(src: &str, kinds: &[Kind]) -> Found {
    let f = check(src);
    let mut got = f.kinds.clone();
    got.sort();
    got.dedup();
    let mut want = kinds.to_vec();
    want.sort();
    assert_eq!(got, want, "{:?}", f.errors);
    assert!(!f.program, "the program must not be built");
    f
}

fn message(src: &str) -> String {
    check(src)
        .errors
        .into_iter()
        .map(|(m, h)| format!("{m} [{}]", h.unwrap_or_default()))
        .collect::<Vec<_>>()
        .join("\n")
}

// ---- the attribute ----

#[test]
fn a_program_without_realtime_is_not_walked() {
    // Everything here is refused in `@realtime` code, and none of it is marked.
    let f = accepted("fn f() { print(\"x\" + \"y\") }\nfn main() { f() }\n");
    assert!(
        !f.has_report,
        "the pass must not run for a program that has no `@realtime`"
    );
}

#[test]
fn the_attribute_goes_on_functions_methods_and_interface_methods() {
    let f = accepted(
        "interface Tick {\n    @realtime\n    fn tick(self, x: float) -> float\n}\n\
         class Gain { g: float = 0.5 }\n\
         impl Tick for Gain {\n    @realtime\n    fn tick(self, x: float) -> float => x * self.g\n}\n\
         impl Gain {\n    @realtime\n    fn scaled(self, x: float) -> float => x * self.g\n}\n\
         @realtime\nfn twice(x: float) -> float => x * 2.0\n\
         fn main() {}\n",
    );
    assert!(f.has_report);
}

#[test]
fn the_attribute_is_refused_where_it_means_nothing() {
    for (src, what) in [
        ("@realtime\nstruct P { x: float }\nfn main() {}\n", "a type"),
        (
            "class A { x: int }\n@realtime\nimpl A { fn f(self) {} }\nfn main() {}\n",
            "an `impl` block",
        ),
        (
            "@realtime\nlet x = 1\nfn main() {}\n",
            "a module-level value",
        ),
        (
            "@realtime\ninterface I { fn f(self) }\nfn main() {}\n",
            "an interface",
        ),
    ] {
        let m = message(src);
        assert!(
            m.contains(&format!("`@realtime` does not apply to {what}")),
            "{m}"
        );
    }
    let m = message("@realtime(fast)\nfn f() {}\nfn main() {}\n");
    assert!(m.contains("`@realtime` takes no arguments"), "{m}");
    let m = message("@realtime\n@realtime\nfn f() {}\nfn main() {}\n");
    assert!(m.contains("a function has one `@realtime`"), "{m}");
    // The unknown-attribute list names it.
    let m = message("@fast\nfn f() {}\nfn main() {}\n");
    assert!(m.contains("`@realtime` on a function"), "{m}");
}

// ---- the allow-list ----

#[test]
fn the_allowed_forms_of_a_gain_are_accepted() {
    let f = accepted(
        "class Gain { g: float = 0.5, n: int = 0, mem: Buffer[float] }\n\
         impl Gain {\n\
         @realtime\n\
         fn run(self, input: Slice[float], out: SliceMut[float]) {\n\
             for i in 0..input.len() {\n\
                 out[i] = input[i] * self.g\n\
                 self.n += 1\n\
             }\n\
             self.mem.fill(0.0)\n\
         }\n\
         }\nfn main() {}\n",
    );
    for form in [
        Form::ForRange,
        Form::Buffers,
        Form::ClassFields,
        Form::Scalars,
    ] {
        assert!(f.forms.contains(&form), "{form:?} in {:?}", f.forms);
    }
}

#[test]
fn a_refusal_names_the_construct_the_function_and_the_alternative() {
    let (m, hint) = {
        let f = check("@realtime\nfn f(x: str) -> str => x + x\nfn main() {}\n");
        assert!(!f.errors.is_empty());
        f.errors
            .into_iter()
            .find(|(m, _)| m.contains("concatenation"))
            .expect("a message about the concatenation")
    };
    assert!(m.contains("`@realtime` function `f`"), "{m}");
    assert!(hint.unwrap().contains("main thread"));
}

#[test]
fn allocating_forms_are_refused() {
    refused(
        "@realtime\nfn f() -> int {\n    let xs = [1, 2]\n    return xs[0]\n}\nfn main() {}\n",
        &[Kind::ListLiteral],
    );
    refused(
        "class A { x: int = 0 }\n@realtime\nfn f() -> int {\n    let a = A {}\n    return a.x\n}\nfn main() {}\n",
        &[Kind::ObjectNew],
    );
    refused(
        "@realtime\nfn f() -> int {\n    let t = (1, 2)\n    return 0\n}\nfn main() {}\n",
        &[Kind::Tuple],
    );
    refused(
        "@realtime\nfn f(x: int) -> int {\n    let g = fn(y: int) => y + x\n    return 0\n}\nfn main() {}\n",
        // The local has a function type too.
        &[Kind::Closure, Kind::FnValue],
    );
}

#[test]
fn not_listed_means_refused() {
    // `assert_eq` and `compare` are in the 6.2 table's refused list; so is a `char`.
    refused(
        "@realtime\nfn f(a: int) {\n    assert_eq(a, 1)\n}\nfn main() {}\n",
        &[Kind::Unlisted],
    );
    refused(
        "@realtime\nfn f(a: int) -> int => compare(a, 1)\nfn main() {}\n",
        &[Kind::Unlisted],
    );
    refused(
        "@realtime\nfn f() -> int {\n    let c = 'a'\n    return 0\n}\nfn main() {}\n",
        &[Kind::Unlisted],
    );
    // `checked_*` returns a boxed option when it succeeds.
    refused(
        "@realtime\nfn f(a: int) -> int {\n    match a.checked_add(1) {\n        some(v) => { return v }\n        none => { return 0 }\n    }\n}\nfn main() {}\n",
        &[Kind::Checked, Kind::EnumValue],
    );
}

#[test]
fn panic_and_assert_take_a_literal_message() {
    accepted(
        "@realtime\nfn f(a: int) {\n    assert(a > 0, \"positive\")\n    if a > 9 { panic(\"big\") }\n}\nfn main() {}\n",
    );
    refused(
        "@realtime\nfn f(a: int, m: str) {\n    panic(m)\n}\nfn main() {}\n",
        // (`m: str` is a string parameter: a value since M3, only not a literal message.)
        &[Kind::Message],
    );
}

#[test]
fn struct_values_and_struct_writes_are_refused() {
    refused(
        "struct St { x: float }\nclass H { st: St }\n@realtime\nfn f(h: H) -> float => h.st.x\nfn main() {}\n",
        &[Kind::StructValue],
    );
    refused(
        "struct St { x: float }\nimpl St { fn bump(mut self) { self.x += 1.0 } }\nclass H { st: St }\n@realtime\nfn f(h: H) {\n    h.st.bump()\n}\nfn main() {}\n",
        &[Kind::StructWrite, Kind::CallUnmarked],
    );
}

#[test]
fn writes_of_references_and_container_writes_are_refused() {
    refused(
        "class N { v: int = 0 }\nclass H { child: N }\n@realtime\nfn f(h: H, n: N) {\n    h.child = n\n}\nfn main() {}\n",
        &[Kind::RefWrite],
    );
    accepted(
        "class H { v: float = 0.0, xs: List[float] }\n@realtime\nfn f(h: H) {\n    h.v = 1.0\n    h.xs[0] = 2.0\n}\nfn main() {}\n",
    );
}

#[test]
fn loops_over_collections_that_allocate_are_refused() {
    refused(
        "@realtime\nfn f(xs: List[float]) {\n    for mut x in xs { x += 1.0 }\n}\nfn main() {}\n",
        &[Kind::ForMut],
    );
    refused(
        "@realtime\nfn f(m: Map[int, int]) {\n    for (k, v) in m { }\n}\nfn main() {}\n",
        &[Kind::Collection, Kind::Pattern],
    );
}

#[test]
fn enum_values_are_refused_except_none_and_some_of_an_object() {
    // A unit variant allocates (it is boxed), and an enum value is not in the layout contract.
    refused(
        "enum Mode { A, B }\n@realtime\nfn f() -> int {\n    let m = Mode.A\n    return 0\n}\nfn main() {}\n",
        &[Kind::EnumValue],
    );
    refused(
        "enum Wave { Sine(f: float), Off }\n@realtime\nfn f() -> float {\n    let w = Wave.Sine(1.0)\n    return 0.0\n}\nfn main() {}\n",
        &[Kind::EnumValue],
    );
    // `some` of a scalar boxes its payload; `none` and `some(object)` of a class do not (from M2).
    refused(
        "@realtime\nfn f() -> int {\n    let o: Option[int] = some(3)\n    return 0\n}\nfn main() {}\n",
        &[Kind::EnumValue],
    );
    let src = "class G { g: float = 0.5 }\n@realtime\nfn f(g: G, yes: bool) -> float {\n    let o: Option[G] = if yes { some(g) } else { none }\n    match o {\n        some(x) => { return x.g }\n        none => { return 0.0 }\n    }\n}\nfn main() {}\n";
    let f = check_with(src, &HostEnv::new(), Some(Since::M2));
    assert!(f.errors.is_empty(), "{:?}", f.errors);
    assert!(f.forms.contains(&Form::OptionObject));
    // Matching `some` of a scalar is as refused as building one.
    refused(
        "@realtime\nfn f(o: Option[int]) -> int {\n    match o {\n        some(x) => { return x }\n        none => { return 0 }\n    }\n}\nfn main() {}\n",
        &[Kind::EnumValue],
    );
}

#[test]
fn only_an_object_of_a_class_is_some_without_a_box() {
    // `some(x)` is unboxed (`SomeObj`) only for a class object of Colibri code; a buffer, a view
    // or a host object is boxed, which allocates, and is not in the layout contract.
    for src in [
        "@realtime\nfn f(b: Buffer[float]) -> int {\n    let o = some(b)\n    return 0\n}\nfn main() {}\n",
        "class H { b: Buffer[float]? = none }\n@realtime\nfn f(h: H) -> int {\n    if let some(b) = h.b { return b.len() }\n    return 0\n}\nfn main() {}\n",
    ] {
        assert_eq!(kinds_at(src, Since::M3), vec![Kind::EnumValue], "{src}");
    }
    let env = host("@host class Io {}\nfn open() -> Io\n");
    let f = check_with(
        "@realtime\nfn f(io: Io) -> int {\n    let o = some(io)\n    return 0\n}\nfn main() {}\n",
        &env,
        Some(Since::M3),
    );
    assert!(f.kinds.contains(&Kind::EnumValue), "{:?}", f.errors);
}

#[test]
fn what_blocks_or_holds_a_reference_is_refused() {
    refused(
        "@realtime\nfn f() {\n    let c = Channel[int]()\n}\nfn main() {}\n",
        &[Kind::Blocking, Kind::Generic],
    );
    refused(
        "class N {\n    v: int = 0\n    up: weak N\n}\n@realtime\nfn f(n: N) -> int {\n    if let some(p) = n.up {\n        return p.v\n    }\n    return 0\n}\nfn main() {}\n",
        // (An `Option` of a class is lowered since M2: only the weak field is refused.)
        &[Kind::Weak],
    );
    refused(
        "@realtime\nfn f() -> int {\n    let r = 0..3\n    return 0\n}\nfn main() {}\n",
        &[Kind::RangeValue],
    );
    refused(
        "@realtime\nfn f() -> int {\n    let m = {1: 2}\n    return 0\n}\nfn main() {}\n",
        &[Kind::MapLiteral, Kind::Collection],
    );
}

#[test]
fn growing_cloning_and_allocating_calls_are_refused() {
    refused(
        "@realtime\nfn f(xs: List[float]) {\n    xs.push(1.0)\n}\nfn main() {}\n",
        &[Kind::Collection],
    );
    refused(
        "@realtime\nfn f() -> int {\n    let xs = List[float](capacity: 8)\n    return 0\n}\nfn main() {}\n",
        &[Kind::Collection],
    );
    refused(
        "let pool = List[float](capacity: 8)\n@realtime\nfn f() {\n    pool.push(1.0)\n}\nfn main() {}\n",
        &[Kind::ModuleState, Kind::Collection],
    );
    refused(
        "@realtime\nfn f(xs: List[float]) -> int {\n    let ys = xs.clone()\n    return 0\n}\nfn main() {}\n",
        &[Kind::Clone],
    );
    refused(
        "@realtime\nfn f() -> int {\n    let b = Buffer[float](8)\n    return 0\n}\nfn main() {}\n",
        &[Kind::BufferNew],
    );
    refused(
        "@realtime\nfn f(x: float) {\n    print(x)\n}\nfn main() {}\n",
        &[Kind::StringBuilding],
    );
}

/// `Atomic[T]` and `ParamValues` (design 8.4): every method is a plain instruction, the handle
/// may sit in a field of the processor's graph, and making one allocates.
#[test]
fn atomic_and_param_values_methods_are_accepted_and_construction_is_refused() {
    let f = accepted(
        "class Hold { a: Atomic[int], p: ParamValues, g: Atomic[float], b: Atomic[bool] }\n\
         @realtime\nfn f(h: Hold, a: Atomic[int], x: Atomic[float], b: Atomic[bool], p: ParamValues) -> float {\n\
         \x20   a.store(1)\n    let n = a.fetch_add(2) + a.swap(3) + a.load() + h.a.load()\n\
         \x20   let done = b.compare_exchange(false, true) && a.compare_exchange(3, 4)\n\
         \x20   b.store(done)\n    x.store(0.5)\n    p.set(0, x.swap(1.5))\n\
         \x20   return p.get(0) + x.load() + float(p.len() + n)\n}\nfn main() {}\n",
    );
    assert!(f.forms.contains(&Form::Sync), "{:?}", f.forms);
    refused(
        "@realtime\nfn f() -> int {\n    let a = Atomic[int](0)\n    return a.load()\n}\nfn main() {}\n",
        &[Kind::SyncNew],
    );
    refused(
        "@realtime\nfn f() -> int {\n    let p = ParamValues(4)\n    return p.len()\n}\nfn main() {}\n",
        &[Kind::SyncNew],
    );
    // Not held by a `const`: the const table copies, and a copy would not be shared.
    refused(
        "const K = Atomic[int](0)\n@realtime\nfn f() -> int => K.load()\nfn main() {}\n",
        &[Kind::ModuleState],
    );
}

/// `BufferSlot[T]` (design 8.4): the audio side's reads, `current` and `swapped`, are plain
/// instructions on a handle in a parameter or a field; `publish` and `collect` are the main
/// thread's and `latch` the host's (before the block: inside it, it would give back the buffer
/// that a slice from `current()` still reads), and making one allocates.
#[test]
fn the_reads_of_a_buffer_slot_are_accepted_and_the_swap_is_refused() {
    let f = accepted(
        "class Hold { s: BufferSlot[float] }\n\
         @realtime\nfn f(h: Hold, s: BufferSlot[int], x: Slice[float]) -> float {\n\
         \x20   let k = s.current()\n    let b = s.swapped()\n\
         \x20   let w = h.s.current()\n\
         \x20   if b && k.len() > 0 { return w[0] + float(k[0]) + x[0] }\n    return 0.0\n}\nfn main() {}\n",
    );
    assert!(f.forms.contains(&Form::BufferSlot), "{:?}", f.forms);
    refused(
        "@realtime\nfn f(s: BufferSlot[float], b: Buffer[float]) {\n    s.publish(b)\n}\nfn main() {}\n",
        &[Kind::SlotSwap],
    );
    refused(
        "@realtime\nfn f(s: BufferSlot[float]) -> int => s.collect()\nfn main() {}\n",
        &[Kind::SlotSwap],
    );
    // The latch that would free the slice `v` reads: refused wherever it is.
    refused(
        "@realtime\nfn f(s: BufferSlot[float]) -> float {\n    let v = s.current()\n    s.latch()\n    return v[0]\n}\nfn main() {}\n",
        &[Kind::SlotSwap],
    );
    refused(
        "class Hold { s: BufferSlot[float] }\n@realtime\nfn f(h: Hold) -> bool => h.s.latch()\nfn main() {}\n",
        &[Kind::SlotSwap],
    );
    refused(
        "@realtime\nfn f() -> bool {\n    let s = BufferSlot[float]()\n    return s.swapped()\n}\nfn main() {}\n",
        &[Kind::SyncNew],
    );
    // Not held by a `const`: the const table copies, and a copy would not be shared.
    refused(
        "const K = BufferSlot[int]()\n@realtime\nfn f() -> bool => K.swapped()\nfn main() {}\n",
        &[Kind::ModuleState],
    );
}

#[test]
fn the_sync_form_is_a_first_compiler_form() {
    let src = "@realtime\nfn f(a: Atomic[int]) -> int => a.load()\nfn main() {}\n";
    assert!(
        check_with(src, &HostEnv::new(), Some(Since::M1))
            .errors
            .is_empty()
    );
}

// ---- calls ----

#[test]
fn a_realtime_function_may_call_only_realtime_functions() {
    accepted(
        "@realtime\nfn a(x: float) -> float => x\n@realtime\nfn b(x: float) -> float => a(x)\nfn main() {}\n",
    );
    let m = message(
        "fn a(x: float) -> float => x\n@realtime\nfn b(x: float) -> float => a(x)\nfn main() {}\n",
    );
    assert!(m.contains("a call of `a`, which is not `@realtime`"), "{m}");
    assert!(m.contains("mark `a` `@realtime`"), "{m}");
    // The other direction is always allowed.
    accepted(
        "@realtime\nfn a(x: float) -> float => x\nfn b(x: float) -> float => a(x)\nfn main() {}\n",
    );
}

#[test]
fn recursion_is_refused_direct_and_mutual() {
    let m = message(
        "@realtime\nfn f(n: int) -> int => if n > 0 { f(n - 1) } else { 0 }\nfn main() {}\n",
    );
    assert!(m.contains("`f` calls itself"), "{m}");
    refused(
        "@realtime\nfn f(n: int) -> int => if n > 0 { g(n - 1) } else { 0 }\n@realtime\nfn g(n: int) -> int => f(n)\nfn main() {}\n",
        &[Kind::Recursion],
    );
}

/// Kinds of the program at `since`, sorted and without repeats.
fn kinds_at(src: &str, since: Since) -> Vec<Kind> {
    let mut k = check_with(src, &HostEnv::new(), Some(since)).kinds;
    k.sort();
    k.dedup();
    k
}

#[test]
fn recursion_through_an_interface_method_is_refused() {
    // A call of an interface method can run every implementation of it: `A.tick` calls
    // `Tick.tick`, and an `A` can be behind the field, so the call graph has a cycle (design
    // 7.4.8: the compiler bounds the stack over an acyclic call graph).
    let src = "interface Tick {\n    @realtime\n    fn tick(self, x: float) -> float\n}\n\
               class A { t: Tick }\nclass B { g: float = 0.0 }\n\
               impl Tick for A {\n    @realtime\n    fn tick(self, x: float) -> float => self.t.tick(x)\n}\n\
               impl Tick for B {\n    @realtime\n    fn tick(self, x: float) -> float => x\n}\nfn main() {}\n";
    assert_eq!(kinds_at(src, Since::M2), vec![Kind::Recursion]);
    let m = message(src);
    assert!(
        m.contains("`A.tick` calls `Tick.tick`, which can run `A.tick` again"),
        "{m}"
    );
    // Without the cycle (only `B` implements what `A` calls), the dispatch is fine.
    let ok = "interface Tick {\n    @realtime\n    fn tick(self, x: float) -> float\n}\n\
              interface Leaf {\n    @realtime\n    fn leaf(self, x: float) -> float\n}\n\
              class A { t: Leaf }\nclass B { g: float = 0.0 }\n\
              impl Tick for A {\n    @realtime\n    fn tick(self, x: float) -> float => self.t.leaf(x)\n}\n\
              impl Leaf for B {\n    @realtime\n    fn leaf(self, x: float) -> float => x\n}\nfn main() {}\n";
    assert_eq!(kinds_at(ok, Since::M2), vec![]);
}

#[test]
fn generics_are_refused() {
    refused(
        "@realtime\nfn id[T](x: T) -> T => x\nfn main() {}\n",
        &[Kind::Generic],
    );
    refused(
        "interface Tick { fn tick(self, x: float) -> float }\n\
         @realtime\nfn through[T: Tick](t: T, x: float) -> float => t.tick(x)\nfn main() {}\n",
        &[Kind::Generic],
    );
    refused(
        "@realtime\nfn id[T](x: T) -> T => x\n@realtime\nfn f() -> int => id(3)\nfn main() {}\n",
        &[Kind::Generic],
    );
    refused(
        "class Box[T] { v: T }\n@realtime\nfn f(b: Box[int]) -> int => b.v\nfn main() {}\n",
        &[Kind::Generic],
    );
    // A generic function whose body never names its type parameter is refused all the same.
    refused(
        "@realtime\nfn k[T](n: int) -> int => n + 1\nfn main() {}\n",
        &[Kind::Generic],
    );
}

#[test]
fn making_an_interface_value_is_refused() {
    refused(
        "interface Tick {\n    @realtime\n    fn tick(self, x: float) -> float\n}\n\
         class Gain { g: float = 0.5 }\n\
         impl Tick for Gain {\n    @realtime\n    fn tick(self, x: float) -> float => x * self.g\n}\n\
         @realtime\nfn f(g: Gain) -> float {\n    let t: Tick = g\n    return 0.0\n}\nfn main() {}\n",
        &[Kind::CoerceDyn],
    );
}

#[test]
fn function_values_and_closure_calls_are_refused() {
    refused(
        "fn twice(x: float) -> float => x * 2.0\n@realtime\nfn f(x: float) -> float {\n    let g = twice\n    return g(x)\n}\nfn main() {}\n",
        &[Kind::FnValue],
    );
}

#[test]
fn an_interface_method_call_needs_a_realtime_interface_method() {
    // Marked: allowed (the compiler dispatches it on the receiver's class, so it is admitted at
    // the default milestone).
    let src = "interface Tick {\n    @realtime\n    fn tick(self, x: float) -> float\n}\n\
               class Gain { g: float = 0.5 }\n\
               impl Tick for Gain {\n    @realtime\n    fn tick(self, x: float) -> float => x * self.g\n}\n\
               @realtime\nfn f(t: Tick) -> float => t.tick(1.0)\nfn main() {}\n";
    let f = check(src);
    assert!(f.errors.is_empty(), "{:?}", f.errors);
    assert!(f.forms.contains(&Form::Dyn));
    // Not marked on the interface: an unknown callee.
    refused(
        "interface Tick { fn tick(self, x: float) -> float }\n\
         class Gain { g: float = 0.5 }\n\
         impl Tick for Gain { fn tick(self, x: float) -> float => x * self.g }\n\
         @realtime\nfn f(t: Tick) -> float => t.tick(1.0)\nfn main() {}\n",
        &[Kind::CallUnmarked],
    );
}

// ---- the impl-site rule ----

const TICK: &str = "interface Tick {\n    @realtime\n    fn tick(self, x: float) -> float\n}\n";

#[test]
fn an_impl_of_a_realtime_method_must_be_realtime() {
    let m = message(&format!(
        "{TICK}class Gain {{ g: float = 0.5 }}\nimpl Tick for Gain {{ fn tick(self, x: float) -> float => x * self.g }}\nfn main() {{}}\n"
    ));
    assert!(
        m.contains("`Gain.tick` implements `Tick.tick`, which is `@realtime`, but is not written `@realtime`"),
        "{m}"
    );
    assert!(m.contains("add `@realtime` above it"), "{m}");
}

#[test]
fn an_impl_of_a_realtime_method_must_be_on_a_class() {
    let f = check(&format!(
        "{TICK}struct S {{ g: float }}\nimpl Tick for S {{\n    @realtime\n    fn tick(self, x: float) -> float => x * self.g\n}}\nfn main() {{}}\n"
    ));
    assert!(f.kinds.contains(&Kind::ImplSite), "{:?}", f.errors);
    let m = message(&format!(
        "{TICK}struct S {{ g: float }}\nimpl Tick for S {{\n    @realtime\n    fn tick(self, x: float) -> float => x * self.g\n}}\nfn main() {{}}\n"
    ));
    assert!(m.contains("must be implemented on a class"), "{m}");
    // A generic class is refused too.
    refused(
        &format!(
            "{TICK}class G[T] {{ g: float }}\nimpl[T] Tick for G[T] {{\n    @realtime\n    fn tick(self, x: float) -> float => x * self.g\n}}\nfn main() {{}}\n"
        ),
        &[Kind::Generic],
    );
}

#[test]
fn a_default_body_satisfies_the_impl_site_rule_when_it_is_realtime() {
    let body =
        "interface Tick {\n    @realtime\n    fn tick(self, x: float) -> float { return x }\n}\n";
    accepted(&format!(
        "{body}class Gain {{ g: float = 0.5 }}\nimpl Tick for Gain {{}}\nfn main() {{}}\n"
    ));
    // An override must itself be marked.
    refused(
        &format!(
            "{body}class Gain {{ g: float = 0.5 }}\nimpl Tick for Gain {{ fn tick(self, x: float) -> float => x * self.g }}\nfn main() {{}}\n"
        ),
        &[Kind::ImplSite],
    );
}

#[test]
fn a_default_body_is_compiled_for_each_class_and_calls_through_self() {
    // Design 6.5: a default body is compiled once for each implementing class, so its `Self` is
    // a class, a call of another method on `self` is a call of that class's method, and a call
    // of the inherited method on a class runs the body compiled for it. Both are interface calls,
    // and neither is generic. (The compiler has one body for every class, which dispatches on the
    // class of `Self`: the same behaviour.)
    let iface = "interface Tick {\n    @realtime\n    fn tick(self, x: float) -> float\n    @realtime\n    fn twice(self, x: float) -> float => self.tick(self.tick(x))\n}\n\
                 class G { g: float = 0.5 }\nimpl Tick for G {\n    @realtime\n    fn tick(self, x: float) -> float => x * self.g\n}\n";
    let src =
        format!("{iface}@realtime\nfn use_it(g: G) -> float => g.twice(1.0)\nfn main() {{}}\n");
    let f = check(&src);
    assert!(f.errors.is_empty(), "{:?}", f.errors);
    assert!(f.forms.contains(&Form::Dyn));
    // What `self` calls in a default body must be `@realtime` too.
    let unmarked = "interface Tick {\n    fn other(self) -> float\n    @realtime\n    fn twice(self, x: float) -> float => self.other()\n}\n\
                    class G { g: float = 0.5 }\nimpl Tick for G {\n    fn other(self) -> float => 1.0\n}\nfn main() {}\n";
    assert_eq!(kinds_at(unmarked, Since::M2), vec![Kind::CallUnmarked]);
    // So must an inherited body called on a class.
    let plain = "interface Tick {\n    fn tick(self, x: float) -> float => x\n}\n\
                 class G { g: float = 0.0 }\nimpl Tick for G {}\n\
                 @realtime\nfn f(g: G) -> float => g.tick(1.0)\nfn main() {}\n";
    let m = message(plain);
    assert!(
        m.contains("a call of the default body of `Tick.tick`, which is not `@realtime`"),
        "{m}"
    );
    // A default body that calls itself through `self` is recursion.
    let rec = "interface Tick {\n    @realtime\n    fn tick(self, x: float) -> float => self.tick(x)\n}\n\
               class G { g: float = 0.0 }\nimpl Tick for G {}\nfn main() {}\n";
    assert_eq!(kinds_at(rec, Since::M2), vec![Kind::Recursion]);
}

#[test]
fn an_interface_that_asks_for_nothing_asks_nothing_of_its_impls() {
    // DESIGN principle 2: an annotation in a library never causes an error in a caller that did
    // not opt in. An interface method that is not `@realtime` leaves its impls alone.
    let f = accepted(
        "interface Tick { fn tick(self, x: float) -> float }\nstruct S { g: float }\n\
         impl Tick for S { fn tick(self, x: float) -> float => x * self.g }\nfn main() {}\n",
    );
    assert!(!f.has_report);
}

// ---- the object graph ----

#[test]
fn a_processor_class_cannot_hold_a_struct_or_an_enum() {
    let m = message(&format!(
        "{TICK}struct Cfg {{ rate: float }}\nenum Mode {{ A, B }}\nclass Gain {{ g: float = 0.5, cfg: Cfg, mode: Mode, buf: Buffer[float] }}\n\
         impl Tick for Gain {{\n    @realtime\n    fn tick(self, x: float) -> float => x * self.g\n}}\nfn main() {{}}\n"
    ));
    assert!(
        m.contains("the field `cfg` of the class `Gain` is the struct `Cfg`"),
        "{m}"
    );
    assert!(
        m.contains("the field `mode` of the class `Gain` is the enum `Mode`"),
        "{m}"
    );
    // A class reached through a field is walked too.
    let m = message(&format!(
        "{TICK}struct Cfg {{ rate: float }}\nclass Inner {{ cfg: Cfg }}\nclass Gain {{ g: float = 0.5, inner: Inner }}\n\
         impl Tick for Gain {{\n    @realtime\n    fn tick(self, x: float) -> float => x * self.g\n}}\nfn main() {{}}\n"
    ));
    assert!(m.contains("the field `cfg` of the class `Inner`"), "{m}");
    // `Option` of a class is fine.
    accepted(&format!(
        "{TICK}class Inner {{ v: float = 0.0 }}\nclass Gain {{ g: float = 0.5, inner: Option[Inner] }}\n\
         impl Tick for Gain {{\n    @realtime\n    fn tick(self, x: float) -> float => x * self.g\n}}\nfn main() {{}}\n"
    ));
}

#[test]
fn the_object_graph_follows_interface_fields_and_refuses_what_the_walk_refuses() {
    // Design 8.3: an interface field can hold any implementation, so the classes that implement
    // it are part of the graph, and an implementation that is a struct puts a struct in it.
    let tick = |rest: &str| {
        format!(
            "{TICK}{rest}impl Tick for Gain {{\n    @realtime\n    fn tick(self, x: float) -> float => x * self.g\n}}\nfn main() {{}}\n"
        )
    };
    let m = message(&tick(
        "interface Other { fn q(self) -> int }\nenum Mode { A, B }\nclass Inner { m: Mode = Mode.A }\n\
         impl Other for Inner { fn q(self) -> int => 1 }\nclass Gain { g: float = 0.5, o: Other }\n",
    ));
    assert!(
        m.contains("the field `m` of the class `Inner` is the enum `Mode`"),
        "{m}"
    );
    let m = message(&tick(
        "interface Other { fn q(self) -> int }\nstruct S { a: int }\nimpl Other for S { fn q(self) -> int => 1 }\n\
         class Gain { g: float = 0.5, o: Other }\n",
    ));
    assert!(
        m.contains(
            "the field `o` of the class `Gain` is the interface `Other`, which `S` implements"
        ),
        "{m}"
    );
    // A `weak` reference, a built-in object (a channel) and a generic class are refused by the
    // walk, so they are refused at the field.
    for (rest, what) in [
        (
            "class Gain { g: float = 0.5, back: weak Gain }\n",
            "the field `back` of the class `Gain` is a `weak` reference",
        ),
        (
            "class Gain { g: float = 0.5, c: Channel[int] }\n",
            "the field `c` of the class `Gain` is the built-in type `Channel[int]`",
        ),
        (
            "class Box[T] { v: T }\nclass Gain { g: float = 0.5, b: Box[int] }\n",
            "the field `b` of the class `Gain` is the generic class `Box[int]`",
        ),
    ] {
        let f = check(&tick(rest));
        assert_eq!(f.kinds, vec![Kind::GraphField], "{:?}", f.errors);
        let m = message(&tick(rest));
        assert!(m.contains(what), "{m}");
    }
}

// ---- module state ----

#[test]
fn module_state_is_refused_in_realtime_code() {
    refused(
        "let mut counter = 0\n@realtime\nfn f() -> int => counter\nfn main() {}\n",
        &[Kind::ModuleState],
    );
    refused(
        "let mut counter = 0\n@realtime\nfn f() {\n    counter += 1\n}\nfn main() {}\n",
        &[Kind::ModuleState],
    );
    // An immutable `let` of an aggregate does not freeze its contents.
    refused(
        "let table = [1.0, 2.0]\n@realtime\nfn f() -> float => table[0]\nfn main() {}\n",
        &[Kind::ModuleState],
    );
    let m = message("let mut counter = 0\n@realtime\nfn f() -> int => counter\nfn main() {}\n");
    assert!(m.contains("the module-level `let mut` `counter`"), "{m}");
    assert!(m.contains("pass the processor as an argument"), "{m}");
}

#[test]
fn constants_and_scalar_lets_are_read_through_the_const_table() {
    let f = accepted(
        "const RATE = 48000.0\nlet SCALE = 0.5\n@realtime\nfn f(x: float) -> float => x * RATE * SCALE\nfn main() {}\n",
    );
    assert!(f.forms.contains(&Form::ConstRead));
    // An aggregate `const` that holds a refused kind is a check-time error.
    refused(
        "struct P { x: float }\nconst ORIGIN = P { x: 0.0 }\n@realtime\nfn f() -> float {\n    let p = ORIGIN\n    return 0.0\n}\nfn main() {}\n",
        &[Kind::ModuleState, Kind::StructValue],
    );
    // A list of scalars is a `const` aggregate that can be read.
    accepted("const TABLE = [1.0, 2.0]\n@realtime\nfn f() -> float => TABLE[1]\nfn main() {}\n");
}

#[test]
fn a_const_holds_only_what_the_const_table_can_copy() {
    // Design 7.3 and 7.6: a `const` aggregate is read through a private frozen copy that the
    // graph's structural routine makes; a `const` whose type holds a map, a struct, an enum and
    // the like anywhere inside, or a `Buffer`, is refused when `@realtime` code reads it.
    for (src, what) in [
        (
            "class C { m: Map[int, int], x: int = 1 }\nconst K = C { m: Map[int, int]() }\n@realtime\nfn f() -> int => K.x\nfn main() {}\n",
            "it holds the field `m` of `C`, `Map[int, int]`",
        ),
        (
            "class C { b: Buffer[float] }\nconst K = C { b: Buffer[float](4) }\n@realtime\nfn f() -> float => K.b[0]\nfn main() {}\n",
            "it holds the field `b` of `C`, the buffer `Buffer[float]`",
        ),
        (
            "const K = [Buffer[float](4)]\n@realtime\nfn f() -> float => K[0][0]\nfn main() {}\n",
            "it holds the buffer `Buffer[float]`",
        ),
    ] {
        assert_eq!(kinds_at(src, Since::M3), vec![Kind::ModuleState], "{src}");
        let m = message(src);
        assert!(m.contains(what), "{m}");
    }
    // Classes (with `Option` fields), lists of classes, and strings, can be copied.
    let ok = "class P { x: float = 1.0, xs: List[float] = [], q: P? = none }\nconst K = P {}\n\
              const NAMES = [\"a\", \"b\"]\n\
              @realtime\nfn f() -> float {\n    if let some(p) = K.q { return p.x + float(NAMES.len()) }\n    return 0.0\n}\nfn main() {}\n";
    assert_eq!(kinds_at(ok, Since::M3), vec![]);
}

#[test]
fn a_const_of_a_kind_the_table_cannot_copy_is_refused_where_realtime_code_reads_it() {
    // Design 7.3: the const table holds numbers, `bool`s, class objects and lists of those; a
    // `const` that is a map, a set, a tuple, an enum value, a closure or a struct is an error at
    // the read in `@realtime` code (check time), never a surprise at `activate`.
    for (decl, what) in [
        ("const K = Map[int, int]()", "it holds `Map[int, int]`"),
        ("const K = Set[int]()", "it holds `Set[int]`"),
        ("const K = (1, 2)", "the tuple `(int, int)`"),
        ("enum E { A, B }\nconst K = E.A", "the enum `E`"),
        (
            "const K = fn(x: int) => x + 1",
            "the function value `fn(int) -> int`",
        ),
        (
            "struct S { a: int }\nconst K = S { a: 1 }",
            "the struct `S`",
        ),
        ("const K = [(1, 2)]", "the tuple `(int, int)`"),
        ("const K = [Map[int, int]()]", "it holds `Map[int, int]`"),
        (
            "const K = [fn(x: int) => x + 1]",
            "the function value `fn(int) -> int`",
        ),
    ] {
        let src = format!(
            "{decl}\n@realtime\nfn f() -> int {{\n    let k = K\n    return 1\n}}\nfn main() {{}}\n"
        );
        let m = message(&src);
        assert!(
            kinds_at(&src, Since::M3).contains(&Kind::ModuleState),
            "{src}\n{m}"
        );
        assert!(m.contains("a read of the `const` `K` is refused"), "{m}");
        assert!(m.contains(what), "{what}: {m}");
        // The same read in a function that is not `@realtime` is not the pass's business.
        let quiet =
            format!("{decl}\nfn f() -> int {{\n    let k = K\n    return 1\n}}\nfn main() {{}}\n");
        assert_eq!(kinds_at(&quiet, Since::M3), vec![], "{quiet}");
    }
}

#[test]
fn a_const_option_is_refused_where_realtime_code_reads_it() {
    // The compiler has no form for a module value of type `Option[C]` or a list of them, so the
    // checker must not accept the read (it would be a build error, not a check error).
    for (decl, what) in [
        ("const K: G? = none", "the `Option` type `G?`"),
        ("const K: G? = some(G {})", "the `Option` type `G?`"),
        ("const K: List[G?] = [none]", "the `Option` type `List[G?]`"),
        (
            "const K: List[List[G?]] = [[none]]",
            "the `Option` type `List[List[G?]]`",
        ),
    ] {
        let src = format!(
            "class G {{ g: float = 1.0 }}\n{decl}\n@realtime\nfn f() -> float {{\n    let k = K\n    return 0.0\n}}\nfn main() {{}}\n"
        );
        let m = message(&src);
        assert!(
            m.contains("a read of the `const` `K` is refused"),
            "{src}\n{m}"
        );
        assert!(m.contains(what), "{what}: {m}");
        refused(&src, &[Kind::ModuleState]);
    }
    let src = "class G { g: float = 1.0 }\nconst C: G? = none\n@realtime\nfn r() -> float {\n    if let some(x) = C { return x.g }\n    return 0.0\n}\nfn main() {}\n";
    refused(src, &[Kind::ModuleState]);
}

// ---- host functions ----

fn host(body: &str) -> HostEnv {
    let text = format!("{}\n{body}", header_line("host", &body_hash(body), &[]));
    HostEnv::from_text(&text).expect("the interface parses")
}

#[test]
fn a_host_function_is_callable_only_if_the_interface_marks_it() {
    let env = host("@realtime fn gain_db(x: float) -> float\nfn log_line(x: float) -> float\n");
    let f = check_with(
        "@realtime\nfn f(x: float) -> float => gain_db(x)\nfn main() {}\n",
        &env,
        None,
    );
    assert!(f.errors.is_empty(), "{:?}", f.errors);
    assert!(f.forms.contains(&Form::CallHost));
    let f = check_with(
        "@realtime\nfn f(x: float) -> float => log_line(x)\nfn main() {}\n",
        &env,
        None,
    );
    assert_eq!(f.kinds, vec![Kind::CallHost], "{:?}", f.errors);
    let (m, hint) = &f.errors[0];
    assert!(
        m.contains("the host function `log_line`, which is not marked realtime"),
        "{m}"
    );
    assert!(hint.as_deref().unwrap().contains(".realtime()"));
}

#[test]
fn the_realtime_flag_of_an_interface_is_validated() {
    let body = "@realtime(fast) fn gain_db(x: float) -> float\n";
    let text = format!("{}\n{body}", header_line("host", &body_hash(body), &[]));
    let err = HostEnv::from_text(&text).expect_err("an argument is refused");
    assert!(err.contains("`@realtime` takes no arguments"), "{err}");
    // It is for functions and methods of host classes, not for types.
    let body = "@realtime struct P { x: float }\n";
    let text = format!("{}\n{body}", header_line("host", &body_hash(body), &[]));
    assert!(HostEnv::from_text(&text).is_err());
}

#[test]
fn a_host_method_can_be_marked() {
    let env = host(
        "@host class Io {}\nimpl Io {\n    @realtime fn channels(self) -> int\n    fn name(self) -> int\n}\nfn open() -> Io\n",
    );
    let ok = check_with(
        "@realtime\nfn f(io: Io) -> int => io.channels()\nfn main() {}\n",
        &env,
        None,
    );
    assert!(ok.errors.is_empty(), "{:?}", ok.errors);
    let bad = check_with(
        "@realtime\nfn f(io: Io) -> int => io.name()\nfn main() {}\n",
        &env,
        None,
    );
    assert_eq!(bad.kinds, vec![Kind::CallHost], "{:?}", bad.errors);
}

#[test]
fn the_report_names_host_calls_apart_from_the_functions_a_function_calls() {
    let env = host(
        "@host class Io {}\nimpl Io {\n    @realtime fn channels(self) -> int\n}\n@realtime fn peak(x: float) -> float\nfn open() -> Io\n",
    );
    let f = check_with(
        "@realtime\nfn helper(x: float) -> float => peak(x)\n@realtime\nfn f(io: Io, x: float) -> float {\n    let a = io.channels()\n    return helper(x) + helper(float(a)) + peak(x)\n}\nfn main() {}\n",
        &env,
        None,
    );
    assert!(f.errors.is_empty(), "{:?}", f.errors);
    // `helper` once, in the order of the first call, and no host function among them.
    assert_eq!(f.calls, ["helper"]);
    // Each host function once for each function that calls it: `peak` by both, `channels` by `f`.
    assert_eq!(f.host_calls.len(), 3, "{:?}", f.host_calls);
    assert!(
        f.host_calls.iter().any(|n| n.contains("channels")),
        "{:?}",
        f.host_calls
    );
    assert_eq!(
        f.host_calls.iter().filter(|n| n.as_str() == "peak").count(),
        2
    );
}

#[test]
fn a_realtime_host_function_passes_only_scalars_views_and_handles() {
    // Design 6.2: whatever the host promised, a host function that returns a list or a string
    // makes it, and one that takes a list is not a shim of scalars, views and handles.
    let env = host(
        "@realtime fn table() -> List[float]\n@realtime fn name() -> str\n@realtime fn sum(xs: List[float]) -> float\n\
         @realtime fn peak(xs: Slice[float]) -> float\n",
    );
    for (src, what) in [
        (
            "@realtime\nfn f() -> float => table()[0]",
            "`table`, which returns a `List[float]`",
        ),
        (
            "@realtime\nfn f() -> bool => name() == \"x\"",
            "`name`, which returns a `str`",
        ),
        (
            "@realtime\nfn f(xs: List[float]) -> float => sum(xs)",
            "`sum`, which takes a `List[float]`",
        ),
    ] {
        let f = check_with(&format!("{src}\nfn main() {{}}\n"), &env, Some(Since::M3));
        assert!(f.kinds.contains(&Kind::CallHost), "{src}: {:?}", f.errors);
        assert!(
            f.errors.iter().any(|(m, _)| m.contains(what)),
            "{:?}",
            f.errors
        );
    }
    let ok = check_with(
        "@realtime\nfn f(b: Buffer[float]) -> float => peak(b)\nfn main() {}\n",
        &env,
        None,
    );
    assert!(ok.errors.is_empty(), "{:?}", ok.errors);
    // Sync handles may be passed and returned (existing handles); Buffer[T] may not be returned.
    let sync_env = host(
        "@realtime fn get_atom(a: Atomic[int]) -> Atomic[int]\n\
         @realtime fn get_params(p: ParamValues) -> ParamValues\n\
         @realtime fn get_ring(r: Ring[int]) -> Ring[int]\n\
         @realtime fn get_slot(s: BufferSlot[f32]) -> BufferSlot[f32]\n\
         @realtime fn get_buf() -> Buffer[f32]\n",
    );
    let ok = check_with(
        "@realtime\nfn f(a: Atomic[int], p: ParamValues, r: Ring[int], s: BufferSlot[f32]) -> int {\n\
             let a2 = get_atom(a)\n\
             let p2 = get_params(p)\n\
             let r2 = get_ring(r)\n\
             let s2 = get_slot(s)\n\
             return a2.load() + p2.len() + r2.try_pop_or(0) + s2.current().len()\n\
         }\nfn main() {}\n",
        &sync_env,
        Some(Since::M3),
    );
    assert!(ok.errors.is_empty(), "{:?}", ok.errors);
    let bad_buf = check_with(
        "@realtime\nfn f() -> int => get_buf().len()\nfn main() {}\n",
        &sync_env,
        Some(Since::M3),
    );
    assert!(
        bad_buf.kinds.contains(&Kind::CallHost),
        "{:?}",
        bad_buf.errors
    );
    assert!(
        bad_buf
            .errors
            .iter()
            .any(|(m, _)| m.contains("returns a `Buffer[f32]`")),
        "{:?}",
        bad_buf.errors
    );
}

// ---- milestones ----

#[test]
fn a_form_is_admitted_from_its_milestone_on() {
    assert_eq!(
        COMPILED_SINCE,
        Since::M3,
        "the tests below assume the compiler of M3: every row of the allow-list is lowered"
    );
    // `for x in list` of scalars is lowered at M1 (it was M2 until the compiler held the guard).
    let list = "@realtime\nfn f(xs: List[float]) -> float {\n    let mut a = 0.0\n    for x in xs { a += x }\n    return a\n}\nfn main() {}\n";
    let f = check(list);
    assert!(f.errors.is_empty(), "{:?}", f.errors);
    assert!(f.forms.contains(&Form::ForList));
    // `none` and `some(object)` of a class are lowered from M2: admitted by default now, and
    // still a form of M2 for a compiler of M1.
    let src = "class G { g: float = 0.5 }\n@realtime\nfn f(g: G, yes: bool) -> float {\n    let o: Option[G] = if yes { some(g) } else { none }\n    match o {\n        some(x) => { return x.g }\n        none => { return 0.0 }\n    }\n}\nfn main() {}\n";
    let f = check(src);
    assert!(f.errors.is_empty(), "{:?}", f.errors);
    assert!(f.forms.contains(&Form::OptionObject));
    let f = check_with(src, &HostEnv::new(), Some(Since::M1));
    assert_eq!(f.kinds, vec![Kind::NotYet], "{:?}", f.errors);
    assert!(
        f.errors.iter().any(|(m, _)| m
            .contains("none and some(object) is not yet supported by the compiler (since M2)")),
        "{:?}",
        f.errors
    );
    // Strings are M3: admitted by default now, "not yet" for a compiler of M2.
    let s = "@realtime\nfn f(a: str) -> bool => a == \"x\"\nfn main() {}\n";
    assert_eq!(
        check_with(s, &HostEnv::new(), Some(Since::M2)).kinds,
        vec![Kind::NotYet]
    );
    assert!(
        check_with(s, &HostEnv::new(), Some(Since::M3))
            .errors
            .is_empty()
    );
    let f = check(s);
    assert!(f.errors.is_empty(), "{:?}", f.errors);
    assert!(f.forms.contains(&Form::Strings));
}

#[test]
fn strings_are_passed_along_and_compared_and_nothing_more() {
    // Literals, `const` strings (and lists of them), fields and list elements of strings, locals,
    // arguments, `==` and `!=`.
    accepted(
        "const NAME = \"abc\"\nconst WORDS = [\"a\", \"b\"]\nclass T { name: str, names: List[str] }\n\
         @realtime\nfn same(a: str, b: str) -> bool => a == b\n\
         @realtime\nfn f(t: T, i: int) -> int {\n    let s = if i > 0 { \"x\" } else { t.name }\n    let mut n = 0\n    if s == NAME { n += 1 }\n    if s != \"\" { n += 2 }\n    if same(t.names[0], WORDS[1]) { n += 4 }\n    for k in 0..2 { if t.names[k] == s { n += 8 } }\n    return n\n}\nfn main() {}\n",
    );
    // An order of strings, a string as a result, building and methods are refused, each with its
    // own message (the compiler has no form for the first two; the rest allocate).
    let ordered = "@realtime\nfn f(a: str, b: str) -> bool => a < b\nfn main() {}\n";
    refused(ordered, &[Kind::Unlisted]);
    assert!(
        message(ordered).contains("an order of strings"),
        "{}",
        message(ordered)
    );
    let result = "@realtime\nfn f(i: int) -> str {\n    return \"abc\"\n}\nfn main() {}\n";
    refused(result, &[Kind::Unlisted]);
    assert!(
        message(result).contains("a result of type `str` is refused"),
        "{}",
        message(result)
    );
    refused(
        "@realtime\nfn f(a: str, b: str) -> int {\n    let c = a + b\n    return 0\n}\nfn main() {}\n",
        &[Kind::StringBuilding],
    );
    refused(
        "@realtime\nfn f(a: str) -> int => a.len()\nfn main() {}\n",
        &[Kind::StringBuilding],
    );
    // A pattern on a literal string is not a form.
    refused(
        "@realtime\nfn f(a: str) -> int {\n    match a {\n        \"x\" => { return 1 }\n        _ => { return 0 }\n    }\n}\nfn main() {}\n",
        &[Kind::Pattern],
    );
    // A module `let` of a string is not frozen data: only a `const` is read.
    refused(
        "let NAME = \"abc\"\n@realtime\nfn f(a: str) -> bool => a == NAME\nfn main() {}\n",
        &[Kind::ModuleState],
    );
}

#[test]
fn a_for_over_a_list_of_strings_is_admitted_as_strings_and_a_list_loop() {
    // The compiler builds `for w in List[str]`: a field's list, a parameter's, a `const` list.
    let src = "const WORDS = [\"a\", \"b\"]\nclass T { names: List[str] }\n\
         @realtime\nfn f(t: T, xs: List[str], s: str) -> int {\n    let mut n = 0\n    for w in t.names { if w == s { n += 1 } }\n    for w in xs { if w != \"\" { n += 2 } }\n    for w in WORDS { if w == s { n += 4 } }\n    return n\n}\nfn main() {}\n";
    let f = accepted(src);
    assert!(f.forms.contains(&Form::ForList), "{:?}", f.forms);
    assert!(f.forms.contains(&Form::Strings), "{:?}", f.forms);
    // The elements being strings is a form of M3: a compiler of M2 has none of it.
    let f = check_with(src, &HostEnv::new(), Some(Since::M2));
    assert_eq!(f.kinds, vec![Kind::NotYet], "{:?}", f.errors);
    // The loop of a list of anything else that is not a scalar is still refused, and so is a
    // hold on each string's place.
    refused(
        "class T { n: int }\n@realtime\nfn f(xs: List[T]) -> int {\n    let mut n = 0\n    for t in xs { n += t.n }\n    return n\n}\nfn main() {}\n",
        &[Kind::Collection],
    );
    refused(
        "@realtime\nfn f(xs: List[List[int]]) -> int {\n    let mut n = 0\n    for t in xs { n += 1 }\n    return n\n}\nfn main() {}\n",
        &[Kind::Collection],
    );
    refused(
        "@realtime\nfn f(xs: List[str]) -> int {\n    let mut n = 0\n    for mut w in xs { n += 1 }\n    return n\n}\nfn main() {}\n",
        &[Kind::ForMut],
    );
}

#[test]
fn f32_and_the_narrow_types_are_values_of_realtime_code_from_m1() {
    // A literal stored into an `i32` or `f32` buffer is the constant of the store, like the
    // conversion `i32(x)`; a narrow local, parameter, field or arithmetic is lowered from M1 too.
    for src in [
        "@realtime\nfn f(b: SliceMut[i32]) { b[0] = 3 }\nfn main() {}\n",
        "@realtime\nfn f(b: SliceMut[f32]) { b[0] = 0.5 }\nfn main() {}\n",
        "@realtime\nfn f(b: SliceMut[u8], x: int) { b[0] = u8(x) }\nfn main() {}\n",
        "@realtime\nfn f(b: SliceMut[i32]) {\n    let x: i32 = 3\n    b[0] = x\n}\nfn main() {}\n",
        "@realtime\nfn f(a: f32, b: u64, c: u8) -> f32 => a * f32(b >> 3) + f32(c.wrapping_add(c))\nfn main() {}\n",
    ] {
        accepted(src);
    }
    // The form is M1: asked for the earliest milestone the checker accepts it too.
    let src = "@realtime\nfn f(x: f32) -> f32 => x + x\nfn main() {}\n";
    let f = check_with(src, &HostEnv::new(), Some(Since::M1));
    assert!(f.errors.is_empty(), "{:?}", f.errors);
    assert!(f.forms.contains(&Form::NarrowNum));
}

#[test]
fn an_error_elsewhere_keeps_the_pass_from_running() {
    let f = check("@realtime\nfn f() -> int => undefined_name\nfn main() {}\n");
    assert!(!f.errors.is_empty());
    assert!(!f.has_report);
}

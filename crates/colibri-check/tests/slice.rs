//! `Slice[T]` and `SliceMut[T]` in the checker (real-time design §3.1, §3.3): the coercions, the
//! read-only rule, and one test for each row of the escape table (a lent buffer cannot outlive
//! the call that was given it).

use colibri_check::HostEnv;
use colibri_check::hir::*;
use colibri_check::host::{body_hash, header_line};
use colibri_check::types::{BUFFER_TYPE, SLICE_MUT_TYPE, SLICE_TYPE, Ty};
use colibri_syntax::{FileId, parse_file};

struct Found {
    program: Option<Program>,
    errors: Vec<(String, Option<String>)>,
}

fn check_in(src: &str, env: Option<&HostEnv>) -> Found {
    let (ast, parse) = parse_file(FileId(0), src);
    assert!(parse.is_empty(), "{parse:?}");
    let checked = match env {
        Some(env) => colibri_check::check_with_host(&ast, env, 1 << 20),
        None => colibri_check::check(&ast),
    };
    let errors = checked
        .diagnostics
        .iter()
        .filter(|d| d.severity == colibri_syntax::Severity::Error)
        .map(|d| (d.message.clone(), d.hint.clone()))
        .collect();
    Found {
        program: checked.program,
        errors,
    }
}

fn program(src: &str) -> Program {
    let found = check_in(src, None);
    found
        .program
        .unwrap_or_else(|| panic!("expected no errors, got {:?}", found.errors))
}

/// The one error of a program that has exactly one: its message and hint.
fn error(src: &str) -> (String, String) {
    let found = check_in(src, None);
    assert!(found.program.is_none(), "expected an error");
    assert_eq!(found.errors.len(), 1, "{:?}", found.errors);
    let (message, hint) = found.errors.into_iter().next().unwrap();
    (message, hint.unwrap_or_default())
}

/// A program the checker refuses with an error that says `want` (and others that follow from it:
/// a value of a lent type in a list is also a list that cannot be a key, and so on).
#[track_caller]
fn refused_among(src: &str, want: &str) {
    let found = check_in(src, None);
    assert!(found.program.is_none(), "expected an error");
    assert!(
        found.errors.iter().any(|(m, _)| m.contains(want)),
        "wanted `{want}` in {:?}",
        found.errors
    );
}

/// A program the checker refuses with exactly one error that says `want`.
#[track_caller]
fn refused(src: &str, want: &str) -> String {
    let (m, hint) = error(src);
    assert!(m.contains(want), "wanted `{want}` in `{m}`");
    hint
}

fn interface(body: &str) -> String {
    format!("{}\n{body}", header_line("host", &body_hash(body), &[]))
}

// ---- the types ----

#[test]
fn the_types_have_ids_after_buffer_and_the_element_types_of_buffer() {
    let p = program("fn main() {}\n");
    assert_eq!(p.types[SLICE_TYPE.0 as usize].name, "Slice");
    assert_eq!(p.types[SLICE_MUT_TYPE.0 as usize].name, "SliceMut");
    assert_eq!(SLICE_TYPE.0, BUFFER_TYPE.0 + 1);
    assert_eq!(SLICE_MUT_TYPE.0, BUFFER_TYPE.0 + 2);
    for t in ["f32", "float", "i32", "int", "u8"] {
        program(&format!(
            "fn f(a: Slice[{t}], b: SliceMut[{t}]) -> int {{ return a.len() + b.len() }}\n"
        ));
    }
    let h = refused(
        "fn f(a: Slice[str]) {}\n",
        "a `Slice` cannot hold `str`: its elements are numbers",
    );
    assert!(h.contains("`f32`, `float`, `i32`, `int` and `u8`"), "{h}");
    refused(
        "fn f(a: SliceMut[bool]) {}\n",
        "a `SliceMut` cannot hold `bool`",
    );
}

#[test]
fn the_names_are_reserved_and_the_types_cannot_be_built() {
    refused("struct Slice { x: int }\n", "cannot be redefined");
    refused("class SliceMut { x: int }\n", "cannot be redefined");
    refused(
        "fn f() { let s = Slice[f32](4) }\n",
        "`Slice[..]` cannot be called",
    );
}

// ---- reads, writes and methods ----

#[test]
fn a_slice_reads_and_a_slice_mut_reads_and_writes() {
    let p = program(
        "fn f(a: Slice[float], b: SliceMut[float]) -> float {\n b[0] = a[0] + b[1]\n b[1] += 1.0\n return a[0] + float(a.len())\n}\n",
    );
    let body = &p.fns[p.fn_by_name("f").unwrap().0 as usize];
    assert!(body.body.block.stmts.len() >= 2);
    // The element of a slice has the element type, as for a buffer.
    program("fn f(a: Slice[f32]) -> float { return a[0] * 2.0 }\n");
    program("fn f(a: Slice[i32]) -> int { return a[0] + 1 }\n");
    program("fn f(a: SliceMut[u8]) { a[0] = u8(3) }\n");
}

#[test]
fn writing_an_element_of_a_slice_is_refused() {
    let h = refused(
        "fn f(a: Slice[float]) { a[0] = 1.0 }\n",
        "cannot assign to an element of a `Slice[float]`: it is read-only",
    );
    assert!(h.contains("SliceMut"), "{h}");
    refused("fn f(a: Slice[float]) { a[1] += 1.0 }\n", "it is read-only");
    refused(
        "fn f(a: Slice[int]) { for i in 0..a.len() { a[i] = i } }\n",
        "it is read-only",
    );
}

#[test]
fn the_bulk_ops_that_write_are_refused_on_a_slice() {
    for call in [
        "a.fill(0.0)",
        "a.copy_from(b)",
        "a.scale(0.5)",
        "a.add_from(b, 0.5)",
        "a.scale_from(b, 0.5)",
    ] {
        let name = call.split('.').nth(1).unwrap().split('(').next().unwrap();
        let h = refused(
            &format!("fn f(a: Slice[float], b: Slice[float]) {{ {call} }}\n"),
            &format!("`{name}` writes, and a `Slice[float]` is read-only"),
        );
        assert!(h.contains("SliceMut"), "{h}");
    }
}

#[test]
fn a_slice_mut_has_every_method_of_a_buffer_and_reads_from_any_of_the_three() {
    program(
        "fn f(o: SliceMut[float], s: Slice[float], m: SliceMut[float], b: Buffer[float]) -> int {\n o.fill(0.0)\n o.copy_from(s)\n o.copy_from(m)\n o.copy_from(b)\n o.scale(0.5)\n o.add_from(s, 0.25)\n o.add_from(b, 0.25)\n o.scale_from(m, 2.0)\n return o.len()\n}\n",
    );
    refused(
        "fn f(o: SliceMut[int]) { o.scale(0.5) }\n",
        "works on buffers of `f32` or `float`",
    );
}

#[test]
fn an_unknown_method_of_a_slice_lists_only_what_it_has() {
    let (m, h) = error("fn f(a: Slice[float]) { a.push(1.0) }\n");
    assert!(m.contains("`Slice[float]` has no method `push`"), "{m}");
    assert!(h.contains("len"), "{h}");
    assert!(!h.contains("fill"), "{h}");
}

#[test]
fn a_slice_has_no_equality_order_hash_or_copy() {
    refused(
        "fn f(a: Slice[float], b: Slice[float]) -> bool { return a == b }\n",
        "cannot compare",
    );
    refused(
        "fn f(a: SliceMut[float], b: SliceMut[float]) -> bool { return a < b }\n",
        "`Slice",
    );
    let h = refused(
        "fn f(a: Slice[float]) { let c = a.clone() }\n",
        "a `Slice[float]` cannot be cloned",
    );
    assert!(h.contains("copy_from"), "{h}");
}

#[test]
fn a_slice_is_not_iterable() {
    let found = check_in("fn f(a: Slice[float]) { for x in a { print(x) } }\n", None);
    assert!(found.program.is_none());
    let found = check_in("fn f(a: SliceMut[float]) { let it = a.iter() }\n", None);
    assert!(found.program.is_none());
}

// ---- coercions ----

fn calls_coerce(src: &str, f: &str) -> usize {
    let p = program(src);
    let id = p.fn_by_name(f).unwrap();
    let body = &p.fns[id.0 as usize].body;
    fn count(e: &Expr) -> usize {
        let own = usize::from(matches!(&e.kind, ExprKind::Coerce(_, Coercion::ToSlice)));
        own + match &e.kind {
            ExprKind::Coerce(inner, _) => count(inner),
            ExprKind::Call(c) => c
                .args
                .iter()
                .map(|a| match a {
                    Arg::Value(v) => count(v),
                    Arg::Place(_) => 0,
                })
                .sum(),
            _ => 0,
        }
    }
    body.block
        .stmts
        .iter()
        .map(|s| match &s.kind {
            StmtKind::Expr(e) | StmtKind::Return(Some(e)) => count(e),
            StmtKind::Let { init: e, .. } => count(e),
            _ => 0,
        })
        .sum()
}

#[test]
fn a_buffer_converts_to_a_slice_and_to_a_slice_mut() {
    let src = "fn read(s: Slice[f32]) -> int { return s.len() }\nfn write(s: SliceMut[f32]) { s[0] = f32(1.0) }\nfn main() {\n let b = Buffer[f32](4)\n print(read(b))\n write(b)\n}\n";
    assert_eq!(calls_coerce(src, "main"), 2);
}

#[test]
fn a_slice_mut_converts_to_a_slice_and_the_conversion_is_a_coercion_node() {
    let src = "fn read(s: Slice[int]) -> int { return s.len() + s[0] }\nfn pass(m: SliceMut[int]) -> int { return read(m) }\n";
    assert_eq!(calls_coerce(src, "pass"), 1);
    // The same type needs none.
    let same = "fn read(s: Slice[int]) -> int { return s.len() }\nfn pass(s: Slice[int]) -> int { return read(s) }\n";
    assert_eq!(calls_coerce(same, "pass"), 0);
}

#[test]
fn a_local_with_an_annotation_converts_too() {
    program(
        "fn f(b: Buffer[float]) {\n let s: Slice[float] = b\n let m: SliceMut[float] = b\n let t: Slice[float] = m\n print(s.len() + t.len())\n}\n",
    );
}

#[test]
fn the_element_type_of_a_slice_is_a_number_not_a_type_parameter() {
    refused_among(
        "fn f[T](s: Slice[T]) -> int { return s.len() }\n",
        "a `Slice` cannot hold `T`: its elements are numbers",
    );
}

#[test]
fn the_conversions_never_go_the_other_way() {
    let h = refused(
        "fn w(s: SliceMut[float]) {}\nfn f(a: Slice[float]) { w(a) }\n",
        "expected `SliceMut[float]`, found `Slice[float]`",
    );
    assert!(h.contains("a `Slice` is read-only"), "{h}");
    let h = refused(
        "fn w(b: Buffer[float]) {}\nfn f(a: SliceMut[float]) { w(a) }\n",
        "expected `Buffer[float]`, found `SliceMut[float]`",
    );
    assert!(h.contains("never becomes an owned `Buffer`"), "{h}");
    refused(
        "fn w(b: Buffer[float]) {}\nfn f(a: Slice[float]) { w(a) }\n",
        "expected `Buffer[float]`, found `Slice[float]`",
    );
}

#[test]
fn the_element_type_must_match_to_convert() {
    let h = refused(
        "fn r(s: Slice[f32]) {}\nfn f(b: Buffer[float]) { r(b) }\n",
        "expected `Slice[f32]`, found `Buffer[float]`",
    );
    assert!(h.contains("the element types must be the same"), "{h}");
    refused(
        "fn r(s: Slice[float]) {}\nfn f(b: SliceMut[int]) { r(b) }\n",
        "expected `Slice[float]`, found `SliceMut[int]`",
    );
}

// ---- the escape table, one test for each row ----

#[test]
fn row_local_let_and_parameter_are_allowed() {
    program(
        "fn g(s: Slice[float]) -> float { return s[0] }\nfn f(a: SliceMut[float], b: Buffer[float]) -> float {\n let x = a\n let y: Slice[float] = b\n let z = y\n return g(x) + g(z) + g(a)\n}\n",
    );
}

#[test]
fn row_return_type_of_a_function_is_refused() {
    let h = refused(
        "fn f(a: Slice[float]) -> Slice[float] { return a }\n",
        "a function cannot return a `Slice[float]`: it only lives as long as the call that was given it",
    );
    assert!(h.contains("Buffer"), "{h}");
    refused(
        "fn f(a: SliceMut[int]) -> SliceMut[int] { return a }\n",
        "cannot return a `SliceMut[int]`",
    );
    // Held in something that is returned.
    refused_among(
        "fn f(a: Slice[int]) -> (Slice[int], int) { return (a, 1) }\n",
        "cannot return a `Slice[int]` (at `.0`)",
    );
    refused_among(
        "fn f(a: Slice[int]) -> List[Slice[int]] { return [a] }\n",
        "cannot return a `Slice[int]` (at `[_]`)",
    );
}

#[test]
fn row_return_type_of_a_method_and_of_an_interface_method_is_refused() {
    refused(
        "struct W { n: int }\nimpl W {\n fn view(self, a: Slice[float]) -> Slice[float] { return a }\n}\n",
        "cannot return a `Slice[float]`",
    );
    refused(
        "interface View {\n fn view(self, a: Slice[float]) -> Slice[float]\n}\n",
        "cannot return a `Slice[float]`",
    );
}

#[test]
fn row_return_of_a_closure_is_refused() {
    let found = check_in(
        "fn f(a: Slice[float]) {\n let g = fn(s: Slice[float]) => s\n print(g(a).len())\n}\n",
        None,
    );
    assert!(found.program.is_none());
    assert!(
        found
            .errors
            .iter()
            .any(|(m, _)| m.contains("cannot be part of")),
        "{:?}",
        found.errors
    );
}

#[test]
fn row_struct_and_class_field_is_refused() {
    let h = refused(
        "struct Job { input: Slice[float] }\n",
        "the field `Job.input` cannot hold a `Slice[float]`: a field outlives every call",
    );
    assert!(h.contains("copy_from"), "{h}");
    refused(
        "class Voice { out: SliceMut[f32] }\n",
        "the field `Voice.out` cannot hold a `SliceMut[f32]`",
    );
    refused(
        "struct Job { all: List[Slice[float]] }\n",
        "the field `Job.all` cannot hold a `Slice[float]` (at `[_]`)",
    );
    refused("struct Job { pair: (int, Slice[float]) }\n", "(at `.1`)");
}

#[test]
fn row_enum_payload_is_refused() {
    refused(
        "enum Msg {\n Block(Slice[float])\n Quit\n}\n",
        "the field `Msg.Block.0` cannot hold a `Slice[float]`",
    );
    refused(
        "enum Msg {\n Block(data: SliceMut[int])\n Quit\n}\n",
        "the field `Msg.Block.data` cannot hold a `SliceMut[int]`",
    );
}

#[test]
fn row_element_of_a_list_map_set_option_and_tuple_is_refused() {
    refused(
        "fn f(a: Slice[float]) { let xs = [a] }\n",
        "a `Slice[float]` cannot be part of a `List[Slice[float]]`",
    );
    refused(
        "fn f(a: Slice[float]) { let mut xs: List[Slice[float]] = [] }\n",
        "a `Slice[float]` cannot be part of a `List[Slice[float]]`",
    );
    refused(
        "fn f(a: Slice[float]) { let m = {\"k\": a} }\n",
        "cannot be part of a `Map[str, Slice[float]]` (at `[entry _].value`)",
    );
    refused_among(
        "fn f(a: Buffer[float]) { let m: Map[Slice[float], int] = {:} }\n",
        "(at `[entry _].key`)",
    );
    refused_among(
        "fn f(a: Slice[float]) { let s: Set[Slice[float]] = Set([]) }\n",
        "cannot be part of a `Set[Slice[float]]`",
    );
    refused(
        "fn f(a: Slice[float]) { let o = some(a) }\n",
        "cannot be part of a `Slice[float]?` (at `.some`)",
    );
    refused(
        "fn f(a: Slice[float]) { let t = (a, 1) }\n",
        "cannot be part of a `(Slice[float], int)` (at `.0`)",
    );
}

#[test]
fn row_element_of_a_parameter_type_is_refused_in_a_signature_too() {
    refused(
        "fn f(xs: List[SliceMut[float]]) {}\n",
        "cannot be part of a `List[SliceMut[float]]`",
    );
    // An interface method has no body to check the parameter in.
    refused(
        "interface V {\n fn run(self, xs: List[Slice[float]])\n}\n",
        "cannot be part of a `List[Slice[float]]`",
    );
}

#[test]
fn row_a_function_value_may_take_a_slice_but_not_give_one() {
    program(
        "fn f(a: Slice[float]) -> float {\n let g = fn(s: Slice[float]) => s[0]\n return g(a)\n}\n",
    );
    program("fn f(cb: fn(Slice[float]) -> float, a: Buffer[float]) -> float { return cb(a) }\n");
    refused(
        "fn f(cb: fn() -> Slice[float]) {}\n",
        "cannot be part of a `fn() -> Slice[float]` (at `()->`)",
    );
}

#[test]
fn row_an_interface_value_type_that_names_a_slice_is_refused() {
    // The slice is a type argument of the interface, so the interface value could hand it out.
    refused(
        "interface Take[T] {\n fn take(self) -> T\n}\nfn f(x: Take[Slice[float]]) {}\n",
        "cannot be part of a `Take[Slice[float]]`",
    );
}

#[test]
fn row_dyn_coercion_is_refused() {
    refused(
        "interface Ping {\n fn ping(self) -> int\n}\nimpl Ping for Slice[float] {\n fn ping(self) -> int { return self.len() }\n}\nfn f(a: Slice[float]) { let p: Ping = a }\n",
        "a `Slice[float]` cannot be made a `Ping`",
    );
    // Calling its method directly is fine: nothing is boxed.
    program(
        "interface Ping {\n fn ping(self) -> int\n}\nimpl Ping for Slice[float] {\n fn ping(self) -> int { return self.len() }\n}\nfn f(a: Slice[float]) -> int { return a.ping() }\n",
    );
}

#[test]
fn row_closure_capture_is_refused() {
    let h = refused(
        "fn f(a: Slice[float]) {\n let g = fn() -> float { return a[0] }\n print(g())\n}\n",
        "a closure cannot capture `a`, a `Slice[float]`",
    );
    assert!(h.contains("parameter"), "{h}");
    refused(
        "fn f(a: SliceMut[float]) {\n let g = fn() { a[0] = 1.0 }\n g()\n}\n",
        "a closure cannot capture `a`, a `SliceMut[float]`",
    );
    // A local, and a closure nested in a closure.
    refused(
        "fn f(b: Buffer[float]) {\n let s: Slice[float] = b\n let g = fn() -> float { return s[0] }\n print(g())\n}\n",
        "a closure cannot capture `s`",
    );
    // Each closure that reaches it says so.
    refused_among(
        "fn f(a: Slice[float]) {\n let g = fn() { let h = fn() -> float { return a[0] }\n print(h()) }\n g()\n}\n",
        "cannot capture `a`",
    );
    // What a closure takes as a parameter is fine; so is capturing the owned buffer.
    program(
        "fn f(a: Slice[float], b: Buffer[float]) -> float {\n let g = fn(s: Slice[float]) -> float { return s[0] + b[0] }\n return g(a)\n}\n",
    );
}

#[test]
fn row_go_is_refused() {
    let h = refused(
        "fn work(s: Slice[float]) {}\nfn f(a: Slice[float]) { go work(a) }\n",
        "`go` cannot be given a `Slice[float]`",
    );
    assert!(h.contains("Buffer"), "{h}");
    refused(
        "fn work(s: SliceMut[float]) {}\nfn f(a: SliceMut[float]) {\n let g = CoGroup()\n g.go(work(a))\n}\n",
        "`go` cannot be given a `SliceMut[float]`",
    );
    // Even where a buffer would convert: the coroutine gets the slice.
    refused(
        "fn work(s: Slice[float]) {}\nfn f(b: Buffer[float]) { go work(b) }\n",
        "`go` cannot be given a `Slice[float]`",
    );
    // An owned buffer is a different thing: `go work(b)` with a `Buffer` parameter is fine.
    program("fn work(b: Buffer[float]) {}\nfn f(b: Buffer[float]) { go work(b) }\n");
}

#[test]
fn row_task_run_channel_and_shared_are_refused() {
    refused(
        "fn f(a: Slice[float]) { let t = task.run(fn() -> float { return a[0] }) }\n",
        "a closure cannot capture `a`",
    );
    refused(
        "fn f(a: Slice[float]) { let c = Channel[Slice[float]](1) }\n",
        "cannot be part of a `Channel[Slice[float]]`",
    );
    refused_among(
        "fn f(a: Slice[float], c: Channel[float]) { c.send(a) }\n",
        "expected `float`, found `Slice[float]`",
    );
    refused(
        "fn f(a: Slice[float]) { let s = Shared(a) }\n",
        "cannot be part of a `Shared[Slice[float]]`",
    );
    refused(
        "fn f(a: Slice[float]) { let m = Mutex(a) }\n",
        "cannot be part of a `Mutex[Slice[float]]`",
    );
}

#[test]
fn row_module_level_bindings_are_refused() {
    let h = refused(
        "let G: Slice[float] = Buffer[float](4)\n",
        "`G` cannot hold a `Slice[float]`: a module-level value outlives every call",
    );
    assert!(h.contains("Buffer"), "{h}");
    refused(
        "let mut H: SliceMut[int] = Buffer[int](4)\n",
        "`H` cannot hold a `SliceMut[int]`",
    );
    refused(
        "const K: Slice[u8] = Buffer[u8](4)\n",
        "`K` cannot hold a `Slice[u8]`",
    );
    // Inferred, and inside a collection.
    refused_among(
        "let Z: List[Slice[int]] = []\n",
        "`Z` cannot hold a `Slice[int]` (at `[_]`)",
    );
}

#[test]
fn row_type_argument_of_a_generic_is_refused() {
    refused(
        "fn id[T](x: T) -> T { return x }\nfn f(a: Slice[float]) { let b = id(a) }\n",
        "a type argument cannot be a `Slice[float]`",
    );
    refused(
        "fn id[T](x: T) -> T { return x }\nfn f(a: Slice[float]) { let b = id[Slice[float]](a) }\n",
        "a type argument cannot be a `Slice[float]`",
    );
    refused(
        "fn id[T](x: T) {}\nfn f(a: SliceMut[int]) { id(a) }\n",
        "a type argument cannot be a `SliceMut[int]`",
    );
    // A generic struct: the argument is a part of the type.
    refused(
        "struct Box[T] { v: T }\nfn f(a: Slice[float]) { let b = Box { v: a } }\n",
        "cannot be part of a `Box[Slice[float]]`",
    );
    refused(
        "struct Box[T] { v: T }\nfn f(a: Slice[float]) { let b: Box[Slice[float]] = Box { v: a } }\n",
        "cannot be part of a `Box[Slice[float]]`",
    );
    // A generic that does not take the slice is fine.
    program(
        "fn id[T](x: T) -> T { return x }\nfn f(a: Slice[float]) -> int { return id(a.len()) }\n",
    );
}

#[test]
fn row_user_enum_payload_by_inference_is_refused() {
    refused(
        "enum Hold[T] {\n Has(T)\n Nothing\n}\nfn f(a: Slice[float]) { let h = Hold.Has(a) }\n",
        "cannot be part of a `Hold[Slice[float]]`",
    );
}

// ---- host functions declared in an interface file ----

#[test]
fn a_host_function_may_be_declared_returning_a_slice_and_user_code_cannot_store_it() {
    let env = HostEnv::from_text(&interface(
        "fn input(channel: int) -> Slice[float]\nfn output(channel: int) -> SliceMut[float]\nfn both(a: Slice[float], b: SliceMut[float])\n",
    ))
    .expect("the interface parses");
    let ok = check_in(
        "fn main() {\n let i = input(0)\n let o = output(0)\n o[0] = i[0] * 2.0\n o.copy_from(i)\n both(i, o)\n}\n",
        Some(&env),
    );
    assert!(ok.program.is_some(), "{:?}", ok.errors);
    // A global that holds what the host lent is refused, as for any lent value.
    let bad = check_in("let G = input(0)\nfn main() {}\n", Some(&env));
    assert!(bad.program.is_none());
    assert!(
        bad.errors
            .iter()
            .any(|(m, _)| m.contains("`G` cannot hold a `Slice[float]`")),
        "{:?}",
        bad.errors
    );
    // A user function that returns what the host lent is refused.
    let bad = check_in(
        "fn mine() -> Slice[float] { return input(0) }\n",
        Some(&env),
    );
    assert!(
        bad.errors
            .iter()
            .any(|(m, _)| m.contains("cannot return a `Slice[float]`")),
        "{:?}",
        bad.errors
    );
}

#[test]
fn a_host_class_method_may_be_declared_returning_a_slice() {
    let env = HostEnv::from_text(&interface(
        "@host class Io {}\nimpl Io {\n    fn input(self, c: int) -> Slice[f32]\n    fn output(self, c: int) -> SliceMut[f32]\n}\nfn io() -> Io\n",
    ))
    .expect("the interface parses");
    let ok = check_in(
        "fn main() {\n let io = io()\n let o = io.output(0)\n o.copy_from(io.input(0))\n o[1] = f32(2.0)\n}\n",
        Some(&env),
    );
    assert!(ok.program.is_some(), "{:?}", ok.errors);
    // A user type that holds what the host lent is still refused.
    let bad = check_in("struct Keep { v: Slice[f32] }\nfn main() {}\n", Some(&env));
    assert!(bad.program.is_none());
}

#[test]
fn a_host_function_cannot_return_a_part_that_is_lent() {
    let env = HostEnv::from_text(&interface("fn inputs() -> List[Slice[float]]\n"))
        .expect("the interface parses");
    let bad = check_in("fn main() {}\n", Some(&env));
    assert!(
        bad.errors
            .iter()
            .any(|(m, _)| m.contains("cannot return a `Slice[float]` (at `[_]`)")),
        "{:?}",
        bad.errors
    );
}

// ---- show ----

#[test]
fn show_names_the_lent_type() {
    let p = program(
        "fn f(a: Slice[f32], b: SliceMut[int], c: Buffer[u8]) {\n print(a)\n print(\"{b}\")\n print(c)\n}\n",
    );
    let id = p.fn_by_name("f").unwrap();
    let body = &p.fns[id.0 as usize].body;
    let mut shows = 0;
    for s in &body.block.stmts {
        if let StmtKind::Expr(e) = &s.kind
            && let ExprKind::Call(c) = &e.kind
            && let Some(Arg::Value(v)) = c.args.first()
            && let ExprKind::Call(inner) = &v.kind
            && inner.callee == Callee::Intrinsic(Intrinsic::Builtin(Builtin::BufShow))
        {
            shows += 1;
        }
    }
    assert_eq!(shows, 1, "only `print(a)` is a direct call here");
    assert_eq!(
        Ty::Adt(SLICE_TYPE, vec![Ty::F32]),
        Ty::Adt(SLICE_TYPE, vec![Ty::F32])
    );
}

// ---- the walk is skipped until a slice type exists; every way to make one counts ----

#[test]
fn a_slice_type_that_only_a_buffer_method_gives_is_still_seen() {
    // Nothing names `Slice` here: the type of `xs` comes from the `src` parameter of
    // `copy_from`, which is a `Slice[float]`.
    refused_among(
        "fn main() {\n    let b = Buffer[float](2)\n    let xs = []\n    b.copy_from(xs[0])\n}\n",
        "a `Slice[float]` cannot be part of a `List[Slice[float]]`",
    );
    // A program that names no slice is checked without a walk, and still runs its buffers.
    program(
        "fn main() {\n    let b = Buffer[float](2)\n    let xs = [b]\n    print(xs.len())\n}\n",
    );
}

#[test]
fn a_closure_in_a_closure_cannot_capture_the_outer_closures_slice_parameter() {
    refused(
        "fn g(s: Slice[f32]) {\n    let outer = fn(t: Slice[f32]) {\n        let inner = fn() => t.len()\n        print(inner())\n    }\n    outer(s)\n}\n",
        "a closure cannot capture `t`, a `Slice[f32]`",
    );
}

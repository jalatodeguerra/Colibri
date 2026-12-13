//! Checking against a host interface (EMBEDDING §4, §5).

use colibri_check::hir::{Callee, ExprKind, HostFnId, Program, StmtKind};
use colibri_check::host::{body_hash, header_line};
use colibri_check::{HostEnv, Ty};
use colibri_syntax::{FileId, parse_file};

/// The id of the first host type: the ids below it are the prelude's.
const FIRST: usize = colibri_check::types::FIRST_USER_TYPE as usize;

fn interface(body: &str) -> String {
    let caps: Vec<String> = ["fs"].iter().map(|s| s.to_string()).collect();
    format!("{}\n{body}", header_line("host", &body_hash(body), &caps))
}

const BODY: &str = "struct Vec3 { x: f32, y: f32, z: f32 }\n\
@positional fn spawn(a: f32, b: f32) -> Vec3\n\
fn named(count: int) -> int\n\
@requires(fs) fn read_save(path: str) -> Result[str]\n";

fn env() -> HostEnv {
    HostEnv::from_text(&interface(BODY)).expect("the interface parses")
}

fn check(src: &str, env: &HostEnv) -> (Option<Program>, Vec<String>) {
    let (ast, diags) = parse_file(FileId(0), src);
    assert!(diags.is_empty(), "{diags:?}");
    let checked = colibri_check::check_with_host(&ast, env, 1 << 20);
    let messages = checked
        .diagnostics
        .iter()
        .filter(|d| d.is_error())
        .map(|d| d.message.clone())
        .collect();
    (checked.program, messages)
}

#[test]
fn host_calls_lower_to_host_callees_in_interface_order() {
    let (program, errors) = check(
        "fn f() -> int {\n    let v = spawn(1.0, 2.0)\n    return named(count: 3) + int(v.x)\n}\n",
        &env(),
    );
    assert!(errors.is_empty(), "{errors:?}");
    let p = program.expect("checks");
    assert_eq!(p.host_fns.len(), 3);
    assert_eq!(p.host_fns[0].name, "spawn");
    assert_eq!(p.host_fns[2].requires.as_deref(), Some("fs"));
    assert_eq!(p.host_types, 1);
    assert_eq!(p.types[FIRST].name, "Vec3");
    // `fn_by_name` finds scripts' functions, not host stubs.
    assert!(p.fn_by_name("spawn").is_none());
    let f = p.fn_by_name("f").unwrap();
    let body = &p.fns[f.0 as usize].body;
    let StmtKind::Let { init, .. } = &body.block.stmts[0].kind else {
        panic!("a let");
    };
    let ExprKind::Call(call) = &init.kind else {
        panic!("a call");
    };
    assert_eq!(call.callee, Callee::Host(HostFnId(0)));
    assert!(matches!(&init.ty, Ty::Adt(id, _) if id.0 == FIRST as u32));
}

#[test]
fn positional_host_functions_reject_named_arguments() {
    let (_, errors) = check("let v = spawn(a: 1.0, b: 2.0)\n", &env());
    assert_eq!(errors, ["`spawn` takes positional arguments only"]);
}

#[test]
fn a_script_cannot_redefine_a_host_name() {
    let (_, errors) = check("fn named(count: int) -> int => count\n", &env());
    assert_eq!(
        errors,
        ["`named` is a host function and cannot be redefined"]
    );
    let (_, errors) = check("struct Vec3 { q: int }\n", &env());
    assert!(
        errors[0].contains("`Vec3` is defined more than once"),
        "{errors:?}"
    );
}

#[test]
fn host_functions_are_not_values() {
    let (_, errors) = check("let f = named\n", &env());
    assert_eq!(
        errors,
        ["the host function `named` cannot be used as a value"]
    );
}

#[test]
fn an_ungranted_capability_is_an_error_at_the_use_site() {
    let (_, errors) = check("let s = read_save(\"x\")\n", &env());
    assert_eq!(
        errors,
        ["`read_save` needs the `fs` capability, which this host did not grant"]
    );
    let mut granted = env();
    granted.grant("fs");
    let (program, errors) = check("let s = read_save(\"x\")\n", &granted);
    assert!(errors.is_empty() && program.is_some(), "{errors:?}");
    let mut all = env();
    all.grant_all();
    assert!(check("let s = read_save(\"x\")\n", &all).0.is_some());
}

#[test]
fn extern_blocks_need_the_ffi_capability() {
    let src = "extern \"C\" {\n    fn abs(x: int) -> int\n}\n";
    let (_, errors) = check(src, &HostEnv::new());
    assert_eq!(
        errors,
        ["`extern` blocks need the `ffi` capability, which this host did not grant"]
    );
    let mut ffi = HostEnv::new();
    ffi.grant("ffi");
    let (program, errors) = check(src, &ffi);
    assert!(errors.is_empty(), "{errors:?}");
    // The extern function is a host function with a C signature (ARCHITECTURE "C FFI as built").
    let program = program.expect("checks");
    assert_eq!(program.host_fns.len(), 1);
    let ext = program.host_fns[0]
        .ext
        .as_ref()
        .expect("an extern function");
    assert_eq!(ext.symbol, "abs");
    assert_eq!(ext.lib, None);
}

#[test]
fn host_value_types_are_ordinary_structs() {
    let (program, errors) = check(
        "let v = Vec3 { x: 1.0, y: 2.0, z: 3.0 }\nlet w = v\nprint(w.x)\n",
        &env(),
    );
    assert!(errors.is_empty() && program.is_some(), "{errors:?}");
}

#[test]
fn unknown_types_in_an_interface_do_not_crash_the_checker() {
    let body = "fn f(a: Nope) -> int\n";
    let env = HostEnv::from_text(&interface(body)).unwrap();
    let (_, errors) = check("print(1)\n", &env);
    assert_eq!(errors, ["in the host interface: unknown type `Nope`"]);
}

const CLASSES: &str = "struct Vec3 { x: f32, y: f32, z: f32 }\n\
@host class World {}\n\
impl World {\n    fn new(gravity: Vec3) -> World\n    fn step(self, dt: f32)\n    fn position(self, body: Body) -> Vec3\n    @requires(fs) fn save(self, path: str)\n}\n\
@host class Body {}\n\
fn spawn_body(x: f32) -> Body\n";

fn classes() -> HostEnv {
    HostEnv::from_text(&interface(CLASSES)).expect("the interface parses")
}

#[test]
fn host_classes_are_declared_before_user_types_with_stable_ids() {
    use colibri_check::hir::TypeDefKind;
    let (program, errors) = check(
        "class Mine { n: int }\nstruct Plain { n: int }\n",
        &classes(),
    );
    assert!(errors.is_empty(), "{errors:?}");
    let p = program.expect("checks");
    // Vec3, World, Body come from the host, then the script's own.
    assert_eq!(p.host_types, 3);
    let names: Vec<&str> = p.types[FIRST..].iter().map(|t| t.name.as_str()).collect();
    assert_eq!(names, ["Vec3", "World", "Body", "Mine", "Plain"]);
    assert!(matches!(p.types[FIRST + 1].kind, TypeDefKind::HostClass));
    assert!(matches!(p.types[FIRST + 2].kind, TypeDefKind::HostClass));
    assert!(matches!(p.types[FIRST + 3].kind, TypeDefKind::Class { .. }));
}

#[test]
fn host_methods_lower_to_host_callees_with_the_receiver_first() {
    let (program, errors) = check(
        "fn f(w: World, b: Body) -> Vec3 {\n    w.step(0.5)\n    let g = Vec3 { x: 0.0, y: 0.0, z: 0.0 }\n    let other = World.new(g)\n    other.step(dt: 1.0)\n    return w.position(b)\n}\n",
        &classes(),
    );
    assert!(errors.is_empty(), "{errors:?}");
    let p = program.expect("checks");
    // Declaration order of the interface: `new`, `step`, `position`, `save`, `spawn_body`.
    let names: Vec<&str> = p.host_fns.iter().map(|h| h.name.as_str()).collect();
    assert_eq!(
        names,
        [
            "World.new",
            "World.step",
            "World.position",
            "World.save",
            "spawn_body"
        ]
    );
    let f = p.fn_by_name("f").unwrap();
    let body = &p.fns[f.0 as usize].body;
    let StmtKind::Expr(first) = &body.block.stmts[0].kind else {
        panic!("a statement");
    };
    let ExprKind::Call(call) = &first.kind else {
        panic!("a call");
    };
    assert_eq!(call.callee, Callee::Host(HostFnId(1)));
    // The receiver is the first argument; `dt` follows.
    assert_eq!(call.args.len(), 2);
}

#[test]
fn a_host_class_has_alive_but_no_fields_literals_clone_or_weak_references() {
    let (program, errors) = check("fn f(w: World) -> bool => w.alive()\n", &classes());
    assert!(errors.is_empty() && program.is_some(), "{errors:?}");
    for (src, wanted) in [
        ("fn f(w: World) {\n    w.clone()\n}\n", "cannot be cloned"),
        ("fn f(w: World) -> int => w.gravity\n", "has no fields"),
        ("fn f() {\n    World {}\n}\n", "cannot be built"),
        (
            "fn f(w: World) {\n    w.alive(1)\n}\n",
            "`alive` takes no arguments",
        ),
        (
            "fn f(w: World) {\n    w.explode()\n}\n",
            "`World` has no method `explode`",
        ),
        (
            "fn f(w: World) {\n    w.step(\"x\")\n}\n",
            "expected `f32`, found `str`",
        ),
    ] {
        let (_, errors) = check(src, &classes());
        assert!(
            errors.iter().any(|e| e.contains(wanted)),
            "wanted `{wanted}` for {src:?}: {errors:?}"
        );
    }
}

#[test]
fn a_host_method_with_a_capability_needs_it_at_the_use_site() {
    let (_, errors) = check("fn f(w: World) {\n    w.save(\"x\")\n}\n", &classes());
    assert_eq!(
        errors,
        ["`World.save` needs the `fs` capability, which this host did not grant"]
    );
    let mut granted = classes();
    granted.grant("fs");
    let (program, errors) = check("fn f(w: World) {\n    w.save(\"x\")\n}\n", &granted);
    assert!(errors.is_empty() && program.is_some(), "{errors:?}");
}

#[test]
fn host_classes_compare_by_identity_and_key_maps() {
    let (program, errors) = check(
        "fn f(a: World, b: World) -> bool {\n    let m: Map[World, int] = {a: 1}\n    return a == b || a is b || m.len() == 1\n}\n",
        &classes(),
    );
    assert!(errors.is_empty() && program.is_some(), "{errors:?}");
    // A script may add methods of its own to a host class.
    let (program, errors) = check(
        "impl World {\n    fn twice(self) {\n        self.step(1.0)\n        self.step(1.0)\n    }\n}\n",
        &classes(),
    );
    assert!(errors.is_empty() && program.is_some(), "{errors:?}");
}

#[test]
fn interface_text_can_name_bytes_and_bytes_builder() {
    let body =
        "fn fill(out: BytesBuilder, data: Bytes) -> Result[Bytes]\nfn size(data: Bytes) -> int\n";
    let env = HostEnv::from_text(&interface(body)).expect("the interface parses");
    let (program, errors) = check(
        "fn f() -> int {\n    let b = BytesBuilder()\n    let r = fill(b, Bytes([1, 2]))\n    return size(b.to_bytes()) + r.expect(\"filled\").len()\n}\n",
        &env,
    );
    assert!(errors.is_empty(), "{errors:?}");
    assert!(program.is_some());
}

/// Attributes in interface text, at every position: the known ones where they apply, and a
/// clear refusal anywhere else (never silently ignored).
#[test]
fn host_interface_attributes_are_accepted_or_refused_at_every_position() {
    // (attribute, program with `{A}`, accepted)
    let cases: &[(&str, &str, bool)] = &[
        ("deprecated(\"old\")", "{A} fn f() -> int", true),
        ("requires(fs)", "{A} fn f() -> int", true),
        ("positional", "{A} fn f(a: int) -> int", true),
        ("when(true)", "{A} fn f() -> int", false),
        ("foo", "{A} fn f() -> int", false),
        ("deprecated(\"old\")", "{A} struct S { x: int }", true),
        ("host", "{A} struct S { x: int }", false),
        ("deprecated(\"old\")", "struct S { {A} x: int }", true),
        ("when(true)", "struct S { {A} x: int }", false),
        ("foo", "struct S { {A} x: int }", false),
        ("rename(\"k\")", "struct S { {A} x: int }", false),
        ("host", "{A} class C {}", true),
        ("deprecated(\"old\")", "@host {A} class C {}", true),
        ("foo", "@host class C {}\nimpl C { {A} fn m(self) }", false),
        (
            "requires(fs)",
            "@host class C {}\nimpl C { {A} fn m(self) }",
            true,
        ),
        (
            "deprecated(\"old\")",
            "@host class C {}\nimpl C { {A} fn m(self) }",
            true,
        ),
        (
            "when(true)",
            "@host class C {}\nimpl C { {A} fn m(self) }",
            false,
        ),
        (
            "deprecated(\"old\")",
            "@host class C {}\n{A} impl C { fn m(self) }",
            false,
        ),
        ("module", "{A} enum E { A, B }", true),
        ("deprecated(\"old\")", "{A} enum E { A, B }", true),
        ("foo", "{A} enum E { A, B }", false),
        ("deprecated(\"old\")", "{A} const K: int = 1", true),
        (
            "deprecated(\"old\")",
            "struct P { x: int }\n{A} type Q = P",
            true,
        ),
        ("foo", "struct P { x: int }\n{A} type Q = P", false),
        ("foo", "{A} const K: int = 1", false),
    ];
    for (attr, body, accepted) in cases {
        let body = body.replace("{A}", &format!("@{attr}"));
        let parsed = HostEnv::from_text(&interface(&format!("{body}\n")));
        assert_eq!(
            parsed.is_ok(),
            *accepted,
            "@{attr} in `{body}`: {:?}",
            parsed.err()
        );
    }
}

#[test]
fn a_deprecated_alias_in_an_interface_warns_where_it_is_used() {
    let env = HostEnv::from_text(&interface(
        "struct P { x: int }\n@deprecated(\"use P\") type Q = P\nfn make() -> P\n",
    ))
    .expect("the interface parses");
    let (ast, diags) = parse_file(FileId(0), "fn f(q: Q) -> int => q.x\n");
    assert!(diags.is_empty(), "{diags:?}");
    let checked = colibri_check::check_with_host(&ast, &env, 1 << 20);
    let warnings: Vec<String> = checked
        .diagnostics
        .iter()
        .filter(|d| !d.is_error())
        .map(|d| d.message.clone())
        .collect();
    assert!(checked.program.is_some(), "{:?}", checked.diagnostics);
    assert!(
        warnings.iter().any(|w| w == "`Q` is deprecated: use P"),
        "{warnings:?}"
    );
}

#[test]
fn doc_comments_in_interfaces_are_accepted_round_trip_and_do_not_change_abi_hash() {
    let plain_body = "\
const LIMIT: int = 10
struct Vec2 { x: f32, y: f32 }
impl Vec2 {
    fn new(x: f32, y: f32) -> Vec2
    fn len(self) -> f32
}
enum Mode { Fast, Safe }
@host class World {}
impl World {
    @requires(fs) fn save(self, path: str)
}
@positional fn spawn(a: f32) -> Vec2
";
    let documented_body = "\
/// Maximum item count.
const LIMIT: int = 10
/// A 2D vector.
///
/// Used by physics.
struct Vec2 { x: f32, y: f32 }
impl Vec2 {
    /// Constructs a vector.
    fn new(x: f32, y: f32) -> Vec2
    /// Euclidean length.
    fn len(self) -> f32
}
/// Simulation mode.
enum Mode { Fast, Safe }
/// Physics world.
@host class World {}
impl World {
    /// Saves the world to disk.
    @requires(fs) fn save(self, path: str)
}
/// Spawns a vector.
@positional fn spawn(a: f32) -> Vec2
";
    let edited_doc_body = documented_body.replace("Euclidean length.", "Updated doc line.");

    assert_eq!(body_hash(plain_body), body_hash(documented_body));
    assert_eq!(body_hash(plain_body), body_hash(&edited_doc_body));

    let doc_text = format!(
        "{}\n{}\n{documented_body}",
        colibri_check::host::GENERATED,
        header_line("host", &body_hash(plain_body), &["fs".to_string()])
    );
    let env = HostEnv::from_text(&doc_text).expect("documented interface parses");
    assert_eq!(env.canonical_texts(), [doc_text]);

    // Ordinary `//` (and `////`) comments in the body still affect the hash.
    assert_ne!(
        body_hash(plain_body),
        body_hash(&format!("//// note\n{plain_body}"))
    );
}

#[test]
fn value_struct_impl_methods_in_interface_typecheck_and_lower_to_host_callees() {
    let body = "\
struct Vec3 { x: f32, y: f32, z: f32 }
impl Vec3 {
    fn new(x: f32, y: f32, z: f32) -> Vec3
    fn dot(self, other: Vec3) -> f32
    fn scaled(self, factor: f32) -> Vec3
}
";
    let env = HostEnv::from_text(&interface(body)).expect("value struct impl parses");
    let (program, errors) = check(
        "fn f() -> f32 {\n    let a = Vec3.new(1.0, 2.0, 3.0)\n    let b = a.scaled(2.0)\n    return a.dot(other: b)\n}\n",
        &env,
    );
    assert!(errors.is_empty(), "{errors:?}");
    let p = program.expect("checks");
    let names: Vec<&str> = p.host_fns.iter().map(|h| h.name.as_str()).collect();
    assert_eq!(names, ["Vec3.new", "Vec3.dot", "Vec3.scaled"]);

    let f = p.fn_by_name("f").unwrap();
    let body_hir = &p.fns[f.0 as usize].body;
    let StmtKind::Let { init, .. } = &body_hir.block.stmts[1].kind else {
        panic!("expected let");
    };
    let ExprKind::Call(call) = &init.kind else {
        panic!("expected call");
    };
    assert_eq!(call.callee, Callee::Host(HostFnId(2)));
    assert_eq!(call.args.len(), 2);

    // `mut self` is rejected on host value struct methods in `.cbi`.
    let bad_mut = HostEnv::from_text(&interface(
        "struct V { x: f32 }\nimpl V {\n    fn bump(mut self)\n}\n",
    ));
    assert!(bad_mut.is_err());

    // `impl` on an undeclared type is rejected.
    let bad_missing = HostEnv::from_text(&interface("impl Missing {\n    fn f()\n}\n"));
    assert!(bad_missing.is_err());
}

#[test]
fn default_parameter_values_in_interface_round_trip_and_check_calls() {
    let body = "\
struct V { x: int }
impl V {
    fn make(x: int = 10) -> V
    fn add(self, delta: int = -2) -> int
}
fn greet(name: str = \"world\", excited: bool = false, scale: float = 1.5, tag: Option[str] = none) -> str
";
    let full = format!(
        "{}\n{}\n{body}",
        colibri_check::host::GENERATED,
        header_line("host", &body_hash(body), &[])
    );
    let env = HostEnv::from_text(&full).expect("interface with defaults parses");
    assert_eq!(env.canonical_texts(), [full]);

    let (program, errors) = check(
        "fn f() -> int {\n    let v = V.make()\n    let _s = greet()\n    let _s2 = greet(excited: true)\n    return v.add()\n}\n",
        &env,
    );
    assert!(errors.is_empty(), "{errors:?}");
    let p = program.expect("checks");
    assert_eq!(p.host_fns.len(), 3);

    // Non-literal default expressions are refused in `.cbi`.
    for bad in [
        "fn f(a: int = 1 + 2)\n",
        "fn f(a: str = \"hi {1}\")\n",
        "fn f(a: float = 1e300)\n",
    ] {
        let err = HostEnv::from_text(&interface(bad)).unwrap_err();
        assert!(err.contains("must be a literal"), "{bad}: {err}");
    }
}

#[test]
fn struct_field_defaults_in_interface_round_trip_and_check_literals() {
    let body = "\
struct Config { host: str, port: int = 8080, offset: int = -4, scale: float = 1.5, bias: float = -0.25, tls: bool = false, tag: Option[str] = none }
";
    let full = format!(
        "{}\n{}\n{body}",
        colibri_check::host::GENERATED,
        header_line("host", &body_hash(body), &[])
    );
    let env = HostEnv::from_text(&full).expect("interface with struct defaults parses");
    assert_eq!(env.canonical_texts(), [full]);

    let changed = "struct Config { host: str, port: int = 9090, offset: int = -4, scale: float = 1.5, bias: float = -0.25, tls: bool = false, tag: Option[str] = none }\n";
    assert_ne!(body_hash(body), body_hash(changed));

    let (program, errors) = check(
        "fn f() -> int {\n    let a = Config { host: \"localhost\" }\n    let b = Config { host: \"api\", port: 443, tls: true }\n    return a.port + b.port + a.offset\n}\n",
        &env,
    );
    assert!(errors.is_empty(), "{errors:?}");
    assert!(program.is_some());

    // Non-literal field defaults are refused in `.cbi`.
    for bad in [
        "struct S { x: int = 1 + 2 }\n",
        "struct S { x: str = \"hi {1}\" }\n",
        "struct S { x: float = 1e300 }\n",
    ] {
        let err = HostEnv::from_text(&interface(bad)).unwrap_err();
        assert!(err.contains("must be a literal"), "{bad}: {err}");
    }

    // Type-mismatched field defaults are reported in the host interface.
    let bad_ty = HostEnv::from_text(&interface("struct S { x: int = \"bad\" }\n")).unwrap();
    let (_, errors) = check("fn f() -> int => 1\n", &bad_ty);
    assert!(
        errors.iter().any(|e| e.contains("in the host interface:")),
        "{errors:?}"
    );
}

#[test]
fn data_carrying_enums_in_interface_round_trip_and_check_matching() {
    let body = "\
enum Action { Idle, Move(int, int), Resize(w: int, h: int) }
fn handle(a: Action) -> Action
";
    let full = format!(
        "{}\n{}\n{body}",
        colibri_check::host::GENERATED,
        header_line("host", &body_hash(body), &[])
    );
    let env = HostEnv::from_text(&full).expect("interface with data-carrying enum parses");
    assert_eq!(env.canonical_texts(), [full]);

    let (program, errors) = check(
        r#"
fn step(a: Action) -> int {
    return match a {
        Action.Idle => 0,
        Action.Move(dx, dy) => dx + dy,
        Action.Resize(w: width, h: height) => width * height,
    }
}
fn main() {
    let a = handle(Action.Move(2, 3))
    let b = Action.Resize(h: 4, w: 5)
    let _c = Action.Idle
    print(step(a) + step(b))
}
"#,
        &env,
    );
    assert!(errors.is_empty(), "{errors:?}");
    assert!(program.is_some());

    // Exhaustiveness checking knows about all host enum variants.
    let (_, errors) = check(
        "fn bad(a: Action) -> int => match a { Action.Idle => 0 }\n",
        &env,
    );
    assert!(
        errors
            .iter()
            .any(|e| e.contains("Move") || e.contains("Resize")),
        "{errors:?}"
    );

    // `@module` enums cannot carry payloads, and empty `()` payloads are rejected.
    let mod_err = HostEnv::from_text(&interface("@module enum Error { Bad(int) }\n")).unwrap_err();
    assert!(
        mod_err.contains("cannot carry variant payloads"),
        "{mod_err}"
    );
    let empty_err = HostEnv::from_text(&interface("enum E { Empty() }\n")).unwrap_err();
    assert!(empty_err.contains("at least one field"), "{empty_err}");
}

#[test]
fn shared_host_classes_round_trip_and_reject_invalid_host_args() {
    let body = "\
@host class Plain {}\n\
@host(shared) class SharedPattern {}\n\
impl SharedPattern {\n    fn compile(s: str) -> SharedPattern\n    fn matches(self, text: str) -> bool\n}\n\
";
    let full = format!(
        "{}\n{}\n{body}",
        colibri_check::host::GENERATED,
        header_line("host", &body_hash(body), &[])
    );
    let env = HostEnv::from_text(&full).expect("@host(shared) parses");
    assert_eq!(env.canonical_texts(), [full]);

    // Plain `@host class` keeps the exact same ABI hash as before, while `@host(shared)` differs.
    let plain_only = "@host class SharedPattern {}\n";
    let shared_only = "@host(shared) class SharedPattern {}\n";
    assert_ne!(body_hash(plain_only), body_hash(shared_only));

    for bad in [
        "@host(foo) class Bad {}\n",
        "@host(\"shared\") class Bad {}\n",
        "@host(shared, extra) class Bad {}\n",
        "@host @host(shared) class Bad {}\n",
    ] {
        assert!(HostEnv::from_text(&interface(bad)).is_err(), "{bad}");
    }
}

#[test]
fn shared_host_classes_are_sendable_while_plain_host_classes_are_refused() {
    let body = "\
@host class Conn {}\n\
impl Conn {\n    fn open() -> Conn\n}\n\
@host(shared) class Pattern {}\n\
impl Pattern {\n    fn compile(s: str) -> Pattern\n    fn matches(self, text: str) -> bool\n}\n\
struct Bundle { pat: Pattern }\n\
struct BadBundle { conn: Conn }\n\
";
    let env = HostEnv::from_text(&interface(body)).expect("interface parses");

    // Capturing, returning, Channel[Pattern], ch.send without clone, Shared, and Mutex all check.
    let (program, errors) = check(
        r#"
fn main() -> Result[()] {
    let pat = Pattern.compile("abc")
    let t = task.run(fn() -> Pattern {
        let _ok = pat.matches("abcdef")
        return pat
    })
    let back = t.join()?
    let ch = Channel[Pattern]()
    ch.send(back)
    let _recv = ch.recv()
    let ch_struct = Channel[Bundle]()
    ch_struct.send(Bundle { pat: pat })
    let s = Shared(pat)
    let t2 = task.run(fn() => s.get().matches("abc"))
    let _r2 = t2.join()?
    let m = Mutex(pat)
    let _r3 = m.get().matches("abc")
    return ok(())
}
"#,
        &env,
    );
    assert!(errors.is_empty(), "{errors:?}");
    let program = program.expect("checks");
    let pat_def = program
        .types
        .iter()
        .find(|t| t.name == "Pattern")
        .expect("Pattern type");
    assert!(pat_def.is_shared_host_class());
    let conn_def = program
        .types
        .iter()
        .find(|t| t.name == "Conn")
        .expect("Conn type");
    assert!(!conn_def.is_shared_host_class());

    // Plain `@host class Conn` is still refused at every thread boundary.
    for (src, wanted) in [
        (
            "fn main() {\n    let c = Conn.open()\n    let _t = task.run(fn() => c)\n}\n",
            "`closure.c` is a `Conn`, which cannot be sent to another thread",
        ),
        (
            "fn main() {\n    let _t = task.run(fn() => Conn.open())\n}\n",
            "the result of the task is a `Conn`, which cannot be sent to another thread",
        ),
        (
            "fn main() {\n    let _ch = Channel[Conn]()\n}\n",
            "the element type of the channel is a `Conn`, which cannot be sent to another thread",
        ),
        (
            "fn main() {\n    let _s = Shared(Conn.open())\n}\n",
            "the value of a `Shared` is a `Conn`, which cannot be sent to another thread",
        ),
        (
            "fn main() {\n    let _b = Shared(BadBundle { conn: Conn.open() })\n}\n",
            "`BadBundle.conn` is a `Conn`, which cannot be sent to another thread",
        ),
    ] {
        let (_, errors) = check(src, &env);
        assert!(
            errors.iter().any(|e| e.contains(wanted)),
            "wanted `{wanted}` for {src:?}: {errors:?}"
        );
    }
}

/// `std.math` as the standard library registers it, in the part that matters here.
fn math_interface(body: &str) -> String {
    format!("{}\n{body}", header_line("std.math", &body_hash(body), &[]))
}

/// Like `check`, with `std_modules` naming the standard modules the interface text declares.
fn check_std(src: &str, env: &HostEnv, std_modules: &[&str]) -> (Option<Program>, Vec<String>) {
    let (program, messages, _) = check_std_with(src, env, std_modules, false);
    (program, messages)
}

/// [`check_std`], and what an editor gets for the program when `insight` is set.
fn check_std_with(
    src: &str,
    env: &HostEnv,
    std_modules: &[&str],
    insight: bool,
) -> (
    Option<Program>,
    Vec<String>,
    Option<colibri_check::insight::Insight>,
) {
    use colibri_check::package::{ModuleMeta, PackageNode};
    let (ast, diags) = parse_file(FileId(0), src);
    assert!(diags.is_empty(), "{diags:?}");
    // Each `import m` of the file names the host module `std.m`, as the loader would say.
    let imports = ast
        .items
        .iter()
        .filter_map(|top| match top {
            colibri_syntax::ast::TopLevel::Item(item) => match &item.kind {
                colibri_syntax::ast::ItemKind::Import(import) => {
                    let name = format!("std.{}", import.path[0].name);
                    Some((item.id, colibri_check::package::ImportTarget::Host(name)))
                }
                _ => None,
            },
            _ => None,
        })
        .collect();
    let meta = ModuleMeta {
        name: String::new(),
        package: 0,
        entry: true,
        script: false,
        dependency: false,
        ffi: true,
        std: false,
        imports,
        excluded: Vec::new(),
        std_modules: std_modules.iter().map(|s| s.to_string()).collect(),
    };
    let packages = [PackageNode {
        name: String::new(),
    }];
    let inputs = [colibri_check::ModuleInput {
        file: &ast,
        meta: &meta,
    }];
    let (checked, facts) = if insight {
        let (checked, facts) =
            colibri_check::check_modules_with_insight(&inputs, &packages, env, 1 << 20);
        (checked, Some(facts))
    } else {
        (
            colibri_check::check_modules(&inputs, &packages, env, 1 << 20),
            None,
        )
    };
    let messages = checked
        .diagnostics
        .iter()
        .filter(|d| d.is_error())
        .map(|d| d.message.clone())
        .collect();
    (checked.program, messages, facts)
}

fn count(haystack: &str, needle: &str) -> usize {
    haystack.matches(needle).count()
}

/// `@op(name)` on an interface function (real-time design section 4): a call of the function
/// is the VM operation, not a host call, whether written `math.sin(x)` or with a named argument;
/// a function without `@op` stays a host call.
#[test]
fn calls_of_an_op_function_are_the_operation_and_the_others_host_calls() {
    let env = HostEnv::from_text(&math_interface(
        "@op(sin) fn sin(x: float) -> float\n@op(pow) fn pow(x: float, y: float) -> float\n@op(atan2) fn atan2(y: float, x: float) -> float\nfn lerp(a: float, b: float, t: float) -> float\n",
    ))
    .expect("the interface parses");
    let (program, errors) = check_std(
        "import math\nfn f(x: float) -> float {\n    return math.sin(x) + math.pow(x, 2.0) + math.atan2(x: 1.0, y: 2.0) + math.lerp(x, x, x)\n}\n",
        &env,
        &["std.math"],
    );
    assert!(errors.is_empty(), "{errors:?}");
    let p = program.expect("checks");
    // The host functions are all still declared, in interface order, for embedders.
    assert_eq!(p.host_fns.len(), 4);
    let f = p.fn_by_name("f").unwrap();
    let body = format!("{:?}", p.fns[f.0 as usize].body);
    assert_eq!(count(&body, "Intrinsic(Math(Sin))"), 1, "{body}");
    assert_eq!(count(&body, "Intrinsic(Math(Pow))"), 1, "{body}");
    assert_eq!(count(&body, "Intrinsic(Math(Atan2))"), 1, "{body}");
    assert_eq!(count(&body, "Host("), 1, "{body}");
    // A named argument is still bound by name: `x` is the second operand of `atan2`.
    let at = body.find("Math(Atan2)").unwrap();
    let args = &body[at..];
    assert!(
        args.find("Float(1.0)").unwrap() > args.find("Float(2.0)").unwrap(),
        "{args}"
    );
}

#[test]
fn an_op_attribute_is_validated_with_its_function() {
    let accepts = |body: &str| {
        HostEnv::from_text(&math_interface(body)).unwrap_or_else(|e| panic!("{body:?}: {e}"));
    };
    let refuses = |body: &str, header_module: &str, wanted: &str| {
        let text = format!(
            "{}\n{body}",
            header_line(header_module, &body_hash(body), &[])
        );
        let err = HostEnv::from_text(&text).unwrap_err();
        assert!(err.contains(wanted), "{body:?}: {err}");
    };
    for f in colibri_check::hir::MathFn::ALL {
        let params = ["a: float", "b: float"][..f.arity()].join(", ");
        accepts(&format!("@op({0}) fn {0}({params}) -> float\n", f.name()));
    }
    // The name must be an operation of the VM.
    refuses(
        "@op(sine) fn sine(x: float) -> float\n",
        "std.math",
        "no such operation",
    );
    refuses(
        "@op(sqrt) fn sqrt(x: float) -> float\n",
        "std.math",
        "no such operation",
    );
    refuses(
        "@op fn sin(x: float) -> float\n",
        "std.math",
        "takes one operation name",
    );
    refuses(
        "@op(sin, cos) fn sin(x: float) -> float\n",
        "std.math",
        "takes one operation name",
    );
    refuses(
        "@op(\"sin\") fn sin(x: float) -> float\n",
        "std.math",
        "takes one operation name",
    );
    // The signature must be the operation's.
    let sig = "needs the signature";
    refuses(
        "@op(sin) fn sin(x: float, y: float) -> float\n",
        "std.math",
        sig,
    );
    refuses("@op(pow) fn pow(x: float) -> float\n", "std.math", sig);
    refuses("@op(sin) fn sin() -> float\n", "std.math", sig);
    refuses("@op(sin) fn sin(x: int) -> float\n", "std.math", sig);
    refuses("@op(sin) fn sin(x: f32) -> float\n", "std.math", sig);
    refuses("@op(sin) fn sin(x: float) -> int\n", "std.math", sig);
    refuses("@op(sin) fn sin(x: float)\n", "std.math", sig);
    refuses(
        "@op(sin) fn sin(x: float = 1.0) -> float\n",
        "std.math",
        sig,
    );
    refuses("@op(sin) fn sin[T](x: float) -> float\n", "std.math", sig);
    // Only a standard module may say it: the engine owns the operations.
    refuses(
        "@op(sin) fn sin(x: float) -> float\n",
        "physics",
        "standard library",
    );
    refuses(
        "@op(sin) fn sin(x: float) -> float\n",
        "host",
        "standard library",
    );
    // Not on anything but a function.
    refuses(
        "@op(sin) struct S { x: float }\n",
        "std.math",
        "unknown attribute `@op`",
    );
    refuses(
        "@host class C {}\nimpl C {\n    @op(sin) fn sin(self) -> float\n}\n",
        "std.math",
        "unknown attribute `@op`",
    );
}

/// An interface written before the operations existed (no `@op`) still declares the same
/// functions in the same order, and a program checked against it calls them as host functions,
/// which the registered functions answer.
#[test]
fn an_interface_without_op_gives_host_calls_for_the_same_program() {
    let body = "fn sin(x: float) -> float\nfn pow(x: float, y: float) -> float\n";
    let env = HostEnv::from_text(&math_interface(body)).expect("the interface parses");
    let (program, errors) = check_std(
        "import math\nfn f(x: float) -> float {\n    return math.sin(x) + math.pow(x, 2.0) + x.sin()\n}\n",
        &env,
        &["std.math"],
    );
    assert!(errors.is_empty(), "{errors:?}");
    let p = program.expect("checks");
    assert_eq!(p.host_fns.len(), 2);
    assert_eq!(p.host_fns[0].name, "sin");
    assert_eq!(p.host_fns[1].name, "pow");
    let f = p.fn_by_name("f").unwrap();
    let text = format!("{:?}", p.fns[f.0 as usize].body);
    assert_eq!(count(&text, "Host("), 2, "{text}");
    // The method form is the operation whatever the interface says.
    assert_eq!(count(&text, "Intrinsic(Math(Sin))"), 1, "{text}");
}

/// A call of an `@op` function is still a call of that function for an editor: hover and go to
/// definition on `sin` in `math.sin(x)` give its signature, as for a host call.
#[test]
fn an_op_call_still_names_its_function_for_editors() {
    let env = HostEnv::from_text(&math_interface(
        "@op(sin) fn sin(x: float) -> float\n@op(pow) fn pow(x: float, y: float) -> float\nfn lerp(a: float, b: float, t: float) -> float\n",
    ))
    .expect("the interface parses");
    let src = "import math\nfn f(x: float) -> float {\n    return math.sin(x) + math.pow(x, 2.0) + math.lerp(x, x, x)\n}\n";
    let (_, errors, insight) = check_std_with(src, &env, &["std.math"], true);
    assert!(errors.is_empty(), "{errors:?}");
    let insight = insight.unwrap();
    for (word, text) in [
        ("sin", "fn sin(x: float) -> float"),
        ("pow", "fn pow(x: float, y: float) -> float"),
        ("lerp", "fn lerp(a: float, b: float, t: float) -> float"),
    ] {
        let at = src.find(&format!("{word}(")).unwrap() as u32;
        let fact = insight
            .at(FileId(0), at, word)
            .unwrap_or_else(|| panic!("no fact for `{word}`"));
        assert_eq!(fact.text, text, "{word}");
    }
}

/// `go math.sin(x)` starts a coroutine as it did when `sin` was a host call, and so does the
/// method form.
#[test]
fn go_accepts_a_call_of_an_op_function() {
    let env = HostEnv::from_text(&math_interface(
        "@op(sin) fn sin(x: float) -> float\n@op(atan2) fn atan2(y: float, x: float) -> float\n",
    ))
    .expect("the interface parses");
    let (program, errors) = check_std(
        "import math\nfn main() {\n    let a = go math.sin(1.0)\n    let b = go math.atan2(x: 1.0, y: 2.0)\n    let c = go 2.0.pow(0.5)\n    print(a.join() + b.join() + c.join())\n}\n",
        &env,
        &["std.math"],
    );
    assert!(errors.is_empty(), "{errors:?}");
    let p = program.expect("checks");
    let main = p.fn_by_name("main").unwrap();
    let body = format!("{:?}", p.fns[main.0 as usize].body);
    assert_eq!(count(&body, "Intrinsic(Math("), 3, "{body}");
}

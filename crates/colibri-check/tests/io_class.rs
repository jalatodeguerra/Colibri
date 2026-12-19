//! Io classes (real-time design 3.6, core row 21): `@io @host class` and `@io(accessor)` methods in
//! a host interface, the signature each accessor needs, and where an io value may not go.

use colibri_check::hir::{IoAccessor, Program};
use colibri_check::host::{body_hash, header_line};
use colibri_check::{CheckOptions, HostEnv, ModuleInput, package};
use colibri_syntax::{FileId, Severity, parse_file};

/// A host interface made of `body`, or the error of the checker's parse of it.
fn interface(body: &str) -> Result<HostEnv, String> {
    let text = format!("{}\n{body}", header_line("host", &body_hash(body), &[]));
    HostEnv::from_text(&text).map_err(|e| e.to_string())
}

fn host(body: &str) -> HostEnv {
    interface(body).unwrap_or_else(|e| panic!("{e}\n{body}"))
}

/// The errors of checking `src` against `env` and the program, when there is one.
fn check(src: &str, env: &HostEnv) -> (Option<Program>, Vec<String>) {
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
        CheckOptions::default(),
    );
    let errors = checked
        .diagnostics
        .iter()
        .filter(|d| d.severity == Severity::Error)
        .map(|d| match &d.hint {
            Some(h) => format!("{} [{h}]", d.message),
            None => d.message.clone(),
        })
        .collect();
    (checked.program, errors)
}

/// One method of an io class for each accessor, with the signature the accessor needs.
fn full_body() -> String {
    let mut s = String::from("@io @host class Io {}\nimpl Io {\n");
    for a in IoAccessor::ALL {
        s.push_str(&format!(
            "    @io({}) fn {}{}\n",
            a.name(),
            a.name(),
            a.signature_text().replace("fn", "").replace("index", "c")
        ));
    }
    s.push_str("    @realtime fn poke(self, x: int) -> float\n    fn slow(self) -> int\n}\n");
    s
}

#[test]
fn an_io_class_with_every_accessor_is_accepted() {
    let env = host(&full_body());
    let (program, errors) = check(
        "@realtime\nfn f(io: Io) -> int {\n    return io.frames() + io.event_id(0)\n}\n",
        &env,
    );
    assert!(errors.is_empty(), "{errors:?}");
    let p = program.expect("checks");
    let io = p.types.iter().find(|t| t.name == "Io").expect("the class");
    assert!(io.io_class && io.is_host_class());
    // Each method knows its accessor, and an accessor method is realtime without writing it.
    let mut seen = Vec::new();
    for h in &p.host_fns {
        if let Some(a) = h.io {
            assert!(h.realtime, "{}", h.name);
            assert!(h.name.ends_with(a.name()), "{} {a:?}", h.name);
            seen.push(a);
        }
    }
    assert_eq!(seen.len(), IoAccessor::ALL.len());
    let poke = p
        .host_fns
        .iter()
        .find(|h| h.name.ends_with("poke"))
        .unwrap();
    assert!(poke.realtime && poke.io.is_none());
    let slow = p
        .host_fns
        .iter()
        .find(|h| h.name.ends_with("slow"))
        .unwrap();
    assert!(!slow.realtime && slow.io.is_none());
}

#[test]
fn several_methods_may_share_an_accessor() {
    let env = host(
        "@io @host class Io {}\nimpl Io {\n    @io(event_id) fn key(self, e: int) -> int\n    @io(event_id) fn param_id(self, e: int) -> int\n    @io(event_id) @realtime fn cc(self, e: int) -> int\n}\n",
    );
    let (program, errors) = check("fn f() {}\n", &env);
    assert!(errors.is_empty(), "{errors:?}");
    let p = program.unwrap();
    let ids: Vec<_> = p.host_fns.iter().map(|h| h.io).collect();
    assert_eq!(ids, vec![Some(IoAccessor::EventId); 3]);
}

#[test]
fn a_wrong_signature_is_refused_for_every_accessor() {
    for a in IoAccessor::ALL {
        let name = a.name();
        // Wrong results and parameters, whatever the accessor.
        let mut wrong = vec![
            format!("fn {name}(self) -> str"),
            format!("fn {name}(self, a: str, b: int) -> int"),
            format!("fn {name}() -> int"),
            format!("fn {name}[T](self) -> int"),
        ];
        match a.index() {
            Some(_) => {
                wrong.push(format!("fn {name}(self) -> {}", a.result().text()));
                wrong.push(format!(
                    "fn {name}(self, c: float) -> {}",
                    a.result().text()
                ));
                wrong.push(format!(
                    "fn {name}(self, c: int = 0) -> {}",
                    a.result().text()
                ));
            }
            None => wrong.push(format!("fn {name}(self, c: int) -> {}", a.result().text())),
        }
        let other = if a.result().text() == "int" {
            "float"
        } else {
            "int"
        };
        wrong.push(format!(
            "fn {name}(self{}) -> {other}",
            if a.index().is_some() { ", c: int" } else { "" }
        ));
        for sig in wrong {
            let body = format!("@io @host class Io {{}}\nimpl Io {{\n    @io({name}) {sig}\n}}\n");
            let err = interface(&body).expect_err(&body);
            assert!(
                err.contains(&format!("`@io({name})` needs the signature")),
                "{body}: {err}"
            );
        }
    }
    // A view of another element type, and a view of the wrong mutability.
    for sig in [
        "fn input(self, c: int) -> Slice[float]",
        "fn input(self, c: int) -> SliceMut[f32]",
        "fn input(self, c: int) -> Buffer[f32]",
    ] {
        let body = format!("@io @host class Io {{}}\nimpl Io {{\n    @io(input) {sig}\n}}\n");
        assert!(interface(&body).is_err(), "{sig}");
    }
}

#[test]
fn an_unknown_accessor_or_a_malformed_attribute_is_refused() {
    for attr in [
        "@io(volume)",
        "@io",
        "@io(frames, input)",
        "@io(\"frames\")",
        "@io(3)",
    ] {
        let body =
            format!("@io @host class Io {{}}\nimpl Io {{\n    {attr} fn frames(self) -> int\n}}\n");
        let err = interface(&body).expect_err(&body);
        assert!(err.contains("@io"), "{attr}: {err}");
    }
    let err = interface("@io @host class Io {}\nimpl Io {\n    @io(volume) fn v(self) -> int\n}\n")
        .unwrap_err();
    assert!(
        err.contains("no such accessor") && err.contains("event_value"),
        "{err}"
    );
}

#[test]
fn io_goes_on_host_classes_and_their_methods_only() {
    // A method of a class that is not an io class.
    let err = interface(
        "@host class Plain {}\nimpl Plain {\n    @io(frames) fn frames(self) -> int\n}\n",
    )
    .unwrap_err();
    assert!(
        err.contains("is for a method of an `@io @host class`"),
        "{err}"
    );
    // A value type's method.
    let err =
        interface("struct S { x: int }\nimpl S {\n    @io(frames) fn frames(self) -> int\n}\n")
            .unwrap_err();
    assert!(
        err.contains("is for a method of an `@io @host class`"),
        "{err}"
    );
    // On a struct, an enum, a function, a constant.
    for body in [
        "@io struct S { x: int }\n",
        "@io enum E { A, B }\n",
        "@io fn f() -> int\n",
        "@io(frames) fn f() -> int\n",
        "@io const N: int = 3\n",
    ] {
        let err = interface(body).expect_err(body);
        assert!(err.contains("@io"), "{body}: {err}");
    }
    // On a class that is not a host class, and a shared one.
    let err = interface("@io class C {}\n").unwrap_err();
    assert!(err.contains("`@host class`"), "{err}");
    let err = interface("@io @host(shared) class C {}\n").unwrap_err();
    assert!(err.contains("cannot be `@host(shared)`"), "{err}");
    let err = interface("@io(frames) @host class C {}\n").unwrap_err();
    assert!(err.contains("no arguments"), "{err}");
}

#[test]
fn a_program_cannot_write_io() {
    let env = host(&full_body());
    for src in [
        "@io class C {}\n",
        "@io @host class C {}\n",
        "@io\nfn f() {}\n",
        "class C {\n    x: int = 0\n}\nimpl C {\n    @io(frames) fn frames(self) -> int => 3\n}\n",
        "@io(frames)\nfn f() -> int => 3\n",
    ] {
        let (_, errors) = check(src, &env);
        assert!(
            errors.iter().any(|e| e.contains("unknown attribute `@io`")
                && e.contains("only in a host interface file")),
            "{src}: {errors:?}"
        );
    }
}

/// The program `body` after the interface of [`full_body`]: the checker's refusals.
fn refusals(src: &str) -> Vec<String> {
    let env = host(&full_body());
    check(src, &env).1
}

#[test]
fn an_io_value_can_be_passed_and_held_in_a_local_only() {
    let ok = "@realtime\nfn inner(io: Io, e: int) -> int => io.event_id(e)\n\
              @realtime\nfn f(io: Io) -> int {\n    let same = io\n    return inner(same, 0) + inner(io, 1)\n}\n";
    assert_eq!(refusals(ok), Vec::<String>::new());
}

#[test]
fn an_io_value_cannot_be_stored_or_returned_in_realtime_code() {
    for (src, what) in [
        (
            "class H {\n    io: Io\n}\n@realtime\nfn f(h: H) -> int => h.io.frames()\n",
            "an `@io` value cannot be read from a field",
        ),
        (
            "class H {\n    n: int = 0\n    io: Io\n}\n@realtime\nfn f(h: H, io: Io) -> int {\n    h.io = io\n    return h.n\n}\n",
            "an `@io` value cannot be stored in a field",
        ),
        (
            "@realtime\nfn f(io: Io) -> Io => io\n",
            "an `@io` value cannot be returned",
        ),
        (
            "@realtime\nfn f(io: Io) -> int {\n    return pick(io).frames()\n}\n@realtime\nfn pick(io: Io) -> Io {\n    return io\n}\n",
            "an `@io` value cannot be returned",
        ),
        (
            "let mut saved: Io? = none\n@realtime\nfn f(io: Io) -> int {\n    saved = some(io)\n    return 0\n}\n",
            "",
        ),
        (
            "@realtime\nfn f(io: Io) -> int {\n    let xs = [io]\n    return xs.len()\n}\n",
            "",
        ),
        (
            "@realtime\nfn f(io: Io) -> int {\n    let g = fn() => io.frames()\n    return g()\n}\n",
            "",
        ),
    ] {
        let errors = refusals(src);
        assert!(
            !errors.is_empty() && errors.iter().any(|e| e.contains(what)),
            "{src}: {errors:?}"
        );
    }
}

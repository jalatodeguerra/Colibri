//! `colibri_lsp::Analysis`: the analysis without the protocol.

use colibri_lsp::{Analysis, Options, Severity, offset_at, position_of};

/// The interfaces of a host with a function and a module, as `Vm::interface_text` and
/// `HostModule::interface_text` write them (one `.cbi` for each module).
fn host_interfaces() -> Vec<String> {
    let mut vm = colibri_runtime::Vm::builder().build();
    vm.register_fn("host_answer", || 42i64).unwrap();
    vm.module("physics")
        .register_fn("gravity", || 9.81_f64)
        .unwrap();
    vm.module("physics")
        .register_fn_named("scale", ["factor", "value"], |f: f64, v: f64| f * v)
        .unwrap();
    vec![vm.interface_text(), vm.module("physics").interface_text()]
}

fn host() -> Analysis {
    let mut options = Options::new();
    for text in host_interfaces() {
        options = options.interface_text(text);
    }
    Analysis::new(options)
}

fn labels(items: &[colibri_lsp::Completion]) -> Vec<&str> {
    items.iter().map(|i| i.label.as_str()).collect()
}

#[test]
fn a_good_source_has_no_diagnostics() {
    let mut a = Analysis::new(Options::new());
    assert!(a.diagnostics("let x = 1\nprint(x + 1)\n").is_empty());
    assert!(a.interface_problems().is_empty());
}

#[test]
fn errors_point_at_bytes_of_the_source() {
    let mut a = Analysis::new(Options::new());
    let src = "let é = 1\nlet y: int = \"no\"\n";
    let ds = a.diagnostics(src);
    assert_eq!(ds.len(), 1, "{ds:?}");
    assert_eq!(ds[0].severity, Severity::Error);
    assert_eq!(&src[ds[0].range.clone()], "\"no\"");
    // The same text asked again is the same answer.
    assert_eq!(a.diagnostics(src), ds);
    // The next text replaces it.
    assert!(a.diagnostics("let y: int = 1\nprint(y)\n").is_empty());
}

#[test]
fn warnings_are_marked() {
    let mut a = Analysis::new(Options::new());
    let src = "fn f() {\n    let unused = 1\n}\n";
    let ds = a.diagnostics(src);
    let d = ds.iter().find(|d| d.message.starts_with("unused variable"));
    let d = d.unwrap_or_else(|| panic!("{ds:?}"));
    assert_eq!(d.severity, Severity::Warning);
    assert!(d.unnecessary && !d.deprecated);
    assert_eq!(&src[d.range.clone()], "unused");
}

#[test]
fn a_host_interface_is_known_to_the_checker() {
    let src = "let x: int = host_answer()\nprint(x)\n";
    assert!(host().diagnostics(src).is_empty());
    // Without the interface the same text does not check.
    let ds = Analysis::new(Options::new()).diagnostics(src);
    assert!(ds.iter().any(|d| d.severity == Severity::Error), "{ds:?}");
}

#[test]
fn an_interface_can_come_from_a_file() {
    let dir = std::env::temp_dir().join(format!("colibri-lsp-library-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let file = dir.join("host.cbi");
    std::fs::write(&file, &host_interfaces()[0]).unwrap();
    let mut a = Analysis::new(Options::new().interface_file(&file));
    assert!(a.diagnostics("print(host_answer())\n").is_empty());
    let mut missing = Analysis::new(Options::new().interface_file(dir.join("none.cbi")));
    let _ = missing.diagnostics("print(1)\n");
    assert_eq!(missing.interface_problems().len(), 1);
    // The disk is not looked at otherwise: the script is not a file of any folder.
    let _ = &mut missing;
    std::fs::remove_dir_all(&dir).unwrap();
}

#[test]
fn hover_gives_types_and_host_signatures() {
    let mut a = host();
    let src = "let n = host_answer()\nprint(n)\n";
    let h = a.hover(src, src.find("host_answer").unwrap() + 2).unwrap();
    assert!(h.markdown.contains("fn host_answer() -> int"), "{h:?}");
    assert_eq!(&src[h.range.clone()], "host_answer()");
    let h = a.hover(src, src.find("n)").unwrap()).unwrap();
    assert!(h.markdown.contains("int"), "{h:?}");
    assert!(a.hover(src, src.len()).is_none());
    // An offset inside a character is the character's start, and one past the end is the end.
    let src = "let é = 1\nprint(é)\n";
    let at = src.find('é').unwrap() + 1;
    assert!(a.hover(src, at).is_some());
    assert!(a.hover(src, 10_000).is_none());
}

#[test]
fn definition_finds_the_declaration_in_the_source() {
    let mut a = host();
    let src = "fn double(n: int) -> int => n * 2\nprint(double(2))\nprint(host_answer())\n";
    let at = src.rfind("double").unwrap();
    let def = a.definition(src, at).unwrap();
    assert_eq!(&src[def], "double");
    // A host function has no place in the source.
    assert!(
        a.definition(src, src.find("host_answer").unwrap())
            .is_none()
    );
}

#[test]
fn completions_offer_scope_members_and_host_modules() {
    let mut a = host();
    let src = "let total = 1\nlet y = to";
    let items = a.completions(src, src.len());
    assert!(labels(&items).contains(&"total"), "{:?}", labels(&items));
    // The host's function, while the line does not check.
    let src = "let y = host_";
    let items = a.completions(src, src.len());
    assert!(labels(&items).contains(&"host_answer"));
    // Members of a host module after a dot.
    let src = "import physics\nfn main() {\n    physics.\n}\n";
    let items = a.completions(src, src.find(".\n").unwrap() + 1);
    let names = labels(&items);
    assert!(
        names.contains(&"gravity") && names.contains(&"scale"),
        "{names:?}"
    );
    assert!(
        a.diagnostics("import physics\nprint(physics.gravity())\n")
            .is_empty()
    );
    // Members of a value.
    let src = "fn main() {\n    let xs = [1, 2]\n    xs.\n}\n";
    let items = a.completions(src, src.find(".\n}").unwrap() + 1);
    assert!(labels(&items).contains(&"len"), "{:?}", labels(&items));
}

#[test]
fn an_interface_value_completes_with_is_and_as() {
    let mut a = host();
    let src = "interface View {\n    fn render(self) -> str\n}\n\nfn show(v: View) {\n    v.\n}\n";
    let items = a.completions(src, src.find("v.\n").unwrap() + 2);
    let names = labels(&items);
    for want in ["render", "is", "as"] {
        assert!(names.contains(&want), "{want} missing from {names:?}");
    }
    let detail = |name: &str| {
        items
            .iter()
            .find(|i| i.label == name)
            .and_then(|i| i.detail.clone())
    };
    assert_eq!(detail("is").as_deref(), Some("fn is[T]() -> bool"));
    assert_eq!(detail("as").as_deref(), Some("fn as[T]() -> T?"));
    // hover on a downcast shows the type it gives
    let src = "interface View {\n    fn render(self) -> str\n}\nclass C { n: int }\nimpl View for C {\n    fn render(self) -> str => \"c\"\n}\nfn show(v: View) -> bool {\n    return v.is[C]()\n}\n";
    let hover = a.hover(src, src.find(".is[").unwrap() + 2);
    assert!(hover.is_some_and(|h| h.markdown.contains("bool")));
    // a class is no interface value: its members do not include them
    let src = "class C { n: int }\nfn f(c: C) {\n    c.\n}\n";
    let items = a.completions(src, src.find("c.\n").unwrap() + 2);
    assert!(!labels(&items).contains(&"is"), "{:?}", labels(&items));
}

#[test]
fn completion_inside_a_text_does_not_panic_on_multibyte() {
    let mut a = Analysis::new(Options::new());
    let src = "let é = 1\nlet z = é";
    let _ = a.completions(src, src.len());
    let _ = a.completions(src, src.find('é').unwrap() + 1);
}

#[test]
fn positions_convert_between_bytes_and_utf16() {
    let src = "a\n😀bc\n";
    let at = src.find('b').unwrap();
    // The emoji is 4 bytes and 2 UTF-16 units.
    assert_eq!(position_of(src, at), (1, 2));
    assert_eq!(offset_at(src, 1, 2), at);
    assert_eq!(offset_at(src, 9, 0), src.len());
}

#[test]
fn positions_with_crlf_never_fall_between_cr_and_lf() {
    let src = "a😀b\r\nfoo\r\n";
    let cr = src.find('\r').unwrap();
    assert_eq!(position_of(src, cr), (0, 4));
    assert_eq!(position_of(src, cr + 1), (0, 4));
    assert_eq!(position_of(src, cr + 2), (1, 0));
    assert_eq!(offset_at(src, 0, 99), cr);
    assert_eq!(offset_at(src, 1, 99), src.rfind('\r').unwrap());
    // Analysis answers over CRLF text.
    let mut a = Analysis::new(Options::new());
    let text = "let x: int = \"no\"\r\nprint(x)\r\n";
    let ds = a.diagnostics(text);
    assert_eq!(&text[ds[0].range.clone()], "\"no\"");
    let h = a.hover(text, text.rfind('x').unwrap()).unwrap();
    assert!(h.markdown.contains("int"));
    let def = a.definition(text, text.rfind('x').unwrap()).unwrap();
    assert_eq!(&text[def], "x");
}

#[test]
fn completions_are_plain_values() {
    let mut a = Analysis::new(Options::new());
    let src = "fn double(n: int) -> int => n * 2\nlet y = dou";
    let items = a.completions(src, src.len());
    let item = items.iter().find(|i| i.label == "double").unwrap();
    assert_eq!(item.kind, colibri_lsp::CompletionKind::Function);
    assert_eq!(item.detail.as_deref(), Some("fn double(n: int) -> int"));
    assert!(!item.deprecated);
}

#[test]
fn an_analysis_is_send_and_works_on_another_thread() {
    fn assert_send<T: Send>() {}
    assert_send::<Analysis>();
    let mut a = host();
    let src = "let x: int = host_answer()\nprint(x)\n";
    assert!(a.diagnostics(src).is_empty());
    // Moved to another thread, with what it has cached, and back.
    let a = std::thread::spawn(move || {
        assert!(a.diagnostics(src).is_empty());
        let hover = a.hover(src, src.find("host_answer").unwrap()).unwrap();
        assert!(hover.markdown.contains("host_answer"), "{}", hover.markdown);
        let items = a.completions("let y = host_", "let y = host_".len());
        assert!(items.iter().any(|i| i.label == "host_answer"));
        a
    })
    .join()
    .unwrap();
    let mut a = a;
    assert!(a.diagnostics(src).is_empty());
}

/// A program with every sort of name a completion can offer.
const KINDS_SOURCE: &str = "\
import physics
import math
import time
import process
import json

const LIMIT = 10
struct Point { x: int, y: int }
enum Shape { Circle(float), Square }
interface Named { fn name(self) -> str }
type Alias = Point
fn id[T](v: T) -> T {
    let local: T = v
    return local
}
fn area(s: Shape) -> float {
    let p = Point { x: 1, y: 2 }
    let m = [1, 2, 3]
    let k: Shape = Shape.Square
    print(\"{p.x} {m.len()} {math.PI} {physics.gravity()} {LIMIT} {k}\")
    return 0.0
}
fn main() {
    let r: process.Output? = none
    let d = time.now()
    let e: json.Value? = none
    print(\"{r.is_some()} {d} {e.is_some()}\")
    let shape: Shape = Shape.Circle(1.0)
    let z: Alias = Point { x: 3, y: 4 }
    let n = id(5)
    print(\"{area(shape)} {z.y} {n}\")
}
";

#[test]
fn every_kind_the_server_offers_has_a_kind_of_its_own() {
    use colibri_lsp::CompletionKind as K;
    let mut a = host();
    assert!(
        a.diagnostics(KINDS_SOURCE)
            .iter()
            .all(|d| d.severity != Severity::Error),
        "{:?}",
        a.diagnostics(KINDS_SOURCE)
    );
    let mut seen = std::collections::BTreeSet::new();
    let mut other = Vec::new();
    for offset in 0..=KINDS_SOURCE.len() {
        if !KINDS_SOURCE.is_char_boundary(offset) {
            continue;
        }
        for item in a.completions(KINDS_SOURCE, offset) {
            if item.kind == K::Other {
                other.push((offset, item.label.clone()));
            }
            seen.insert(format!("{:?}", item.kind));
        }
    }
    assert!(other.is_empty(), "kinds that map to Other: {other:?}");
    // The sweep reaches the kinds the server builds items with (`completion.rs`); a type
    // parameter's is covered by the mapping test in `library.rs`.
    for kind in [
        K::Keyword,
        K::Variable,
        K::Function,
        K::Method,
        K::Field,
        K::Module,
        K::Struct,
        K::Class,
        K::Enum,
        K::EnumMember,
        K::Interface,
    ] {
        assert!(
            seen.contains(&format!("{kind:?}")),
            "{kind:?} not seen: {seen:?}"
        );
    }
}

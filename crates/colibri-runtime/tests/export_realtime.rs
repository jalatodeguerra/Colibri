//! `#[colibri::export(realtime)]` and `#[colibri(realtime)]` (real-time design 6.2): a Rust
//! function or method that `@realtime` code may call. The mark is the one `Registration::realtime`
//! and `TypeBuilder::realtime` set and an interface file spells `@realtime`; a signature the
//! checker would refuse is refused where it is written (the compile-fail examples in the crate
//! documentation) or, for a hand registration, when the program is loaded.

use colibri::{Error, Handle, HostType, Ref, TypeBuilder, Vm};
use colibri_runtime as colibri;

#[colibri::export]
pub struct Meter {
    level: f64,
}

#[colibri::export]
impl Meter {
    pub fn new(level: f64) -> Meter {
        Meter { level }
    }

    #[colibri(realtime)]
    pub fn level(&self) -> f64 {
        self.level
    }

    /// A doc line stays with the mark.
    #[colibri(realtime)]
    pub fn set_level(&mut self, level: f64) {
        self.level = level;
    }

    #[colibri(realtime)]
    pub fn same(&self, other: &Meter) -> bool {
        self.level == other.level
    }

    #[colibri(realtime)]
    pub fn from_handle(handle: Handle<Meter>) -> Handle<Meter> {
        handle
    }

    pub fn label(&self) -> String {
        format!("meter {}", self.level)
    }
}

#[colibri::export(realtime)]
pub fn mix(a: f64, b: f64, wet: f32, on: bool) -> f64 {
    if on { a + (b - a) * f64::from(wet) } else { a }
}

/// Scales a sample.
#[colibri::export(realtime)]
pub fn gain(x: f64) -> f64 {
    x * 0.5
}

#[colibri::export(realtime)]
pub fn peak(meter: &Meter) -> f64 {
    meter.level
}

#[colibri::export(realtime)]
pub fn bump(meter: &mut Meter) {
    meter.level += 1.0;
}

#[colibri::export]
pub fn not_marked(a: f64) -> f64 {
    a
}

/// The same functions and methods, registered by hand with the builder calls the macro stands
/// for.
struct ByHand;

impl HostType for ByHand {
    const NAME: &'static str = "Meter";
    fn describe(d: &mut TypeBuilder<'_, Self>) {
        d.static_fn("new", ["level"], |_level: f64| ByHand);
        d.method("level", [], |_: &ByHand| 0.0_f64).realtime();
        d.method_mut("set_level", ["level"], |_: &mut ByHand, _level: f64| {})
            .realtime()
            .doc("A doc line stays with the mark.");
        d.method("same", ["other"], |_: &ByHand, _other: Ref<ByHand>| true)
            .realtime();
        d.static_fn("from_handle", ["handle"], |h: Handle<ByHand>| h)
            .realtime();
        d.method("label", [], |_: &ByHand| String::new());
    }
}

fn text_of(vm: &Vm) -> String {
    vm.interface_text()
}

#[test]
fn an_exported_function_carries_the_mark_of_the_registration() {
    let mut macro_vm = Vm::new();
    mix::register(&mut macro_vm).unwrap();
    let mut hand_vm = Vm::new();
    hand_vm
        .register_fn_named(
            "mix",
            ["a", "b", "wet", "on"],
            |a: f64, _b: f64, _w: f32, _o: bool| a,
        )
        .unwrap()
        .realtime();
    let text = text_of(&macro_vm);
    assert_eq!(text, text_of(&hand_vm));
    assert!(
        text.contains("@realtime fn mix(a: float, b: float, wet: f32, on: bool) -> float"),
        "{text}"
    );
}

#[test]
fn a_function_without_the_option_is_not_marked() {
    let mut vm = Vm::new();
    not_marked::register(&mut vm).unwrap();
    let text = text_of(&vm);
    assert!(text.contains("fn not_marked(a: float) -> float"), "{text}");
    assert!(!text.contains("@realtime"), "{text}");
}

#[test]
fn the_mark_and_the_doc_of_a_function_go_into_a_module_too() {
    let mut vm = Vm::new();
    {
        let mut module = vm.module("dsp");
        gain::export(&mut module).unwrap();
        mix::export(&mut module).unwrap();
        not_marked::export(&mut module).unwrap();
    }
    let text = vm.module("dsp").interface_text();
    assert!(text.contains("@realtime fn gain("), "{text}");
    assert!(text.contains("@realtime fn mix("), "{text}");
    assert!(text.contains("\nfn not_marked("), "{text}");
    // The doc comment is kept next to the mark.
    let at = text.find("@realtime fn gain(").unwrap();
    assert!(
        text[..at].trim_end().ends_with("/// Scales a sample."),
        "{text}"
    );
}

#[test]
fn a_marked_method_is_written_with_its_mark_and_the_others_are_not() {
    let mut macro_vm = Vm::new();
    macro_vm.register_type::<Meter>().unwrap();
    let mut hand_vm = Vm::new();
    hand_vm.register_type::<ByHand>().unwrap();
    let text = text_of(&macro_vm);
    assert_eq!(text, text_of(&hand_vm), "the macro and the builder agree");
    for line in [
        "@realtime fn level(self) -> float",
        "@realtime fn set_level(self, level: float)",
        "@realtime fn same(self, other: Meter) -> bool",
        "@realtime fn from_handle(handle: Meter) -> Meter",
    ] {
        assert!(text.contains(line), "{line} in {text}");
    }
    assert!(text.contains("    fn label(self) -> str"), "{text}");
    assert!(text.contains("    fn new(level: float) -> Meter"), "{text}");
}

#[test]
fn realtime_code_calls_what_is_marked_and_only_that() {
    let mut vm = Vm::new();
    vm.register_type::<Meter>().unwrap();
    mix::register(&mut vm).unwrap();
    peak::register(&mut vm).unwrap();
    not_marked::register(&mut vm).unwrap();
    let ok = "\
@realtime
fn run(m: Meter, a: float) -> float {
    m.set_level(a)
    let x = mix(a, m.level(), f32(0.5), true)
    return x + peak(m)
}
fn main() {}
";
    let mut vm_ok = vm;
    vm_ok.load_source("ok.colibri", ok).unwrap();

    let mut vm = Vm::new();
    vm.register_type::<Meter>().unwrap();
    not_marked::register(&mut vm).unwrap();
    let bad = "\
@realtime
fn run(m: Meter, a: float) -> float {
    let s = m.label()
    return not_marked(a)
}
fn main() {}
";
    let Err(Error::Compile(report)) = vm.load_source("bad.colibri", bad) else {
        panic!("a call of an unmarked method must be refused");
    };
    let text = report.render(false);
    assert!(text.contains("Meter.label"), "{text}");
    assert!(text.contains("not_marked"), "{text}");
    assert!(text.contains("marked realtime"), "{text}");
}

#[test]
fn a_hand_registration_with_a_signature_realtime_code_cannot_call_is_refused_at_load() {
    for (what, builder) in [("takes a `str`", 0), ("returns a `List[int]`", 1)] {
        let mut vm = Vm::new();
        match builder {
            0 => {
                vm.register_fn_named("bad", ["s"], |_s: String| 1_i64)
                    .unwrap()
                    .realtime();
            }
            _ => {
                vm.register_fn_named("bad", [], || vec![1_i64])
                    .unwrap()
                    .realtime();
            }
        }
        let Err(Error::Registration { name, message }) =
            vm.load_source("a.colibri", "fn main() {}\n")
        else {
            panic!("`bad` {what} and must be refused when the program is loaded");
        };
        assert_eq!(name, "bad");
        assert!(message.contains(what), "{message}");
        assert!(message.contains("marked realtime"), "{message}");
    }
}

struct BadClass;

impl HostType for BadClass {
    const NAME: &'static str = "BadClass";
    fn describe(d: &mut TypeBuilder<'_, Self>) {
        d.method("names", [], |_: &BadClass| vec![String::new()])
            .realtime();
    }
}

#[test]
fn a_hand_registered_method_is_refused_at_load_and_when_the_interface_is_written() {
    let mut vm = Vm::new();
    vm.register_type::<BadClass>().unwrap();
    let Err(Error::Registration { name, message }) = vm.load_source("a.colibri", "fn main() {}\n")
    else {
        panic!("a realtime method that returns a list is refused when the program is loaded");
    };
    assert_eq!(name, "BadClass.names");
    assert!(message.contains("returns a `List[str]`"), "{message}");
    let dir = std::env::temp_dir().join(format!("colibri-rt-iface-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join("bad.cbi");
    let err = vm.write_interface(&path).unwrap_err();
    assert!(matches!(err, Error::Registration { .. }), "{err}");
    assert!(
        !path.exists(),
        "nothing is written for a refused registration"
    );
    std::fs::remove_dir_all(&dir).ok();
}

#[test]
fn a_mark_before_any_method_is_an_error() {
    struct Early;
    impl HostType for Early {
        const NAME: &'static str = "Early";
        fn describe(d: &mut TypeBuilder<'_, Self>) {
            d.realtime();
        }
    }
    let mut vm = Vm::new();
    let Err(Error::Registration { message, .. }) = vm.register_type::<Early>() else {
        panic!("`realtime` before a method must be refused");
    };
    assert!(
        message.contains("comes after the method it marks"),
        "{message}"
    );
}

#[test]
fn the_refusal_of_a_module_is_that_modules_alone() {
    let mut vm = Vm::new();
    {
        let mut bad = vm.module("bad");
        bad.register_fn_named("names", [], || vec![String::new()])
            .unwrap()
            .realtime();
        let mut fine = vm.module("fine");
        fine.register_fn_named("one", [], || 1.0_f64)
            .unwrap()
            .realtime();
    }
    let dir = std::env::temp_dir().join(format!("colibri-rt-modules-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let (bad_path, fine_path) = (dir.join("bad.cbi"), dir.join("fine.cbi"));
    // The module that registered the function is refused, when it writes and when it verifies;
    // another module's interface is its own business.
    let err = vm.module("bad").write_interface(&bad_path).unwrap_err();
    assert!(
        matches!(&err, Error::Registration { name, .. } if name == "names"),
        "{err}"
    );
    let err = vm.module("bad").verify_interface(&bad_path).unwrap_err();
    assert!(matches!(err, Error::Registration { .. }), "{err}");
    assert!(vm.module("fine").write_interface(&fine_path).unwrap());
    vm.module("fine").verify_interface(&fine_path).unwrap();
    // The whole program's interface covers every module.
    let err = vm.verify_interface(&fine_path).unwrap_err();
    assert!(matches!(err, Error::Registration { .. }), "{err}");
    assert!(!bad_path.exists());
    std::fs::remove_dir_all(&dir).ok();
}

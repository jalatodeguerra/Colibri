//! `#[colibri::export(io)]` and `#[colibri(io = "accessor")]` (real-time design 3.6, core row 21):
//! an io class is an ordinary host class for the interpreter, and its interface says `@io @host
//! class` and `@io(accessor)` on the methods that compiled code lowers to `IoBlock` loads. The
//! attributes are part of the interface text, so the interface hash covers them.

use colibri::{Error, Handle, HostType, TypeBuilder, Vm};
use colibri_runtime as colibri;

#[colibri::export(io)]
pub struct Io {
    frames: i64,
    ids: Vec<i64>,
    tempo: f64,
    buf: colibri::NumBuffer<f32>,
}

#[colibri::export]
impl Io {
    pub fn new(frames: i64) -> Io {
        Io {
            frames,
            ids: vec![60, 61],
            tempo: 120.0,
            buf: colibri::NumBuffer::new(4).unwrap(),
        }
    }

    #[colibri(io = "frames")]
    pub fn frames(&self) -> i64 {
        self.frames
    }

    #[colibri(io = "event_id")]
    pub fn key(&self, e: i64) -> i64 {
        self.ids[e as usize]
    }

    #[colibri(io = "event_id")]
    pub fn param_id(&self, e: i64) -> i64 {
        self.ids[e as usize]
    }

    #[colibri(io = "tempo")]
    pub fn tempo(&self) -> f64 {
        self.tempo
    }

    #[colibri(io = "input")]
    pub fn input(&self, c: i64) -> colibri::Slice<f32> {
        let _ = c;
        self.buf.slice()
    }

    #[colibri(io = "output")]
    pub fn output(&self, c: i64) -> colibri::SliceMut<f32> {
        let _ = c;
        self.buf.slice_mut()
    }

    /// A shim: realtime, with no accessor.
    #[colibri(realtime)]
    pub fn poke(&self, x: i64) -> f64 {
        x as f64
    }

    pub fn label(&self) -> String {
        "io".to_string()
    }
}

/// The same class, registered by hand with the builder calls the macros stand for.
struct ByHand;

impl HostType for ByHand {
    const NAME: &'static str = "Io";
    fn describe(d: &mut TypeBuilder<'_, Self>) {
        d.io();
        d.static_fn("new", ["frames"], |_frames: i64| ByHand);
        d.method("frames", [], |_: &ByHand| 0_i64)
            .io_accessor("frames");
        d.method("key", ["e"], |_: &ByHand, _e: i64| 0_i64)
            .io_accessor("event_id");
        d.method("param_id", ["e"], |_: &ByHand, _e: i64| 0_i64)
            .io_accessor("event_id");
        d.method("tempo", [], |_: &ByHand| 0.0_f64)
            .io_accessor("tempo");
        d.method("input", ["c"], |_: &ByHand, _c: i64| {
            colibri::NumBuffer::<f32>::new(1).unwrap().slice()
        })
        .io_accessor("input");
        d.method("output", ["c"], |_: &ByHand, _c: i64| {
            colibri::NumBuffer::<f32>::new(1).unwrap().slice_mut()
        })
        .io_accessor("output");
        d.method("poke", ["x"], |_: &ByHand, _x: i64| 0.0_f64)
            .realtime()
            .doc("A shim: realtime, with no accessor.");
        d.method("label", [], |_: &ByHand| String::new());
    }
}

#[test]
fn the_interface_carries_io_on_the_class_and_its_accessors() {
    let mut vm = Vm::new();
    vm.register_type::<Io>().unwrap();
    let text = vm.interface_text();
    assert!(
        text.contains("@io @host class Io {}\nimpl Io {\n"),
        "{text}"
    );
    for line in [
        "    @io(frames) fn frames(self) -> int\n",
        "    @io(event_id) fn key(self, e: int) -> int\n",
        "    @io(event_id) fn param_id(self, e: int) -> int\n",
        "    @io(tempo) fn tempo(self) -> float\n",
        "    @io(input) fn input(self, c: int) -> Slice[f32]\n",
        "    @io(output) fn output(self, c: int) -> SliceMut[f32]\n",
        "    @realtime fn poke(self, x: int) -> float\n",
        "    fn label(self) -> str\n",
        "    fn new(frames: int) -> Io\n",
    ] {
        assert!(text.contains(line), "{line} in {text}");
    }
    // An accessor is realtime by its attribute: the text does not say both.
    assert!(
        !text.contains("@realtime @io") && !text.contains("@io(frames) @realtime"),
        "{text}"
    );
}

#[test]
fn the_macro_and_the_builder_write_the_same_text_and_hash() {
    let mut macro_vm = Vm::new();
    macro_vm.register_type::<Io>().unwrap();
    let mut hand_vm = Vm::new();
    hand_vm.register_type::<ByHand>().unwrap();
    assert_eq!(macro_vm.interface_text(), hand_vm.interface_text());
    assert_eq!(macro_vm.interface_hash(), hand_vm.interface_hash());
}

#[test]
fn the_attributes_are_part_of_the_hash() {
    struct Plain;
    impl HostType for Plain {
        const NAME: &'static str = "Io";
        fn describe(d: &mut TypeBuilder<'_, Self>) {
            d.static_fn("new", ["frames"], |_frames: i64| Plain);
            d.method("frames", [], |_: &Plain| 0_i64).realtime();
        }
    }
    struct AsIo;
    impl HostType for AsIo {
        const NAME: &'static str = "Io";
        fn describe(d: &mut TypeBuilder<'_, Self>) {
            d.io();
            d.static_fn("new", ["frames"], |_frames: i64| AsIo);
            d.method("frames", [], |_: &AsIo| 0_i64).realtime();
        }
    }
    struct AsAccessor;
    impl HostType for AsAccessor {
        const NAME: &'static str = "Io";
        fn describe(d: &mut TypeBuilder<'_, Self>) {
            d.io();
            d.static_fn("new", ["frames"], |_frames: i64| AsAccessor);
            d.method("frames", [], |_: &AsAccessor| 0_i64)
                .io_accessor("frames");
        }
    }
    let hash = |f: &dyn Fn(&mut Vm)| {
        let mut vm = Vm::new();
        f(&mut vm);
        vm.interface_hash()
    };
    let plain = hash(&|vm| vm.register_type::<Plain>().unwrap());
    let io_class = hash(&|vm| vm.register_type::<AsIo>().unwrap());
    let accessor = hash(&|vm| vm.register_type::<AsAccessor>().unwrap());
    assert_ne!(plain, io_class, "the class attribute is hashed");
    assert_ne!(io_class, accessor, "the accessor attribute is hashed");
    assert_ne!(plain, accessor);
}

#[test]
fn an_io_class_runs_in_the_interpreter_like_any_host_class() {
    let mut vm = Vm::new();
    vm.register_type::<Io>().unwrap();
    vm.load_source(
        "a.colibri",
        "@realtime\nfn f(io: Io) -> float {\n    return float(io.frames() + io.key(1) + io.param_id(0)) + io.tempo() + io.poke(2)\n}\n",
    )
    .unwrap();
    let io = vm.insert(Io::new(64));
    let f = vm.get_fn::<(Handle<Io>,), f64>("f").unwrap();
    assert_eq!(
        f.call(&mut vm, (io,)).unwrap(),
        64.0 + 61.0 + 60.0 + 120.0 + 2.0
    );
}

#[test]
fn an_accessor_with_the_wrong_signature_is_refused_when_the_interface_is_read() {
    struct Wrong;
    impl HostType for Wrong {
        const NAME: &'static str = "Io";
        fn describe(d: &mut TypeBuilder<'_, Self>) {
            d.io();
            d.method("frames", [], |_: &Wrong| 0.0_f64)
                .io_accessor("frames");
        }
    }
    let mut vm = Vm::new();
    let Err(Error::Registration { name, message }) = vm.register_type::<Wrong>() else {
        panic!("a `float` result for `frames` must be refused");
    };
    assert!(name.ends_with("Wrong"), "{name}");
    assert!(
        message.contains("`@io(frames)` needs the signature `fn(self) -> int`"),
        "{message}"
    );
}

#[test]
fn registration_refuses_an_unknown_accessor_and_an_accessor_on_a_plain_class() {
    struct Unknown;
    impl HostType for Unknown {
        const NAME: &'static str = "Io";
        fn describe(d: &mut TypeBuilder<'_, Self>) {
            d.io();
            d.method("volume", [], |_: &Unknown| 0_i64)
                .io_accessor("volume");
        }
    }
    let mut vm = Vm::new();
    let err = vm.register_type::<Unknown>().unwrap_err().to_string();
    assert!(err.contains("`volume` is not an io accessor"), "{err}");

    struct NotIo;
    impl HostType for NotIo {
        const NAME: &'static str = "NotIo";
        fn describe(d: &mut TypeBuilder<'_, Self>) {
            d.method("frames", [], |_: &NotIo| 0_i64)
                .io_accessor("frames");
        }
    }
    let mut vm = Vm::new();
    let err = vm.register_type::<NotIo>().unwrap_err().to_string();
    assert!(
        err.contains("`NotIo.frames` is `io`, but `NotIo` is not an io class"),
        "{err}"
    );
}

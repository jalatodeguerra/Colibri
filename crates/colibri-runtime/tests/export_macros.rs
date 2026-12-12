//! `#[colibri::export]` used for real (EMBEDDING §2): a value struct and enum, opaque classes
//! with methods, and free functions with their own parameter names.

use colibri::{Cap, Ctx, Handle, Interface, Ref};
use colibri_runtime as colibri;

#[colibri::export(value)]
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Vec3 {
    pub x: f32,
    pub y: f32,
    pub z: f32,
}

#[colibri::export(value)]
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Material {
    Wood,
    Steel,
}

#[colibri::export]
pub struct RigidBody {
    pos: Vec3,
    mass: f32,
    material: Material,
}

#[colibri::export]
impl RigidBody {
    pub fn new(pos: Vec3, mass: f32, material: Material) -> RigidBody {
        RigidBody {
            pos,
            mass,
            material,
        }
    }

    pub fn mass(&self) -> f32 {
        self.mass
    }

    pub fn material(&self) -> Material {
        self.material
    }

    /// Not `pub`: scripts do not see it.
    #[allow(dead_code)]
    fn secret(&self) -> i64 {
        1
    }
}

#[colibri::export]
pub struct World {
    gravity: Vec3,
    time: f32,
}

#[colibri::export]
impl World {
    pub fn new(gravity: Vec3) -> World {
        World { gravity, time: 0.0 }
    }

    pub fn step(&mut self, dt: f32) {
        self.time += dt;
    }

    pub fn position(&self, body: &RigidBody) -> Vec3 {
        Vec3 {
            x: body.pos.x + self.gravity.x * self.time,
            y: body.pos.y + self.gravity.y * self.time,
            z: body.pos.z + self.gravity.z * self.time,
        }
    }

    pub fn depth(&self, cx: &mut Ctx) -> u32 {
        cx.host_depth()
    }

    pub fn time(&self) -> f32 {
        self.time
    }

    /// Borrows the same kinds of parameter the DESIGN lists, one of each.
    pub fn describe(&self, label: &str, weights: &[f32], offset: &Vec3) -> String {
        format!(
            "{label}:{}:{}:{}",
            weights.iter().sum::<f32>(),
            offset.x,
            self.time
        )
    }

    /// Same interface text as `describe`, with owned parameters.
    pub fn describe_owned(&self, label: String, weights: Vec<f32>, offset: Vec3) -> String {
        self.describe(&label, &weights, &offset)
    }

    /// `&self` and `&mut` of the same object conflict.
    pub fn push(&self, body: &mut RigidBody, by: f32) {
        body.mass += by;
    }

    /// `&self` and a shared `&World` of the same object do not conflict.
    pub fn same_time(&self, other: &World) -> bool {
        self.time == other.time
    }

    pub fn swap_with(&mut self, other: &mut World) {
        std::mem::swap(&mut self.time, &mut other.time);
    }

    pub fn find(&self, which: i64) -> Option<Handle<RigidBody>> {
        let _ = which;
        None
    }
}

#[colibri::export]
pub fn spawn_body(x: f32, y: f32, z: f32) -> RigidBody {
    RigidBody::new(Vec3 { x, y, z }, 1.0, Material::Wood)
}

#[colibri::export]
pub fn total_mass(first: Ref<RigidBody>, second: Ref<RigidBody>) -> f32 {
    first.mass + second.mass
}

#[colibri::export]
pub fn shout(text: &str, times: i64) -> String {
    text.to_uppercase().repeat(times as usize)
}

#[colibri::export]
pub fn shout_owned(text: String, times: i64) -> String {
    shout(&text, times)
}

#[colibri::export]
pub fn grow(body: &mut RigidBody, by: f32) -> f32 {
    body.mass += by;
    body.mass
}

#[colibri::export]
pub fn same_mass(a: &RigidBody, b: &RigidBody) -> bool {
    a.mass == b.mass
}

#[colibri::export]
pub fn version() -> &'static str {
    "v1"
}

#[colibri::export]
pub fn merge_into(target: &mut RigidBody, source: &RigidBody) {
    target.mass += source.mass;
}

#[colibri::export]
fn needs_cx(cx: &mut Ctx, n: i64) -> i64 {
    n + i64::from(cx.host_depth())
}

#[colibri::export(no_methods)]
pub struct Tag;

fn engine() -> (colibri::Vm, colibri::SharedBuffer) {
    let out = colibri::SharedBuffer::new();
    let mut vm = colibri::Vm::builder()
        .stdout(Box::new(out.clone()))
        .allow(Cap::Fs)
        .build();
    vm.register_type::<World>().unwrap();
    spawn_body::register(&mut vm).unwrap();
    total_mass::register(&mut vm).unwrap();
    needs_cx::register(&mut vm).unwrap();
    shout::register(&mut vm).unwrap();
    shout_owned::register(&mut vm).unwrap();
    grow::register(&mut vm).unwrap();
    merge_into::register(&mut vm).unwrap();
    same_mass::register(&mut vm).unwrap();
    version::register(&mut vm).unwrap();
    (vm, out)
}

#[test]
fn a_script_uses_exported_classes_value_types_and_functions() {
    let (mut vm, out) = engine();
    vm.load_source(
        "game.colibri",
        r#"
fn main() {
let world = World.new(Vec3 { x: 0.0, y: -10.0, z: 0.0 })
let body = spawn_body(1.0, 2.0, 3.0)
world.step(0.5)
world.step(0.5)
print(world.position(body))
print(world.time())
print(body.mass())
print(body.material())
print(total_mass(body, RigidBody.new(Vec3 { x: 0.0, y: 0.0, z: 0.0 }, 2.5, Material.Steel)))
print(world.depth())
print(needs_cx(40))
print(world.find(3))
}
"#,
    )
    .unwrap();
    vm.run_main().unwrap();
    assert_eq!(
        out.contents(),
        "Vec3 { x: 1.0, y: -8.0, z: 3.0 }\n1.0\n1.0\nWood\n3.5\n1\n41\nnone\n"
    );
}

#[test]
fn parameter_names_are_the_rust_ones_so_arguments_can_be_named() {
    let (mut vm, out) = engine();
    vm.load_source(
        "game.colibri",
        r#"
fn main() {
let body = spawn_body(z: 3.0, x: 1.0, y: 2.0)
let world = World.new(gravity: Vec3 { x: 1.0, y: 1.0, z: 1.0 })
world.step(dt: 2.0)
print(world.position(body: body))
}
"#,
    )
    .unwrap();
    vm.run_main().unwrap();
    assert_eq!(out.contents(), "Vec3 { x: 3.0, y: 4.0, z: 5.0 }\n");
}

#[test]
fn the_interface_text_has_the_class_its_impl_and_real_names() {
    let (vm, _) = engine();
    let text = vm.interface_text();
    for wanted in [
        "struct Vec3 { x: f32, y: f32, z: f32 }\n",
        "enum Material { Wood, Steel }\n",
        "@host class World {}\nimpl World {\n    fn new(gravity: Vec3) -> World\n    fn step(self, dt: f32)\n    fn position(self, body: RigidBody) -> Vec3\n    fn depth(self) -> u32\n    fn time(self) -> f32\n    /// Borrows the same kinds of parameter the DESIGN lists, one of each.\n    fn describe(self, label: str, weights: List[f32], offset: Vec3) -> str\n    /// Same interface text as `describe`, with owned parameters.\n    fn describe_owned(self, label: str, weights: List[f32], offset: Vec3) -> str\n    /// `&self` and `&mut` of the same object conflict.\n    fn push(self, body: RigidBody, by: f32)\n    /// `&self` and a shared `&World` of the same object do not conflict.\n    fn same_time(self, other: World) -> bool\n    fn swap_with(self, other: World)\n    fn find(self, which: int) -> Option[RigidBody]\n}\n",
        "@host class RigidBody {}\nimpl RigidBody {\n    fn new(pos: Vec3, mass: f32, material: Material) -> RigidBody\n    fn mass(self) -> f32\n    fn material(self) -> Material\n}\n",
        "fn spawn_body(x: f32, y: f32, z: f32) -> RigidBody\n",
        "fn total_mass(first: RigidBody, second: RigidBody) -> f32\n",
        "fn needs_cx(n: int) -> int\n",
    ] {
        assert!(text.contains(wanted), "missing `{wanted}` in:\n{text}");
    }
    assert!(!text.contains("secret"), "{text}");
    assert!(!text.contains("@positional"), "{text}");
}

#[test]
fn a_class_without_methods_can_be_exported_too() {
    let mut vm = colibri::Vm::new();
    vm.register_type::<Tag>().unwrap();
    assert!(vm.interface_text().contains("@host class Tag {}\n"));
    assert!(!vm.interface_text().contains("impl Tag"));
}

#[test]
fn the_text_a_macro_class_prints_checks_a_script_without_a_vm() {
    let (vm, _) = engine();
    let iface = Interface::from_text("engine.cbi", &vm.interface_text()).unwrap();
    assert_eq!(iface.canonical_text(), vm.interface_text());
    let config = colibri::CheckConfig {
        interfaces: vec![iface],
        ..colibri::CheckConfig::default()
    };
    let ok = colibri::check_source_with(
        "a.colibri",
        "fn main() {\n    let w = World.new(Vec3 { x: 0.0, y: 0.0, z: 0.0 })\n    w.step(0.1)\n    print(w.position(spawn_body(1.0, 2.0, 3.0)))\n}\n",
        &config,
    );
    assert!(!ok.has_errors(), "{}", ok.render(false));
    // Without a host object's methods the checker knows what is wrong.
    let bad = colibri::check_source_with(
        "a.colibri",
        "fn main() {\n    let w = World.new(Vec3 { x: 0.0, y: 0.0, z: 0.0 })\n    w.explode()\n    w.step(\"slow\")\n}\n",
        &config,
    );
    let shown = bad.render(false);
    assert!(shown.contains("`World` has no method `explode`"), "{shown}");
    assert!(shown.contains("`str`") || shown.contains("f32"), "{shown}");
}

#[test]
fn value_types_convert_both_ways_through_get_fn() {
    let (mut vm, _) = engine();
    vm.load_source(
        "game.colibri",
        "fn lift(v: Vec3) -> Vec3 => Vec3 { x: v.x, y: v.y + 1.0, z: v.z }\nfn heavy(m: Material) -> bool => m == Material.Steel\n",
    )
    .unwrap();
    let lift = vm.get_fn::<(Vec3,), Vec3>("lift").unwrap();
    assert_eq!(
        lift.call(
            &mut vm,
            (Vec3 {
                x: 1.0,
                y: 2.0,
                z: 3.0
            },)
        )
        .unwrap(),
        Vec3 {
            x: 1.0,
            y: 3.0,
            z: 3.0
        }
    );
    let heavy = vm.get_fn::<(Material,), bool>("heavy").unwrap();
    assert!(heavy.call(&mut vm, (Material::Steel,)).unwrap());
    assert!(!heavy.call(&mut vm, (Material::Wood,)).unwrap());
}

#[test]
fn a_host_class_is_passed_by_handle_to_get_fn() {
    let (mut vm, _) = engine();
    let body = vm.insert(RigidBody::new(
        Vec3 {
            x: 0.0,
            y: 0.0,
            z: 0.0,
        },
        4.0,
        Material::Steel,
    ));
    vm.load_source(
        "game.colibri",
        "fn weight(b: RigidBody) -> f32 => b.mass()\n",
    )
    .unwrap();
    let weight = vm.get_fn::<(Handle<RigidBody>,), f32>("weight").unwrap();
    assert_eq!(weight.call(&mut vm, (body,)).unwrap(), 4.0);
    vm.remove(body).unwrap();
    let err = weight.call(&mut vm, (body,)).unwrap_err();
    assert!(
        err.to_string()
            .contains("`RigidBody` was destroyed by the host"),
        "{err}"
    );
}

fn run_main(src: &str) -> (Result<(), colibri::Error>, String) {
    let (mut vm, out) = engine();
    vm.load_source("game.colibri", src).unwrap();
    let r = vm.run_main();
    (r, out.contents())
}

#[test]
fn reference_parameters_are_borrowed_from_converted_arguments() {
    let (r, out) = run_main(
        r#"
fn main() {
let w = World.new(Vec3 { x: 0.0, y: 0.0, z: 0.0 })
print(shout("ab", 2))
print(shout_owned("ab", 2))
print(w.describe("l", [1.0, 2.5], Vec3 { x: 4.0, y: 0.0, z: 0.0 }))
print(w.describe_owned("l", [1.0, 2.5], Vec3 { x: 4.0, y: 0.0, z: 0.0 }))
}
"#,
    );
    r.unwrap();
    assert_eq!(out, "ABAB\nABAB\nl:3.5:4:0\nl:3.5:4:0\n");
}

#[test]
fn a_str_parameter_and_a_string_parameter_have_the_same_interface_text() {
    let (vm, _) = engine();
    let text = vm.interface_text();
    assert!(
        text.contains("fn shout(text: str, times: int) -> str\n"),
        "{text}"
    );
    assert!(
        text.contains("fn shout_owned(text: str, times: int) -> str\n"),
        "{text}"
    );
    assert!(
        text.contains("fn grow(body: RigidBody, by: f32) -> f32\n"),
        "{text}"
    );
    assert!(
        text.contains("fn merge_into(target: RigidBody, source: RigidBody)\n"),
        "{text}"
    );
    assert!(
        text.contains("fn describe(self, label: str, weights: List[f32], offset: Vec3) -> str\n"),
        "{text}"
    );
}

#[test]
fn a_mutable_reference_is_the_object_the_script_holds() {
    let (r, out) = run_main(
        r#"
fn main() {
let a = spawn_body(0.0, 0.0, 0.0)
let b = spawn_body(1.0, 1.0, 1.0)
print(grow(a, 2.0))
print(a.mass())
merge_into(a, b)
print(a.mass())
print(b.mass())
let w = World.new(Vec3 { x: 0.0, y: 0.0, z: 0.0 })
w.push(a, 0.5)
print(a.mass())
}
"#,
    );
    r.unwrap();
    assert_eq!(out, "3.0\n3.0\n4.0\n1.0\n4.5\n");
}

fn panic_message(r: Result<(), colibri::Error>) -> String {
    match r.unwrap_err() {
        colibri::Error::Panic { message, .. } => message,
        other => panic!("{other:?}"),
    }
}

#[test]
fn a_mutable_conflict_is_the_already_in_use_panic() {
    // `&mut` and `&` of one object in one call.
    let (r, _) = run_main("fn main() {\nlet a = spawn_body(0.0, 0.0, 0.0)\nmerge_into(a, a)\n}\n");
    let message = panic_message(r);
    assert!(
        message.contains(
            "host object `RigidBody` is already in use by an enclosing call (`merge_into`)"
        ),
        "{message}"
    );
    // `&mut self` and `&mut` of the same world.
    let (r, _) = run_main(
        "fn main() {\nlet w = World.new(Vec3 { x: 0.0, y: 0.0, z: 0.0 })\nw.swap_with(w)\n}\n",
    );
    let message = panic_message(r);
    assert!(
        message.contains(
            "host object `World` is already in use by an enclosing call (`World.swap_with`)"
        ),
        "{message}"
    );
    // Two different objects are fine.
    let (r, out) = run_main(
        "fn main() {\nlet w = World.new(Vec3 { x: 0.0, y: 0.0, z: 0.0 })\nlet v = World.new(Vec3 { x: 0.0, y: 0.0, z: 0.0 })\nv.step(1.0)\nw.swap_with(v)\nprint(w.time())\n}\n",
    );
    r.unwrap();
    assert_eq!(out, "1.0\n");
}

#[test]
fn a_shared_reference_is_a_shared_borrow_and_a_static_result_is_copied() {
    let (r, out) = run_main(
        r#"
fn main() {
let a = spawn_body(0.0, 0.0, 0.0)
let w = World.new(Vec3 { x: 0.0, y: 0.0, z: 0.0 })
print(same_mass(a, a))
print(w.same_time(w))
print(version())
}
"#,
    );
    r.unwrap();
    assert_eq!(out, "true\ntrue\nv1\n");
}

#[colibri::export(value)]
#[derive(Clone, Debug, PartialEq)]
pub struct Endpoint {
    pub host: String,
    pub payload: colibri::Bytes,
}

#[colibri::export(value)]
#[derive(Clone, Debug, PartialEq)]
pub struct Config {
    pub host: String,
    pub ports: Vec<i64>,
    pub label: Option<String>,
    pub endpoint: Endpoint,
}

#[colibri::export(value)]
#[derive(Debug, PartialEq)]
pub struct NoCloneNote {
    pub title: String,
    pub tags: Vec<String>,
}

#[colibri::export]
pub fn echo_config(cfg: Config) -> Config {
    cfg
}

#[colibri::export]
pub fn summarize_config(cfg: &Config) -> String {
    let ports: Vec<String> = cfg.ports.iter().map(ToString::to_string).collect();
    let label = cfg.label.as_deref().unwrap_or("<none>");
    format!(
        "{}:[{}]:{}:{}:{}",
        cfg.host,
        ports.join(","),
        label,
        cfg.endpoint.host,
        cfg.endpoint.payload.len()
    )
}

#[colibri::export]
pub fn format_note(note: NoCloneNote) -> String {
    format!("{}:{}", note.title, note.tags.join("/"))
}

#[test]
fn non_copy_value_structs_round_trip_mutate_and_check_interface() {
    let out = colibri::SharedBuffer::new();
    let mut vm = colibri::Vm::builder().stdout(Box::new(out.clone())).build();
    echo_config::register(&mut vm).unwrap();
    summarize_config::register(&mut vm).unwrap();
    format_note::register(&mut vm).unwrap();

    let text = vm.interface_text();
    assert!(
        text.contains("struct Endpoint { host: str, payload: Bytes }\n"),
        "{text}"
    );
    assert!(
        text.contains("struct Config { host: str, ports: List[int], label: Option[str], endpoint: Endpoint }\n"),
        "{text}"
    );
    assert!(
        text.contains("struct NoCloneNote { title: str, tags: List[str] }\n"),
        "{text}"
    );

    let iface = Interface::from_text("cfg.cbi", &text).unwrap();
    assert_eq!(iface.canonical_text(), text);

    vm.load_source(
        "cfg.colibri",
        r#"
fn build(host: str, port: int) -> Config {
    return Config {
        host: host,
        ports: [port, port + 1],
        label: some("primary"),
        endpoint: Endpoint { host: "127.0.0.1", payload: "hi".to_bytes() },
    }
}

fn bump(mut cfg: Config, extra: int) -> Config {
    cfg.host = "updated.local"
    cfg.ports.push(extra)
    cfg.label = none
    return echo_config(cfg)
}

fn main() {
    let c = build("api.local", 8080)
    print(summarize_config(c))
    let updated = bump(c, 9090)
    print(summarize_config(updated))
    print(format_note(NoCloneNote { title: "hello", tags: ["a", "b"] }))
}
"#,
    )
    .unwrap_or_else(|e| panic!("{}", e.render(false)));
    vm.run_main().unwrap();
    assert_eq!(
        out.contents(),
        "api.local:[8080,8081]:primary:127.0.0.1:2\nupdated.local:[8080,8081,9090]:<none>:127.0.0.1:2\nhello:a/b\n"
    );

    let bump = vm.get_fn::<(Config, i64), Config>("bump").unwrap();
    let input = Config {
        host: "rust.local".to_string(),
        ports: vec![80, 443],
        label: Some("prod".to_string()),
        endpoint: Endpoint {
            host: "10.0.0.1".to_string(),
            payload: colibri::Bytes(vec![1, 2, 3]),
        },
    };
    let returned = bump.call(&mut vm, (input, 8443)).unwrap();
    assert_eq!(
        returned,
        Config {
            host: "updated.local".to_string(),
            ports: vec![80, 443, 8443],
            label: None,
            endpoint: Endpoint {
                host: "10.0.0.1".to_string(),
                payload: colibri::Bytes(vec![1, 2, 3]),
            },
        }
    );
}

/// A 2D point exported by value with methods.
#[colibri::export(value)]
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Point2 {
    pub x: f32,
    pub y: f32,
}

#[colibri::export]
impl Point2 {
    /// Builds a point at `(x, y)`.
    pub fn new(x: f32, y: f32) -> Point2 {
        Point2 { x, y }
    }

    /// Translates the point by `(dx, dy)`.
    pub fn translated(&self, dx: f32, dy: f32) -> Point2 {
        Point2 {
            x: self.x + dx,
            y: self.y + dy,
        }
    }

    /// Squared Euclidean length.
    pub fn len_sq(&self) -> f32 {
        self.x * self.x + self.y * self.y
    }
}

/// Computes a greeting with optional defaults.
#[colibri::export]
pub fn format_greeting(who: &str, times: i64, prefix: Option<String>) -> String {
    let head = prefix.unwrap_or_else(|| "hi".to_string());
    let repeated: Vec<&str> = std::iter::repeat_n(who, times.max(0) as usize).collect();
    format!("{head}: {}", repeated.join(","))
}

#[test]
fn value_struct_methods_and_doc_comments_work_end_to_end() {
    let out = colibri::SharedBuffer::new();
    let mut vm = colibri::Vm::builder().stdout(Box::new(out.clone())).build();
    vm.register_value_methods::<Point2>().unwrap();
    format_greeting::register(&mut vm)
        .unwrap()
        .default("times", 2_i64)
        .unwrap()
        .default("prefix", None::<String>)
        .unwrap();

    let text = vm.interface_text();
    assert!(
        text.contains("/// A 2D point exported by value with methods.\nstruct Point2"),
        "{text}"
    );
    assert!(
        text.contains("/// Builds a point at `(x, y)`.\n    fn new(x: f32, y: f32) -> Point2"),
        "{text}"
    );
    assert!(text.contains("/// Translates the point by `(dx, dy)`.\n    fn translated(self, dx: f32, dy: f32) -> Point2"), "{text}");
    assert!(text.contains("/// Computes a greeting with optional defaults.\nfn format_greeting(who: str, times: int = 2, prefix: Option[str] = none) -> str"), "{text}");

    let iface = Interface::from_text("points.cbi", &text).unwrap();
    assert_eq!(iface.canonical_text(), text);

    vm.load_source(
        "points.colibri",
        r#"
fn main() {
    let p = Point2.new(3.0, 4.0)
    let q = p.translated(1.0, dy: -2.0)
    print("{p.len_sq()} {q.x} {q.y}")
    print(format_greeting("colibri"))
    print(format_greeting("rust", prefix: some("yo"), times: 1))
}
"#,
    )
    .unwrap_or_else(|e| panic!("{}", e.render(false)));
    vm.run_main().unwrap();
    assert_eq!(
        out.contents(),
        "25.0 4.0 2.0\nhi: colibri,colibri\nyo: rust\n"
    );
}

#[test]
fn value_struct_methods_in_named_module_and_manual_value_builder_with_defaults() {
    #[colibri::export(value)]
    #[derive(Clone, Debug, PartialEq)]
    struct CounterVal {
        pub count: i64,
    }

    let out = colibri::SharedBuffer::new();
    let mut vm = colibri::Vm::builder().stdout(Box::new(out.clone())).build();
    {
        let mut m = vm.module("geom");
        m.register_value_methods::<Point2>().unwrap();
        m.register_value_methods_with::<CounterVal>(|d| {
            d.static_fn("make", ["count"], |count: i64| CounterVal { count })
                .default("count", 5_i64)
                .doc("Creates a counter value.");
            d.method("add", ["delta"], |this: &CounterVal, delta: i64| {
                this.count + delta
            })
            .default("delta", 10_i64);
            d.method_owned("double", [], |this: CounterVal| CounterVal {
                count: this.count * 2,
            });
        })
        .unwrap();
    }

    let text = vm.module("geom").interface_text();
    let iface = Interface::from_text("geom.cbi", &text).unwrap();
    assert_eq!(iface.canonical_text(), text);

    vm.load_source(
        "use_geom.colibri",
        r#"
import geom

fn main() {
    let p = geom.Point2.new(1.0, 2.0)
    let c = geom.CounterVal.make().double()
    print("{p.len_sq()} {c.add()}")
}
"#,
    )
    .unwrap_or_else(|e| panic!("{}", e.render(false)));
    vm.run_main().unwrap();
    assert_eq!(out.contents(), "5.0 20\n");
}

// (`&mut self` on a `#[colibri::export(value)]` type does not build: the macro checks it
// with a constant assertion; see the tests of `colibri-bind`.)
#[test]
fn invalid_defaults_fail_cleanly() {
    let mut vm = colibri::Vm::new();
    let bad_default = vm
        .register_fn_named("f", ["x"], |x: i8| x)
        .unwrap()
        .default("x", 999_i64)
        .err()
        .unwrap();
    assert!(
        matches!(bad_default, colibri::Error::Registration { ref message, .. } if message.contains("does not fit in `i8`")),
        "unexpected error: {bad_default:?}"
    );
}

mod field_default_fixtures {
    use colibri_runtime as colibri;

    #[colibri::export(value)]
    #[derive(Clone, Debug, PartialEq)]
    pub struct ServerConfig {
        pub name: String,
        #[colibri(default = "localhost")]
        pub host: String,
        #[colibri(default = 8080)]
        pub port: i64,
        #[colibri(default = -2)]
        pub offset: i64,
        #[colibri(default = 1.5)]
        pub rate: f64,
        #[colibri(default = -0.5)]
        pub bias: f64,
        #[colibri(default = false)]
        pub tls: bool,
        #[colibri(default = none)]
        pub tag: Option<String>,
    }

    #[colibri::export]
    pub fn summarize_config(cfg: ServerConfig) -> String {
        format!(
            "{}:{}:{}:{}:{}:{}:{}:{:?}",
            cfg.name, cfg.host, cfg.port, cfg.offset, cfg.rate, cfg.bias, cfg.tls, cfg.tag
        )
    }

    #[colibri::export]
    pub fn echo_config(cfg: ServerConfig) -> ServerConfig {
        cfg
    }

    #[colibri::export(value)]
    pub struct BadFieldDefault {
        #[colibri(default = 999)]
        pub byte: i8,
    }
}

#[test]
fn value_struct_field_defaults_work_end_to_end_and_validate_types() {
    use field_default_fixtures::{BadFieldDefault, ServerConfig, echo_config, summarize_config};

    let out = colibri::SharedBuffer::new();
    let mut vm = colibri::Vm::builder().stdout(Box::new(out.clone())).build();
    summarize_config::register(&mut vm).unwrap();
    echo_config::register(&mut vm).unwrap();

    let text = vm.interface_text();
    assert!(
        text.contains(
            "struct ServerConfig { name: str, host: str = \"localhost\", port: int = 8080, offset: int = -2, rate: float = 1.5, bias: float = -0.5, tls: bool = false, tag: Option[str] = none }\n"
        ),
        "{text}"
    );
    let iface = Interface::from_text("host.cbi", &text).unwrap();
    assert_eq!(iface.canonical_text(), text);

    vm.load_source(
        "cfg.colibri",
        r#"
fn round_trip(c: ServerConfig) -> ServerConfig => echo_config(c)

fn main() {
    let a = ServerConfig { name: "app" }
    let b = ServerConfig { name: "prod", port: 443, tls: true, tag: some("v1") }
    print(summarize_config(a))
    print(summarize_config(b))
}
"#,
    )
    .unwrap_or_else(|e| panic!("{}", e.render(false)));
    vm.run_main().unwrap();
    assert_eq!(
        out.contents(),
        "app:localhost:8080:-2:1.5:-0.5:false:None\nprod:localhost:443:-2:1.5:-0.5:true:Some(\"v1\")\n"
    );

    let rt = vm
        .get_fn::<(ServerConfig,), ServerConfig>("round_trip")
        .unwrap();
    let input = ServerConfig {
        name: "rust".to_string(),
        host: "127.0.0.1".to_string(),
        port: 9000,
        offset: -1,
        rate: 2.0,
        bias: 0.25,
        tls: true,
        tag: Some("ok".to_string()),
    };
    assert_eq!(rt.call(&mut vm, (input.clone(),)).unwrap(), input);

    // Incompatible field default fails cleanly at registration time.
    let mut bad_vm = colibri::Vm::new();
    let err = bad_vm.register_type::<BadFieldDefault>().unwrap_err();
    assert!(
        matches!(err, colibri::Error::Registration { ref message, .. } if message.contains("does not fit in `i8`")),
        "unexpected error: {err:?}"
    );
}

mod data_enum_fixtures {
    use colibri_runtime as colibri;

    #[colibri::export(value)]
    #[derive(Clone, Debug, PartialEq)]
    pub struct PointVal {
        pub x: i64,
        pub y: i64,
    }

    #[colibri::export(value)]
    #[derive(Clone, Debug, PartialEq)]
    pub enum Event {
        Idle,
        Text(String),
        Move(i64, i64),
        Place { at: PointVal, cx: Vec<String> },
    }

    #[colibri::export]
    impl Event {
        pub fn tag(&self) -> String {
            match self {
                Event::Idle => "idle".to_string(),
                Event::Text(s) => format!("text:{s}"),
                Event::Move(dx, dy) => format!("move:{dx},{dy}"),
                Event::Place { at, cx } => format!("place:{},{}:{}", at.x, at.y, cx.join("+")),
            }
        }
    }

    #[colibri::export(value)]
    #[derive(Clone, Debug, PartialEq)]
    pub enum TreeExpr {
        Lit(i64),
        List(Vec<TreeExpr>),
    }

    #[colibri::export]
    pub fn forward_event(ev: Event) -> Event {
        ev
    }

    #[colibri::export]
    pub fn sum_tree(t: TreeExpr) -> i64 {
        match t {
            TreeExpr::Lit(n) => n,
            TreeExpr::List(xs) => xs.into_iter().map(sum_tree).sum(),
        }
    }
}

#[test]
fn data_carrying_enums_round_trip_and_match_end_to_end() {
    use data_enum_fixtures::{Event, PointVal, forward_event, sum_tree};

    let out = colibri::SharedBuffer::new();
    let mut vm = colibri::Vm::builder().stdout(Box::new(out.clone())).build();
    {
        let mut m = vm.module("events");
        m.register_value_methods::<Event>().unwrap();
        m.add_fn(forward_event::export).unwrap();
        m.add_fn(sum_tree::export).unwrap();
    }

    let text = vm.module("events").interface_text();
    assert!(
        text.contains(
            "enum Event { Idle, Text(str), Move(int, int), Place(at: PointVal, cx: List[str]) }\n"
        ),
        "{text}"
    );
    assert!(
        text.contains("enum TreeExpr { Lit(int), List(List[TreeExpr]) }\n"),
        "{text}"
    );
    let iface = Interface::from_text("events.cbi", &text).unwrap();
    assert_eq!(iface.canonical_text(), text);

    vm.load_source(
        "use_events.colibri",
        r#"
import events

fn format_event(ev: events.Event) -> str {
    return match ev {
        events.Event.Idle => "idle",
        events.Event.Text(s) => "t:" + s,
        events.Event.Move(x, y) => "m:{x},{y}",
        events.Event.Place(at: p, cx: tags) => "p:{p.x},{p.y}:{tags.len()}",
    }
}

fn echo_event(ev: events.Event) -> events.Event => events.forward_event(ev)

fn main() {
    let a = events.forward_event(events.Event.Idle)
    let b = events.forward_event(events.Event.Text("hi"))
    let c = events.forward_event(events.Event.Move(3, -4))
    let d = events.forward_event(events.Event.Place(at: events.PointVal { x: 7, y: 8 }, cx: ["one", "two"]))
    print("{format_event(a)}|{b.tag()}|{format_event(c)}|{d.tag()}|{format_event(d)}")
    let tree = events.TreeExpr.List([events.TreeExpr.Lit(10), events.TreeExpr.List([events.TreeExpr.Lit(20), events.TreeExpr.Lit(12)])])
    print(events.sum_tree(tree))
}
"#,
    )
    .unwrap_or_else(|e| panic!("{}", e.render(false)));
    vm.run_main().unwrap();
    assert_eq!(
        out.contents(),
        "idle|text:hi|m:3,-4|place:7,8:one+two|p:7,8:2\n42\n"
    );

    let echo = vm.get_fn::<(Event,), Event>("echo_event").unwrap();
    let sample = Event::Place {
        at: PointVal { x: 9, y: 10 },
        cx: vec!["x".to_string(), "y".to_string()],
    };
    assert_eq!(echo.call(&mut vm, (sample.clone(),)).unwrap(), sample);
}

#[test]
fn cyclic_value_enum_conversion_returns_error_instead_of_stack_overflow() {
    use data_enum_fixtures::sum_tree;

    let mut vm = colibri::Vm::builder().build();
    vm.module("events").add_fn(sum_tree::export).unwrap();
    vm.load_source(
        "main.colibri",
        r#"import events
fn main() {
    let items: List[events.TreeExpr] = []
    let node = events.TreeExpr.List(items)
    items.push(node)
    print(events.sum_tree(node))
}
"#,
    )
    .unwrap_or_else(|e| panic!("{}", e.render(false)));

    let err = vm
        .run_main()
        .expect_err("cyclic List[TreeExpr] must fail conversion cleanly");
    let text = err.to_string();
    assert!(
        text.contains("nested too deeply"),
        "expected recursion depth error, got: {text}"
    );
}

mod cross_module_value_methods_fixtures {
    use super::*;

    #[colibri::export(value)]
    #[derive(Clone, Debug, PartialEq)]
    pub struct LocalTag {
        pub code: i64,
    }

    #[colibri::export(value)]
    #[derive(Clone, Debug, PartialEq)]
    pub struct SharedVal {
        pub n: i64,
    }

    #[colibri::export]
    pub fn make_tag(code: i64) -> LocalTag {
        LocalTag { code }
    }

    #[colibri::export]
    pub fn consume_shared(v: SharedVal) -> i64 {
        v.n
    }
}

#[test]
fn shared_value_methods_resolve_in_declaring_scope_and_reject_duplicates() {
    use cross_module_value_methods_fixtures::{LocalTag, SharedVal, consume_shared, make_tag};

    let out = colibri::SharedBuffer::new();
    let mut vm = colibri::Vm::builder().stdout(Box::new(out.clone())).build();
    {
        let mut ma_types = vm.module("a_types");
        ma_types.add_fn(make_tag::export).unwrap();
    }
    {
        let mut md = vm.module("d_methods");
        md.register_value_methods_with::<SharedVal>(|t| {
            t.method("tag", [], |s: &SharedVal| LocalTag { code: s.n + 10 });
        })
        .unwrap();
    }
    {
        let mut mc = vm.module("c_owner");
        mc.uses("a_types").unwrap();
        mc.add_fn(consume_shared::export).unwrap();
    }

    let iface_c = vm.module("c_owner").interface_text();
    assert!(
        iface_c.contains("fn tag(self) -> a_types.LocalTag"),
        "expected declaring scope `d_methods` to qualify LocalTag as a_types.LocalTag in module `c_owner`:\n{iface_c}"
    );

    vm.load_source(
        "main.colibri",
        r#"import c_owner
fn main() {
    let v = c_owner.SharedVal { n: 5 }
    print(v.tag().code)
    print(c_owner.consume_shared(v))
}
"#,
    )
    .unwrap_or_else(|e| panic!("{}", e.render(false)));
    vm.run_main().unwrap();
    assert_eq!(out.contents(), "15\n5\n");

    // Duplicate register_value_methods_with in the same module must error instead of silently dropping.
    let mut dup_vm = colibri::Vm::builder().build();
    let mut m = dup_vm.module("m");
    m.register_value_methods_with::<SharedVal>(|t| {
        t.method("first", [], |s: &SharedVal| s.n);
    })
    .unwrap();
    let err = m
        .register_value_methods_with::<SharedVal>(|t| {
            t.method("second", [], |s: &SharedVal| s.n * 2);
        })
        .expect_err("duplicate register_value_methods_with should return an error");
    assert!(
        err.to_string().contains("have already been registered"),
        "unexpected duplicate error: {err}"
    );
}

/// The parameter descriptor of the audio-plugin spike (issue 261): a value struct with `String`
/// fields that is neither `Copy` nor `Clone`, with an exported `impl`.
#[colibri::export(value)]
#[derive(Debug, PartialEq)]
pub struct ParamDesc {
    pub id: i64,
    pub name: String,
    pub min: f64,
    pub max: f64,
    pub default: f64,
    pub flags: i64,
}

#[colibri::export]
impl ParamDesc {
    /// A parameter from 0 to 1.
    pub fn unit(id: i64, name: String) -> ParamDesc {
        ParamDesc {
            id,
            name,
            min: 0.0,
            max: 1.0,
            default: 0.5,
            flags: 0,
        }
    }

    pub fn label(&self) -> String {
        format!("{} ({}..{})", self.name, self.min, self.max)
    }
}

#[colibri::export]
pub fn host_params() -> Vec<ParamDesc> {
    vec![ParamDesc::unit(9, "mix".to_string())]
}

#[test]
fn a_value_struct_that_is_neither_copy_nor_clone_crosses_both_ways() {
    let mut vm = colibri::Vm::builder().build();
    vm.register_value_methods::<ParamDesc>().unwrap();
    host_params::register(&mut vm).unwrap();
    vm.load_source(
        "params.colibri",
        r#"
fn params() -> List[ParamDesc] {
    let mut ps = host_params()
    ps.push(ParamDesc { id: 1, name: "gain", min: -60.0, max: 6.0, default: 0.0, flags: 1 })
    ps.push(ParamDesc.unit(2, "pan"))
    return ps
}

fn first() -> ParamDesc => params()[1]

fn maybe(n: int) -> ParamDesc? => if n > 0 { some(ParamDesc.unit(n, "n")) } else { none }

fn label(p: ParamDesc) -> str => p.label()
"#,
    )
    .unwrap_or_else(|e| panic!("{}", e.render(false)));
    let params = vm.get_fn::<(), Vec<ParamDesc>>("params").unwrap();
    let got = params.call(&mut vm, ()).unwrap();
    assert_eq!(
        got.iter().map(|p| p.name.as_str()).collect::<Vec<_>>(),
        ["mix", "gain", "pan"]
    );
    assert_eq!(
        got[1],
        ParamDesc {
            id: 1,
            name: "gain".to_string(),
            min: -60.0,
            max: 6.0,
            default: 0.0,
            flags: 1,
        }
    );
    let first = vm.get_fn::<(), ParamDesc>("first").unwrap();
    assert_eq!(first.call(&mut vm, ()).unwrap().name, "gain");
    let maybe = vm.get_fn::<(i64,), Option<ParamDesc>>("maybe").unwrap();
    assert_eq!(maybe.call(&mut vm, (3,)).unwrap().map(|p| p.id), Some(3));
    assert_eq!(maybe.call(&mut vm, (0,)).unwrap(), None);
    let label = vm.get_fn::<(ParamDesc,), String>("label").unwrap();
    let pan = ParamDesc::unit(2, "pan".to_string());
    assert_eq!(label.call(&mut vm, (pan,)).unwrap(), "pan (0..1)");
}

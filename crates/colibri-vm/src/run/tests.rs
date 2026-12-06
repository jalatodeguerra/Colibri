use crate::{Options, run_source_with};

#[test]
fn list_set_at_fast_and_slow_paths_preserve_hooks_guards_and_errors() {
    let ok_src = "class Res {
    id: int
}
impl Drop for Res {
    fn drop(self) {
        print(\"drop {self.id}\")
    }
}
fn main() {
    let mut xs = [1, 2, 3]
    xs[1] = 20
    print(\"{xs[0]} {xs[1]} {xs[2]}\")

    let mut ss = [\"a\", \"b\"]
    ss[0] = \"z\"
    print(\"{ss[0]} {ss[1]}\")

    let mut rs = [Res { id: 1 }, Res { id: 2 }]
    rs[0] = Res { id: 3 }
    print(\"replaced\")
}
";
    let out = run_source_with(ok_src, &Options::default());
    assert_eq!(out.panic, None);
    assert_eq!(
        out.stdout,
        "1 20 3\nz b\ndrop 1\nreplaced\ndrop 3\ndrop 2\n"
    );

    // Hook panic when replacing a class element surfaces at the statement end with exact line.
    let hook_panic_src = "class Bomb {
    id: int
}
impl Drop for Bomb {
    fn drop(self) {
        if self.id == 1 { panic(\"boom\") }
    }
}
fn main() {
    let mut bs = [Bomb { id: 1 }, Bomb { id: 2 }]
    bs[0] = Bomb { id: 3 }
    print(\"after\")
}
";
    let o = run_source_with(hook_panic_src, &Options::default());
    assert_eq!(o.panic.as_deref(), Some("boom"));
    assert_eq!(o.stdout, "");
    assert_eq!(o.trace, vec![("Bomb.drop".to_string(), 6)]);

    // Out-of-bounds and guard violation fall back cleanly to op_elem.
    let oob = run_source_with(
        "fn main() {\n    let mut xs = [1, 2]\n    xs[5] = 9\n}\n",
        &Options::default(),
    );
    assert!(oob.panic.as_deref().unwrap_or("").contains("out of bounds"));
    assert_eq!(oob.trace[0], ("main".to_string(), 3));

    let neg = run_source_with(
        "fn main() {\n    let mut xs = [1, 2]\n    xs[-1] = 9\n}\n",
        &Options::default(),
    );
    assert!(neg.panic.as_deref().unwrap_or("").contains("out of bounds"));
    assert_eq!(neg.trace[0], ("main".to_string(), 3));

    let guarded = run_source_with(
        "fn main() {\n    let mut xs = [1, 2]\n    for _ in xs {\n        xs[0] = 9\n    }\n}\n",
        &Options::default(),
    );
    assert!(
        guarded
            .panic
            .as_deref()
            .unwrap_or("")
            .contains("modified during iteration")
    );
    assert_eq!(guarded.trace[0], ("main".to_string(), 4));
}

#[test]
fn map_set_at_fast_and_slow_paths_preserve_hooks_guards_and_non_plain_keys() {
    let ok_src = "class Res {
    id: int
}
impl Drop for Res {
    fn drop(self) {
        print(\"drop {self.id}\")
    }
}
fn main() {
    let mut mi = {1: 10, 2: 20}
    mi[2] = 200
    mi[3] = 300
    print(\"{mi[1]} {mi[2]} {mi[3]}\")

    let mut ms = {\"a\": \"x\"}
    ms[\"a\"] = \"y\"
    ms[\"b\"] = \"z\"
    print(\"{ms[\"a\"]} {ms[\"b\"]}\")

    let mut mr = {\"k\": Res { id: 1 }}
    mr[\"k\"] = Res { id: 2 }
    print(\"after\")

    let mut mt: Map[(int, int), int] = {(1, 2): 7}
    mt[(1, 2)] = 8
    mt[(3, 4)] = 9
    print(\"{mt[(1, 2)]} {mt[(3, 4)]}\")
}
";
    let out = run_source_with(ok_src, &Options::default());
    assert_eq!(out.panic, None);
    assert_eq!(out.stdout, "10 200 300\ny z\ndrop 1\nafter\n8 9\ndrop 2\n");

    let hook_panic_src = "class Bomb {
    id: int
}
impl Drop for Bomb {
    fn drop(self) {
        if self.id == 1 { panic(\"map_boom\") }
    }
}
fn main() {
    let mut bm = {\"k\": Bomb { id: 1 }}
    bm[\"k\"] = Bomb { id: 2 }
    print(\"after\")
}
";
    let o = run_source_with(hook_panic_src, &Options::default());
    assert_eq!(o.panic.as_deref(), Some("map_boom"));
    assert_eq!(o.stdout, "");
    assert_eq!(o.trace, vec![("Bomb.drop".to_string(), 6)]);

    let guarded = run_source_with(
        "fn main() {\n    let mut m = {\"a\": 1}\n    for _ in m {\n        m[\"a\"] = 2\n    }\n}\n",
        &Options::default(),
    );
    assert!(
        guarded
            .panic
            .as_deref()
            .unwrap_or("")
            .contains("modified during iteration")
    );
    assert_eq!(guarded.trace[0], ("main".to_string(), 4));
}

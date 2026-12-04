//! The `Drop` hook of a class is found by type id (a table indexed by it), and the prelude's
//! handle classes are told apart from user classes by their id. With one `Drop` type among
//! many plain classes, only that type's hook runs, once per object, in order.

use colibri_vm::{Options, run_source_with};

const SRC: &str = r#"
class Plain { n: int }
class Other { n: int }
class Hooked { name: str }

impl Drop for Hooked {
    fn drop(self) {
        print("drop {self.name}")
    }
}

class Holder { h: Hooked, p: Plain }

fn main() {
    let mut keep: List[Plain] = []
    for i in 0..50 {
        keep.push(Plain { n: i })
        let o = Other { n: i }
        if i % 25 == 0 {
            let h = Hooked { name: "loop{i}" }
            print("made {h.name} {o.n}")
        }
    }
    let holder = Holder { h: Hooked { name: "held" }, p: Plain { n: 1 } }
    print("holder {holder.p.n}")
    let ch: Channel[int] = Channel()
    ch.send(1)
    print(ch.recv())
    print(keep.len())
}
"#;

#[test]
fn only_the_class_with_a_drop_hook_runs_one() {
    let out = run_source_with(SRC, &Options::default());
    assert!(out.panic.is_none(), "{:?}", out.panic);
    let want =
        "made loop0 0\ndrop loop0\nmade loop25 25\ndrop loop25\nholder 1\nsome(1)\n50\ndrop held\n";
    assert_eq!(out.stdout, want);
}

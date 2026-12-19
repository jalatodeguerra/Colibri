//! Strings in compiled code (plan 3.1 b, design 6.2 and 7.4.6): a string literal and a `const`
//! string as a value that is passed along or compared, a `str` field of a class object, and a
//! `str` element of a list.
//!
//! A `str` is two machine values, the address of its first byte and its length. A literal is the
//! object's own read-only bytes, a `const` string is read through the const table (the entry holds
//! the address of the instance's `Value::Str`), a field or an element is read from its `Value`,
//! and `==` and `!=` are the `str_eq` slot of the runtime table. Nothing of it counts, allocates
//! or frees.
//!
//! Every test runs compiled and in the interpreter and compares result, fault and state (the
//! differential runner of `diff.rs`, or `Harness::check`). The positive controls switch a defect
//! on in the lowering (`Mutation::Str*`) and require that the same tests see it.

use colibri_core::value::Value as CoValue;
use colibri_rt_abi::{FAULT_ASSERT, FAULT_BOUNDS, FAULT_NONE, FAULT_OVERFLOW, FAULT_PANIC};

use super::Options;
use super::diff::{Miss, Report, Spec, run_program};
use super::lower::Mutation;
use super::tests::{Arg, Harness, INTS, Outcome, Setup, refusal};

pub(super) const SRC: &str = r#"
const NAME = "abc"
const EMPTY = ""
const WORDS = ["abc", "", "abcd", "héllo", "ab"]
const LONG = "the quick brown fox jumps over the lazy dog, again and again and again"

fn make_name() -> str { return "ab" + "c" }
// Built when the module starts, so its bytes are a fresh allocation, not the program text.
const BUILT = make_name()

// An interface whose method takes a string, two classes that implement it, and a method of a class
// that takes two: the strings cross a `Dyn` call and a method call as two machine values each.
interface Namer { fn is_name(self, s: str) -> bool }
class Plain { name: str }
class Quoted { name: str }
impl Namer for Plain { fn is_name(self, s: str) -> bool => self.name == s }
impl Namer for Quoted { fn is_name(self, s: str) -> bool => s == "abc" || self.name != s }
class Tag { name: str, other: str, n: int, words: List[str], who: Namer }
impl Tag {
    fn both(self, a: str, b: str) -> bool { return self.name == a && self.other == b }
    fn count_of(self, w: str, v: str) -> int {
        let mut c = 0
        for x in self.words {
            if x == w { c += 1 }
            if x == v { c += 10 }
        }
        return c
    }
}
class Hold { tags: List[Tag] }

// What the constructors pick from: equal strings, a prefix and its extension, the empty string,
// two multi-byte characters, the same letters in another case, and a long one.
fn pool(i: int) -> str {
    let ws = ["abc", "", "abcd", "héllo", "ab", "abd", "ABC", "the quick brown fox jumps over the lazy dog, again and again and again", "héllp", "boom"]
    return ws[((i % 10) + 10) % 10]
}
// The tag `k` has the pool's string `k` for its name, another for `other`, and every pool string in
// its list: the graph of a session holds all of them, and a root picks one by an index.
fn mk_tag(k: int) -> Tag {
    let mut ws: List[str] = []
    for i in 0..10 { ws.push(pool(i)) }
    ws.push("abc")
    ws.push("")
    return Tag { name: pool(k), other: pool(k * 3 + 1), n: k, words: ws, who: mk_namer(k) }
}
fn mk_namer(k: int) -> Namer {
    if k % 2 == 0 { return Plain { name: pool(k + 1) } }
    return Quoted { name: pool(k) }
}
fn mk_hold() -> Hold {
    let mut ts: List[Tag] = []
    for k in 0..10 { ts.push(mk_tag(k)) }
    return Hold { tags: ts }
}

fn is_abc(s: str) -> bool => s == "abc"
fn differs(a: str, b: str) -> bool => a != b
fn same(a: str, b: str) -> bool => a == b

// The row of the allocation table (`string_literal_and_const_compared`), its state passed in.
fn row(i: int) -> int {
    let mut a = 0
    for k in 0..100 {
        if NAME == "abc" { a += 1 }
        if is_abc("abc") && is_abc(NAME) { a += 1 }
    }
    return a + i
}

// A field against a literal, against a `const`, against another field.
fn name_is_abc(t: Tag) -> int {
    if t.name == "abc" { return 1 }
    return 0
}
fn name_is_const(t: Tag) -> int {
    if t.name == NAME { return 1 }
    return 0
}
fn name_is_not_empty(t: Tag) -> int {
    if t.name != EMPTY { return 1 }
    return 0
}
fn name_is_long(t: Tag) -> int {
    if t.name == LONG { return 1 }
    return 0
}
fn same_fields(t: Tag) -> bool => t.name == t.other
fn different_fields(t: Tag) -> bool => t.name != t.other
// A literal that is not equal to anything the pool has, one that is a prefix of pool entries,
// one with a multi-byte character.
fn literals(t: Tag) -> int {
    let mut a = 0
    if t.name == "abcde" { a += 1 }
    if t.name == "ab" { a += 2 }
    if t.name == "héllo" { a += 4 }
    if t.name == "h" { a += 8 }
    if t.name == "" { a += 16 }
    if "abc" == "abc" { a += 32 }
    if "abc" == "abd" { a += 64 }
    if "abc" != "ab" { a += 128 }
    return a
}
// Strings passed to callees: a field, a literal, a `const`, the same string twice.
fn via_calls(t: Tag) -> int {
    let mut a = 0
    if is_abc(t.name) { a += 1 }
    if is_abc(t.other) { a += 2 }
    if differs(t.name, t.other) { a += 4 }
    if is_abc(NAME) { a += 8 }
    if differs(EMPTY, t.name) { a += 16 }
    if same(t.name, t.name) { a += 32 }
    if same("abc", NAME) { a += 64 }
    if same(LONG, t.other) { a += 128 }
    return a
}
// A list element, with the bounds fault, and a `const` list.
fn word_is_name(t: Tag, i: int) -> int {
    if t.words[i] == t.name { return 1 }
    return 0
}
fn const_word_is_abcd(i: int) -> int {
    if WORDS[i] == "abcd" { return 1 }
    return 0
}
fn const_word_is_name(t: Tag, i: int) -> int {
    let w = WORDS[i]
    if w == t.name { return 1 }
    return 0
}
// `for x in list` over a list of strings: a field's, and a `const` list.
fn count_in_field(t: Tag) -> int {
    let mut c = 0
    for w in t.words {
        if w == t.name { c += 1 }
        if w != "" { c += 10 }
    }
    return c
}
fn count_in_const(t: Tag) -> int {
    let mut c = 0
    for w in WORDS {
        if w == t.name { c += 1 }
        if w != t.other { c += 100 }
    }
    return c
}
fn const_len() -> int { return WORDS.len() }
// Every pair of strings of the list: the bounds faults at both indices.
fn pair(t: Tag, i: int, j: int) -> bool {
    return t.words[i] == t.words[j]
}
fn pair_ne(t: Tag, i: int, j: int) -> bool {
    return t.words[i] != t.words[j]
}
// A `str` that is a literal on one path and a field on the other, and one that changes in a loop.
fn picked(t: Tag, i: int) -> int {
    let s = if i > 0 { "abc" } else { t.name }
    if s == t.other { return 1 }
    return 0
}
fn two_literals(i: int) -> int {
    let s = if i > 0 { "x" } else { "y" }
    if s == "x" { return 1 }
    return 0
}
fn carried(t: Tag, trips: int) -> int {
    let mut cur = "abc"
    let mut n = 0
    for k in 0..trips {
        if cur == t.name { n += 1 }
        if k % 2 == 0 { cur = t.other } else { cur = "ab" }
    }
    return n
}
// The messages of the faults stay literals, next to strings used as values.
fn messages(t: Tag) -> int {
    assert(t.name != "", "A: the name is empty")
    if t.n % 3 == 0 { panic("P: three") }
    return 1
}
fn message_and_value(t: Tag) -> int {
    let m = "boom"
    if t.name == m { panic("P: boom") }
    return 2
}
fn big(t: Tag) -> int {
    if t.name == "abc" { return t.n * 4611686018427387904 }
    return 0
}
fn built_is_abc(i: int) -> int {
    if BUILT == "abc" && BUILT == NAME { return i + 1 }
    return 0
}
// A root that reads a `const` string and nothing else.
fn is_abc_of_nothing() -> bool { return is_abc(NAME) }

// The roots that take the graph: the `Hold` and the index of a tag, then what the function takes.
fn w_name_is_abc(h: Hold, k: int) -> int { return name_is_abc(h.tags[k]) }
fn w_name_is_const(h: Hold, k: int) -> int { return name_is_const(h.tags[k]) }
fn w_name_is_not_empty(h: Hold, k: int) -> int { return name_is_not_empty(h.tags[k]) }
fn w_name_is_long(h: Hold, k: int) -> int { return name_is_long(h.tags[k]) }
fn w_same_fields(h: Hold, k: int) -> bool { return same_fields(h.tags[k]) }
fn w_different_fields(h: Hold, k: int) -> bool { return different_fields(h.tags[k]) }
fn w_literals(h: Hold, k: int) -> int { return literals(h.tags[k]) }
fn w_via_calls(h: Hold, k: int) -> int { return via_calls(h.tags[k]) }
fn w_word_is_name(h: Hold, k: int, i: int) -> int { return word_is_name(h.tags[k], i) }
fn w_const_word_is_name(h: Hold, k: int, i: int) -> int { return const_word_is_name(h.tags[k], i) }
fn w_count_in_field(h: Hold, k: int) -> int { return count_in_field(h.tags[k]) }
fn w_count_in_const(h: Hold, k: int) -> int { return count_in_const(h.tags[k]) }
fn w_picked(h: Hold, k: int, i: int) -> int { return picked(h.tags[k], i) }
fn w_carried(h: Hold, k: int, trips: int) -> int { return carried(h.tags[k], trips) }
fn w_messages(h: Hold, k: int) -> int { return messages(h.tags[k]) }
fn w_message_and_value(h: Hold, k: int) -> int { return message_and_value(h.tags[k]) }
fn w_big(h: Hold, k: int) -> int { return big(h.tags[k]) }
fn w_pair(h: Hold, k: int, i: int, j: int) -> bool { return pair(h.tags[k], i, j) }
fn w_pair_ne(h: Hold, k: int, i: int, j: int) -> bool { return pair_ne(h.tags[k], i, j) }
// A call through the interface with a list element, a field, a literal and a `const`.
fn w_dyn(h: Hold, k: int, i: int) -> bool {
    let t = h.tags[k]
    return t.who.is_name(t.words[i])
}
fn w_dyn_fields(h: Hold, k: int) -> int {
    let t = h.tags[k]
    let mut a = 0
    if t.who.is_name(t.name) { a += 1 }
    if t.who.is_name(t.other) { a += 2 }
    if t.who.is_name("abc") { a += 4 }
    if t.who.is_name(NAME) { a += 8 }
    if t.who.is_name(t.words[k]) { a += 16 }
    return a
}
// A method that takes two strings, and one that loops over a list with two.
fn w_both(h: Hold, k: int, i: int, j: int) -> bool {
    let t = h.tags[k]
    return t.both(t.words[i], t.words[j])
}
fn w_both_fields(h: Hold, k: int) -> bool {
    let t = h.tags[k]
    return t.both(t.name, t.other) || t.both("abc", NAME)
}
fn w_count_of(h: Hold, k: int, i: int) -> int {
    let t = h.tags[k]
    return t.count_of(t.words[i], "")
}
"#;

pub(super) const ROOTS: [&str; 30] = [
    "row",
    "const_word_is_abcd",
    "const_len",
    "two_literals",
    "is_abc_of_nothing",
    "built_is_abc",
    "w_name_is_abc",
    "w_name_is_const",
    "w_name_is_not_empty",
    "w_name_is_long",
    "w_same_fields",
    "w_different_fields",
    "w_literals",
    "w_via_calls",
    "w_word_is_name",
    "w_const_word_is_name",
    "w_count_in_field",
    "w_count_in_const",
    "w_picked",
    "w_carried",
    "w_messages",
    "w_message_and_value",
    "w_big",
    "w_pair",
    "w_pair_ne",
    "w_dyn",
    "w_dyn_fields",
    "w_both",
    "w_both_fields",
    "w_count_of",
];

pub(super) const MAKERS: [&str; 1] = ["mk_hold"];

fn src() -> String {
    SRC.to_string()
}

fn spec<'a>(roots: &'a [&'a str], options: Options) -> Spec<'a> {
    let mut s = Spec::new(roots, &MAKERS);
    s.cap = 400;
    s.seed = 3;
    s.activate = Some("mk_hold");
    s.options = options;
    s
}

fn run(options: Options) -> Report {
    run_program(&src(), &spec(&ROOTS, options), Setup::default())
}

#[test]
fn strings_run_as_the_interpreter_does() {
    let r = run(Options::default());
    r.assert_clean("strings");
    assert!(r.calls > 400, "{} calls", r.calls);
    assert!(
        r.states > 100,
        "{} calls with their state compared",
        r.states
    );
    let faults = |name: &str| r.per_fn.iter().find(|f| f.0 == name).expect("a root").1;
    assert!(faults("w_word_is_name") > 0, "an index past the list");
    assert!(
        faults("const_word_is_abcd") > 0,
        "an index past the const list"
    );
    assert!(faults("w_messages") > 0, "the assert and the panic");
    assert!(
        faults("w_message_and_value") > 0,
        "a name that is `boom`... or not"
    );
    assert!(faults("row") > 0, "a + i overflows");
    assert!(faults("w_big") > 0, "n * 2^62 overflows");
    // The roots that pass strings through a `Dyn` call and a method were called (they compile:
    // a refusal would be a disagreement above) and some of their calls faulted on an index.
    for root in DYN_AND_METHOD_ROOTS {
        assert!(
            r.per_fn.iter().any(|f| f.0 == root),
            "{root} was not called"
        );
    }
    assert!(faults("w_dyn") > 0 && faults("w_both") > 0 && faults("w_count_of") > 0);
    assert!(r.fault_codes[FAULT_BOUNDS as usize] > 0);
    assert!(r.fault_codes[FAULT_ASSERT as usize] > 0);
    assert!(r.fault_codes[FAULT_PANIC as usize] > 0);
    assert!(r.fault_codes[FAULT_OVERFLOW as usize] > 0);
}

#[test]
fn the_same_program_without_inlining_or_promotion_and_in_hook_mode() {
    for options in [
        Options {
            inline: 0,
            ..Options::default()
        },
        Options {
            inline: u16::MAX,
            ..Options::default()
        },
        Options {
            promote: false,
            ..Options::default()
        },
        Options {
            tsan: true,
            ..Options::default()
        },
    ] {
        run(options).assert_clean("strings");
    }
}

/// The compiled results are the right ones, not only the interpreter's: known strings.
#[test]
fn known_strings_give_known_answers() {
    let mut h = Harness::new(
        &src(),
        &["name_is_abc", "literals", "same_fields", "two_literals"],
    );
    let make = |h: &mut Harness, seed: i64| -> CoValue {
        let id = h.fn_id("mk_tag");
        let v = h
            .machine
            .call(&mut h.fiber, id, vec![CoValue::Int(seed)])
            .unwrap();
        h.keep(&v);
        v
    };
    // seed 0: name "abc"; seed 1: "" (and `other` is the pool's entry of 1 + 0, "")...
    let abc = make(&mut h, 0);
    let empty = make(&mut h, 1);
    let abcd = make(&mut h, 2);
    let ab = make(&mut h, 4);
    assert_eq!(
        h.check("name_is_abc", &[Arg::Ref(abc.clone())]),
        Outcome::Int(1)
    );
    for t in [&empty, &abcd, &ab] {
        assert_eq!(
            h.check("name_is_abc", &[Arg::Ref(t.clone())]),
            Outcome::Int(0)
        );
    }
    // `literals`: "abc" == "abc" (32), "abc" != "ab" (128), and for the name: "abc" matches none
    // of the listed; "" is 16; "ab" is 2 (a prefix of "abc" is not "abc").
    assert_eq!(
        h.check("literals", &[Arg::Ref(abc)]),
        Outcome::Int(32 + 128)
    );
    assert_eq!(
        h.check("literals", &[Arg::Ref(empty)]),
        Outcome::Int(32 + 128 + 16)
    );
    assert_eq!(
        h.check("literals", &[Arg::Ref(ab)]),
        Outcome::Int(32 + 128 + 2)
    );
    assert_eq!(h.check("two_literals", &[Arg::Int(1)]), Outcome::Int(1));
    assert_eq!(h.check("two_literals", &[Arg::Int(0)]), Outcome::Int(0));
    let _ = FAULT_NONE;
}

/// The table's row, with the const read through the table of an activated graph.
#[test]
fn the_row_string_literal_and_const_compared() {
    let roots = ["row", "is_abc_of_nothing"];
    let mut s = Spec::new(&roots, &MAKERS);
    s.cap = 100;
    s.activate = Some("mk_hold");
    let r = run_program(&src(), &s, Setup::default());
    r.assert_clean("the row");
    // 100 trips, 2 hits each; the largest `i` overflows in both tiers.
    assert!(r.calls >= INTS.len(), "{} calls", r.calls);
    assert!(
        r.per_fn.iter().find(|f| f.0 == "row").expect("row").1 > 0,
        "the overflow"
    );
}

#[test]
fn what_a_string_may_not_be_stays_refused() {
    // A `str` result: two machine values, which a result cannot be.
    let r = refusal(
        "fn name() -> str { return \"abc\" }\nfn f(i: int) -> int { if name() == \"abc\" { return i } return 0 }\n",
        "f",
    );
    assert!(r.reason.contains("as a result is not compiled"), "{r}");
    // A root takes no `str`, and gives none.
    let r = refusal("fn f(s: str) -> int { return 1 }\n", "f");
    assert!(r.reason.contains("parameter 0 of a root is a `str`"), "{r}");
    // An order of strings has no form (only `==` and `!=` do).
    let r = refusal(
        "fn lt(a: str, b: str) -> bool { return a < b }\nfn f(i: int) -> int { if lt(\"a\", \"b\") { return i } return 0 }\n",
        "f",
    );
    assert_eq!(r.function, "lt", "{r}");
    assert!(r.op.starts_with("Binary"), "{r}");
    // Building a string, a method of a string, a pattern on a string literal.
    let r = refusal(
        "fn f(i: int) -> int {\n    let s = \"a\" + \"b\"\n    return i\n}\n",
        "f",
    );
    assert_eq!(r.line, 2, "{r}");
    let r = refusal(
        "fn f(i: int) -> int {\n    let s = \"abc\"\n    return s.len() + i\n}\n",
        "f",
    );
    assert_eq!(r.line, 3, "{r}");
    let r = refusal(
        "fn f(i: int) -> int {\n    let s = \"abc\"\n    match s {\n        \"abc\" => { return 1 }\n        _ => { return i }\n    }\n}\n",
        "f",
    );
    assert!(r.line >= 3, "{r}");
    // A write of a string to a field or an element is a write of a reference.
    let r = refusal(
        "class T { name: str }\nfn f(t: T) -> int {\n    t.name = \"x\"\n    return 1\n}\nfn g(t: T) -> int { return f(t) }\n",
        "g",
    );
    assert_eq!(r.function, "f", "{r}");
    assert!(r.reason.contains("a write of"), "{r}");
    // An immutable module-level `let` of a string is not frozen data; a `const` is.
    let r = refusal(
        "let NAME = \"abc\"\nfn f(i: int) -> int {\n    if NAME == \"abc\" { return i }\n    return 0\n}\n",
        "f",
    );
    assert!(r.reason.contains("NAME"), "{r}");
}

/// How many times compiled code called the `str_eq` slot, in the test that counts.
static STR_EQ_CALLS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// The crate's `str_eq`, counting its calls.
unsafe extern "C" fn counting_str_eq(a: *const u8, a_len: u64, b: *const u8, b_len: u64) -> u64 {
    STR_EQ_CALLS.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
    // SAFETY: the arguments are the compiled code's own, a `str`'s bytes and length.
    unsafe { colibri_rt_abi::rt::rt_str_eq(a, a_len, b, b_len) }
}

/// Two strings of different lengths are told apart by an inline compare: the slot is called only
/// for a pair of equal lengths (the comment of the lowering says so, and a call of the slot for
/// every comparison gives the same answers, so only a count shows it).
#[test]
fn a_comparison_of_two_lengths_does_not_call_the_slot() {
    use std::sync::atomic::Ordering;
    let src = r#"
fn lens(i: int) -> int {
    let s = "abc"
    let mut a = 0
    if s == "abcd" { a += 1 }
    if "ab" == s { a += 2 }
    if s != "" { a += 4 }
    if s == "abc" { a += 8 }
    if s != "abd" { a += 16 }
    return a + i
}
"#;
    let setup = Setup {
        slot_overrides: vec![(
            colibri_rt_abi::slot::STR_EQ,
            counting_str_eq as unsafe extern "C" fn(*const u8, u64, *const u8, u64) -> u64
                as *const (),
        )],
        ..Setup::default()
    };
    let h = Harness::build(&setup, src, &["lens"]).expect("builds");
    STR_EQ_CALLS.store(0, Ordering::SeqCst);
    let (out, _) = h.run_compiled("lens", &[Arg::Int(0)]);
    assert_eq!(out, Outcome::Int(4 + 8 + 16));
    // `s == "abc"` and `s != "abd"` have equal lengths; the other three do not.
    assert_eq!(STR_EQ_CALLS.load(Ordering::SeqCst), 2);
}

// ---- the controls of the lowering ----

fn miss_of(m: Mutation) -> Report {
    run(Options {
        mutation: m,
        ..Options::default()
    })
}

#[test]
fn control_a_comparison_that_answers_the_other_way_is_seen() {
    let r = miss_of(Mutation::StrEqInverted);
    eprintln!("{} disagreements", r.mismatch_count);
    assert!(r.count(Miss::Result) > 0, "{:?}", r.mismatches);
}

#[test]
fn control_a_comparison_that_ignores_the_second_length_is_seen() {
    let r = miss_of(Mutation::StrIgnoresLength);
    eprintln!("{} disagreements", r.mismatch_count);
    assert!(r.count(Miss::Result) > 0, "{:?}", r.mismatches);
}

/// The roots of strings that cross a `Dyn` call or are the arguments of a method.
const DYN_AND_METHOD_ROOTS: [&str; 5] = [
    "w_dyn",
    "w_dyn_fields",
    "w_both",
    "w_both_fields",
    "w_count_of",
];

/// The comparisons inside a `Dyn` call and a method with string arguments are the lowering's own
/// too: a defect there is seen through these roots alone.
#[test]
fn control_a_defect_is_seen_through_a_dyn_call_and_a_method_of_strings() {
    for m in [Mutation::StrEqInverted, Mutation::StrIgnoresLength] {
        let r = run_program(
            &src(),
            &spec(
                &DYN_AND_METHOD_ROOTS,
                Options {
                    mutation: m,
                    ..Options::default()
                },
            ),
            Setup::default(),
        );
        assert!(r.count(Miss::Result) > 0, "{m:?}: {:?}", r.mismatches);
    }
    let clean = run_program(
        &src(),
        &spec(&DYN_AND_METHOD_ROOTS, Options::default()),
        Setup::default(),
    );
    clean.assert_clean("dyn and method");
}

#[test]
fn control_a_string_read_one_byte_long_is_seen() {
    let r = miss_of(Mutation::StrReadShort);
    eprintln!("{} disagreements", r.mismatch_count);
    assert!(r.count(Miss::Result) > 0, "{:?}", r.mismatches);
}

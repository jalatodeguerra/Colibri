//! `json.schema[T]()`: the schema is checked against what `json.encode` writes and what
//! `json.decode[T]` accepts, by a validator written in Colibri (`support/schema_validator.colibri`)
//! that runs over the schema as a `json.Value`. The golden tests in `tests/golden/std` pin the
//! exact text of the schemas.

use colibri_runtime as colibri;

#[global_allocator]
static ALLOC: colibri::CountingAlloc<std::alloc::System> =
    colibri::CountingAlloc(std::alloc::System);

const VALIDATOR: &str = include_str!("support/schema_validator.colibri");

fn vm_for(source: &str, limit: Option<u64>) -> (colibri::Vm, colibri::SharedBuffer) {
    let out = colibri::SharedBuffer::new();
    let mut builder = colibri::Vm::builder().stdout(Box::new(out.clone()));
    if let Some(limit) = limit {
        builder = builder.memory_limit(limit);
    }
    let mut vm = builder.build();
    colibri_std::install(&mut vm).expect("installs");
    vm.load_source("app/main.colibri", source)
        .unwrap_or_else(|e| panic!("does not compile: {}", e.render(false)));
    (vm, out)
}

/// Runs `import json`, the validator, then `source`; the output lines.
fn run(source: &str) -> Vec<String> {
    let (mut vm, out) = vm_for(&format!("import json\n{VALIDATOR}\n{source}"), None);
    vm.run_main().expect("runs");
    out.contents().lines().map(str::to_string).collect()
}

/// The message of the panic of `source`.
fn panic_of(source: &str, limit: Option<u64>) -> String {
    let (mut vm, _) = vm_for(&format!("import json\n{source}"), limit);
    vm.run_main().expect_err("panics").render(false)
}

/// The types the tests read: every kind of field the schema has a rule for.
const TYPES: &str = r#"
struct Addr { street: str, zip: int? }
struct Player {
    @rename("name") nick: str
    age: u8
    tags: List[str] = []
    @skip_none note: str?
    @skip secret: str = "hidden"
    addr: Addr
    scores: Map[str, float]
    spot: (int, bool)
    initial: char
    any: json.Value
}
enum Color { Red, Green }
enum Shape { Dot, Circle(float), Rect(w: int, h: int?), Poly(int, int) }
struct Tree { label: str, kids: List[Tree] }
struct Node { value: int, next: Node? }
enum Expr { Num(int), Add(List[Expr]), Neg(Expr?) }
struct Boxed[T] { item: T }
struct Dir { name: str, files: List[File] }
struct File { name: str, parent: Dir? }
"#;

const PLAYER: &str = r#"{"name":"Ann","age":3,"addr":{"street":"s"},"scores":{"a":1.5},"spot":[1,true],"initial":"x","any":[1,{"k":null}]}"#;

/// `text` as a Colibri string literal (`{` and `}` start an interpolation there).
fn literal(text: &str) -> String {
    let mut out = String::from("\"");
    for c in text.chars() {
        if matches!(c, '\\' | '"' | '{' | '}') {
            out.push('\\');
        }
        out.push(c);
    }
    out.push('"');
    out
}

/// `(type, document, whether decode accepts it)`. The schema must say the same.
fn cases() -> Vec<(String, String, bool)> {
    let player = |from: &str, to: &str| PLAYER.replace(from, to);
    let mut rows: Vec<(String, String, bool)> = Vec::new();
    let mut add = |ty: &str, doc: &str, ok: bool| rows.push((ty.to_string(), doc.to_string(), ok));
    // Scalars and containers.
    add("int", "3", true);
    add("int", "3.5", false);
    add("int", r#""3""#, false);
    add("u8", "255", true);
    add("u8", "256", false);
    add("u8", "-1", false);
    add("i16", "-32768", true);
    add("i16", "32768", false);
    add("float", "3", true);
    add("float", "3.25", true);
    add("float", "null", false);
    add("bool", "true", true);
    add("bool", "1", false);
    add("str", r#""a""#, true);
    add("str", "1", false);
    add("char", r#""x""#, true);
    add("char", r#""xy""#, false);
    add("char", r#""""#, false);
    add("char", r#""é""#, true);
    add("()", "null", true);
    add("()", "0", false);
    add("int?", "null", true);
    add("int?", "4", true);
    add("int?", r#""4""#, false);
    add("List[int]", "[1,2,3]", true);
    add("List[int]", "[1,2.5]", false);
    add("List[int]", "{}", false);
    add("Map[str, bool]", r#"{"a":true,"b":false}"#, true);
    add("Map[str, bool]", r#"{"a":1}"#, false);
    add("(int, str)", r#"[1,"a"]"#, true);
    add("(int, str)", r#"[1]"#, false);
    add("(int, str)", r#"[1,"a",2]"#, false);
    add("(int, str)", r#"["a",1]"#, false);
    add("json.Value", r#"{"any":[1,null]}"#, true);
    // Structs.
    add("Player", PLAYER, true);
    add("Player", &player(r#""name":"Ann","#, ""), false);
    add("Player", &player(r#""name""#, r#""nick""#), false);
    add("Player", &player(r#""age":3"#, r#""age":300"#), false);
    add("Player", &player(r#""age":3,"#, ""), false);
    add(
        "Player",
        &player(r#""age":3"#, r#""age":3,"tags":["a","b"]"#),
        true,
    );
    add(
        "Player",
        &player(r#""age":3"#, r#""age":3,"tags":[1]"#),
        false,
    );
    add(
        "Player",
        &player(r#""age":3"#, r#""age":3,"tags":null"#),
        false,
    );
    add(
        "Player",
        &player(r#""age":3"#, r#""age":3,"note":"hi""#),
        true,
    );
    add(
        "Player",
        &player(r#""age":3"#, r#""age":3,"note":5"#),
        false,
    );
    add(
        "Player",
        &player(r#""street":"s""#, r#""street":"s","zip":9"#),
        true,
    );
    add(
        "Player",
        &player(r#""street":"s""#, r#""street":"s","zip":null"#),
        true,
    );
    add(
        "Player",
        &player(r#""street":"s""#, r#""street":"s","zip":"9""#),
        false,
    );
    add("Player", &player(r#""street":"s""#, ""), false);
    add(
        "Player",
        &player(r#""initial":"x""#, r#""initial":"xx""#),
        false,
    );
    add(
        "Player",
        &player(r#""spot":[1,true]"#, r#""spot":[true,1]"#),
        false,
    );
    add("Player", &player(r#","any":[1,{"k":null}]"#, ""), false);
    add("Player", "[]", false);
    add("Addr", r#"{"street":"a"}"#, true);
    add("Addr", r#"{"street":1}"#, false);
    // Enums.
    add("Color", r#""Red""#, true);
    add("Color", r#""Blue""#, false);
    add("Color", r#""red""#, false);
    add("Color", r#"{"Red":1}"#, false);
    add("Color", "0", false);
    add("Shape", r#""Dot""#, true);
    add("Shape", r#""Circle""#, false);
    add("Shape", r#"{"Circle":2.5}"#, true);
    add("Shape", r#"{"Circle":"big"}"#, false);
    add("Shape", r#"{"Dot":null}"#, false);
    add("Shape", r#"{"Rect":{"w":1,"h":2}}"#, true);
    add("Shape", r#"{"Rect":{"w":1}}"#, true);
    add("Shape", r#"{"Rect":{"w":1,"h":null}}"#, true);
    add("Shape", r#"{"Rect":{"h":2}}"#, false);
    add("Shape", r#"{"Rect":[1,2]}"#, false);
    add("Shape", r#"{"Poly":[1,2]}"#, true);
    add("Shape", r#"{"Poly":[1]}"#, false);
    add("Shape", r#"{"Poly":[1,2,3]}"#, false);
    add("Shape", r#"{"Poly":1}"#, false);
    add("Shape", r#"{"Circle":1,"Poly":[1,2]}"#, false);
    add("Shape", r#"{}"#, false);
    add("Shape", r#"{"Square":1}"#, false);
    add(
        "List[Shape]",
        r#"["Dot",{"Circle":1},{"Poly":[1,2]}]"#,
        true,
    );
    add("Boxed[Color]", r#"{"item":"Green"}"#, true);
    add("Boxed[Color]", r#"{"item":"Blue"}"#, false);
    add("Boxed[List[int]]", r#"{"item":[1,2]}"#, true);
    add("Boxed[List[int]]", r#"{"item":["a"]}"#, false);
    // Recursive types.
    add("Tree", r#"{"label":"a","kids":[]}"#, true);
    add(
        "Tree",
        r#"{"label":"a","kids":[{"label":"b","kids":[{"label":"c","kids":[]}]}]}"#,
        true,
    );
    add(
        "Tree",
        r#"{"label":"a","kids":[{"label":"b","kids":[{"label":3,"kids":[]}]}]}"#,
        false,
    );
    add("Tree", r#"{"label":"a","kids":[{"label":"b"}]}"#, false);
    add(
        "Node",
        r#"{"value":1,"next":{"value":2,"next":{"value":3}}}"#,
        true,
    );
    add("Node", r#"{"value":1,"next":{"value":"2"}}"#, false);
    add(
        "Expr",
        r#"{"Add":[{"Num":1},{"Neg":{"Num":2}},{"Neg":null}]}"#,
        true,
    );
    add("Expr", r#"{"Add":[{"Num":1},{"Neg":{"Num":"2"}}]}"#, false);
    add("Expr", r#"{"Add":[{"Num":1},"x"]}"#, false);
    add(
        "Dir",
        r#"{"name":"d","files":[{"name":"f","parent":{"name":"d","files":[]}}]}"#,
        true,
    );
    add(
        "Dir",
        r#"{"name":"d","files":[{"name":"f","parent":{"name":1,"files":[]}}]}"#,
        false,
    );
    add(
        "File",
        r#"{"name":"f","parent":{"name":"d","files":[{"name":"g"}]}}"#,
        true,
    );
    add(
        "File",
        r#"{"name":"f","parent":{"name":"d","files":[{"nom":"g"}]}}"#,
        false,
    );
    rows
}

#[test]
fn a_document_validates_against_the_schema_exactly_when_decode_accepts_it() {
    let rows = cases();
    let mut source = format!("{TYPES}\nfn main() {{\n");
    for (ty, doc, _) in &rows {
        source.push_str(&format!("    print(check[{ty}]({}))\n", literal(doc)));
    }
    source.push_str("}\n");
    let lines = run(&source);
    assert_eq!(lines.len(), rows.len(), "{lines:?}");
    let mut wrong = Vec::new();
    for ((ty, doc, ok), line) in rows.iter().zip(&lines) {
        let want = format!("agree {ok}");
        if *line != want {
            wrong.push(format!("{ty} on {doc}: wanted `{want}`, got `{line}`"));
        }
    }
    assert!(wrong.is_empty(), "{}", wrong.join("\n"));
}

#[test]
fn what_encode_writes_validates() {
    let lines = run(&format!(
        r#"{TYPES}
fn good[T](value: T) -> bool {{
    let s = json.schema[T]()
    let text = json.encode(value).expect("encodes")
    return valid(s, s, json.parse(text).expect("parses"))
}}

fn main() {{
    let addr = Addr {{ street: "s", zip: none }}
    let player = Player {{ nick: "Ann", age: 3, tags: ["a"], note: none, secret: "x", addr: addr, scores: {{"a": 1.0}}, spot: (1, true), initial: 'x', any: json.parse("[1]").expect("p") }}
    let noted = Player {{ nick: "Ann", age: 3, tags: [], note: some("n"), secret: "x", addr: Addr {{ street: "s", zip: some(4) }}, scores: {{:}}, spot: (1, true), initial: 'x', any: json.parse("null").expect("p") }}
    print(good(addr))
    print(good(player))
    print(good(noted))
    print(good(Color.Red))
    print(good(Shape.Dot))
    print(good(Shape.Circle(1.5)))
    print(good(Shape.Rect(1, none)))
    print(good(Shape.Rect(1, some(2))))
    print(good(Shape.Poly(1, 2)))
    print(good([Shape.Dot, Shape.Poly(3, 4)]))
    print(good(Boxed {{ item: Color.Green }}))
    print(good(Tree {{ label: "a", kids: [Tree {{ label: "b", kids: [] }}] }}))
    print(good(Node {{ value: 1, next: some(Node {{ value: 2, next: none }}) }}))
    print(good(Expr.Add([Expr.Num(1), Expr.Neg(some(Expr.Num(2))), Expr.Neg(none)])))
    print(good(Dir {{ name: "d", files: [File {{ name: "f", parent: none }}] }}))
    print(good(some(3)))
    print(good(3))
    print(good(2.5))
    print(good("s"))
    print(good('c'))
    print(good((1, "a")))
    print(good([1, 2]))
    print(good({{"a": [1]}}))
}}
"#
    ));
    assert_eq!(lines.len(), 23, "{lines:?}");
    assert!(lines.iter().all(|l| l == "true"), "{lines:?}");
}

#[test]
fn skip_none_writes_no_null_so_the_schema_has_none() {
    let lines = run(&format!(
        r#"{TYPES}
fn main() {{
    let s = json.schema[Player]()
    let note = s.get("properties").expect("p").get("note").expect("note")
    print(note)
    // Decoding still reads a `null` there, as it always did; the schema describes what is written.
    print(valid(s, s, json.parse(r"""{PLAYER_WITH_NULL_NOTE}""").expect("p")))
    print(json.decode[Player](r"""{PLAYER_WITH_NULL_NOTE}""").is_ok())
}}
"#,
        PLAYER_WITH_NULL_NOTE = PLAYER.replace(r#""age":3"#, r#""age":3,"note":null"#),
    ));
    assert_eq!(lines, ["{\"type\":\"string\"}", "false", "true"]);
}

#[test]
fn required_lists_the_fields_decode_needs_in_declaration_order() {
    let lines = run(&format!(
        r#"{TYPES}
struct Defaults {{ a: int, b: int = 1, c: int?, d: str, @skip e: int = 2, @rename("F") f: bool }}
fn main() {{
    let s = json.schema[Defaults]()
    print(s.get("required").expect("r"))
    print(s.get("properties").expect("p").keys())
    print(json.decode[Defaults](r"""{{"a":1,"d":"x","F":true}}""").is_ok())
}}
"#
    ));
    assert_eq!(
        lines,
        [
            "[\"a\",\"d\",\"F\"]",
            "[\"a\", \"b\", \"c\", \"d\", \"F\"]",
            "true"
        ]
    );
}

#[test]
fn a_type_parameter_of_the_caller_is_the_type_of_the_schema() {
    let lines = run(r#"
struct Item { id: int }
fn schema_of[T]() -> json.Value => json.schema[T]()
fn twice[T]() -> json.Value => schema_of[List[T]]()
fn main() {
    print(schema_of[Item]())
    print(twice[Item]())
    let f = schema_of[str]
    print(f())
}
"#);
    assert_eq!(
        lines,
        [
            r#"{"type":"object","properties":{"id":{"type":"integer"}},"required":["id"],"additionalProperties":false}"#,
            r#"{"type":"array","items":{"type":"object","properties":{"id":{"type":"integer"}},"required":["id"],"additionalProperties":false}}"#,
            r#"{"type":"string"}"#,
        ]
    );
}

#[test]
fn the_schema_is_a_value_the_program_can_walk_and_encode() {
    let lines = run(r#"
struct Item { @describe("the id") id: int }
fn main() {
    let s = json.schema[Item]()
    print(s.kind())
    print(s.get("properties").expect("p").get("id").expect("id").get("description").expect("d").as_str())
    print(json.pretty(s).expect("pretty"))
    print(s == json.schema[Item]())
}
"#);
    assert_eq!(lines[0], "map");
    assert_eq!(lines[1], "some(\"the id\")");
    assert_eq!(lines.last().map(String::as_str), Some("true"));
    assert!(lines.iter().any(|l| l == "  \"required\": ["), "{lines:?}");
}

#[test]
fn a_schema_that_would_be_enormous_is_refused() {
    // Each level has two fields of the previous type, so written inline it doubles at each level.
    // Seventeen levels are about 1.5 million nodes, just over the cap: without it the schema is
    // made (a few hundred MiB) and printed, and this fails without running out of memory.
    let mut source = String::from("struct L0 { a: int, b: int }\n");
    for i in 1..=17 {
        source.push_str(&format!("struct L{i} {{ x: L{}, y: L{} }}\n", i - 1, i - 1));
    }
    source.push_str("fn main() { print(json.schema[L17]()) }\n");
    let message = panic_of(&source, None);
    assert!(
        message.contains("the schema of this type is too large"),
        "{message}"
    );
}

#[test]
fn a_generic_type_that_grows_at_each_level_has_no_schema() {
    let message = panic_of(
        "struct Grow[T] { next: Grow[List[T]]? }\nfn main() { print(json.schema[Grow[int]]()) }\n",
        None,
    );
    assert!(message.contains("nests more than 64 levels"), "{message}");
}

#[test]
fn a_schema_is_made_under_a_memory_limit() {
    let (mut vm, out) = vm_for(
        &format!("import json\n{TYPES}\nfn main() {{ print(json.schema[Expr]()) }}\n"),
        Some(1 << 30),
    );
    vm.run_main().expect("runs");
    assert!(out.contents().starts_with("{\"$ref\":\"#/$defs/Expr\""));
}

#[test]
fn a_big_schema_is_refused_by_the_memory_limit_before_it_is_made() {
    // About 1.5 million nodes, a few hundred MiB: far more than the limit lets the program have.
    // The memory limit stops the call early instead of letting it build up to the size cap.
    let mut source = String::from("import json\nstruct L0 { a: int, b: int }\n");
    for i in 1..=17 {
        source.push_str(&format!("struct L{i} {{ x: L{}, y: L{} }}\n", i - 1, i - 1));
    }
    source.push_str("fn main() { print(json.schema[L17]()) }\n");
    let (mut vm, _) = vm_for(&source, Some(32 << 20));
    let res = vm.run_main();
    assert!(
        matches!(res, Err(colibri::Error::MemoryLimit { .. })),
        "{:?}",
        res.map_err(|e| e.render(false))
    );
}

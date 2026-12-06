//! Integration tests for `args.Parser`, `args.Parsed`, and `args.Error`.

use colibri_runtime as colibri;
use colibri_std::StdConfig;

fn run_with_args(args: &[&str], source: &str) -> String {
    let out = colibri::SharedBuffer::new();
    let mut vm = colibri::Vm::builder().stdout(Box::new(out.clone())).build();
    let config = StdConfig {
        args: args.iter().map(|s| (*s).to_string()).collect(),
        ..StdConfig::default()
    };
    colibri_std::install_with(&mut vm, config).expect("installs");
    vm.load_source("app/main.colibri", source)
        .unwrap_or_else(|e| panic!("{}", e.render(false)));
    vm.run_main()
        .unwrap_or_else(|e| panic!("{}", e.render(false)));
    out.contents()
}

#[test]
fn parser_interface_and_docs_are_complete() {
    let mut vm = colibri::Vm::builder().build();
    colibri_std::install(&mut vm).expect("installs");
    let iface = vm.std_module("args").interface_text();
    for snippet in [
        "fn parser(name: str, about: str = \"\") -> Parser",
        "@host class Parser {}",
        "fn flag(self, name: str, short: str = \"\", help: str = \"\")",
        "fn option(self, name: str, short: str = \"\", default: str = \"\", help: str = \"\")",
        "fn required_option(self, name: str, short: str = \"\", help: str = \"\")",
        "fn int_option(self, name: str, short: str = \"\", default: int = 0, help: str = \"\")",
        "fn positional(self, name: str, help: str = \"\")",
        "fn help_text(self) -> str",
        "fn parse(self, argv: List[str]) -> Result[Parsed]",
        "fn parse_args(self) -> Result[Parsed]",
        "@host class Parsed {}",
        "fn flag(self, name: str) -> bool",
        "fn option(self, name: str) -> Option[str]",
        "fn int_option(self, name: str) -> Option[int]",
        "fn positionals(self) -> List[str]",
        "fn help_requested(self) -> bool",
    ] {
        assert!(iface.contains(snippet), "missing `{snippet}` in:\n{iface}");
    }

    let docs = colibri_std::docs("args");
    for key in [
        "Error",
        "Error.UnknownOption",
        "Error.UnknownFlag",
        "Error.MissingValue",
        "Error.MissingRequired",
        "Error.InvalidInt",
        "Error.InvalidFloat",
        "Error.TooManyArgs",
        "Error.Other",
        "Parsed",
        "Parsed.flag",
        "Parsed.option",
        "Parsed.int_option",
        "Parsed.positionals",
        "Parsed.help_requested",
        "Parser",
        "Parser.flag",
        "Parser.option",
        "Parser.required_option",
        "Parser.int_option",
        "Parser.positional",
        "Parser.help_text",
        "Parser.parse",
        "Parser.parse_args",
        "parser",
    ] {
        assert!(docs.iter().any(|(k, _)| *k == key), "missing doc `{key}`");
    }
}

#[test]
fn parser_handles_flags_options_defaults_ints_and_separator() {
    let out = run_with_args(
        &[],
        r#"import args

fn main() -> Result[()] {
    let p = args.parser("myapp", "Demo CLI")
    p.flag("verbose", short: "v", help: "Verbose output")
    p.flag("force", short: "f", help: "Overwrite existing files")
    p.flag("dry-run")
    p.option("output", short: "o", default: "out.txt", help: "Output path")
    p.option("note")
    p.required_option("config", short: "c", help: "Config path")
    p.int_option("port", short: "p", default: 8080, help: "Server port")
    p.int_option("retries", short: "r")
    p.positional("input", help: "Input file")

    // Long, short, combined short, `=`, space, negative int, `--` separator
    let r1 = p.parse([
        "-vf",
        "--config=cfg.toml",
        "-o", "result.txt",
        "--port", "9090",
        "first.txt",
        "-5",
        "--",
        "--not-a-flag",
        "-v",
    ])?
    print(r1.flag("verbose"))
    print(r1.flag("force"))
    print(r1.flag("dry-run"))
    print(r1.option("output"))
    print(r1.option("note"))
    print(r1.option("config"))
    print(r1.int_option("port"))
    print(r1.int_option("retries"))
    print(r1.positionals())
    print(r1.help_requested())

    // Defaults when optional options are omitted
    let r2 = p.parse(["-c", "minimal.toml", "--retries=0"])?
    print(r2.flag("verbose"))
    print(r2.option("output"))
    print(r2.option("note"))
    print(r2.int_option("port"))
    print(r2.int_option("retries"))
    print(r2.positionals())
    return ok(())
}
"#,
    );
    assert_eq!(
        out,
        "true\ntrue\nfalse\nsome(\"result.txt\")\nnone\nsome(\"cfg.toml\")\nsome(9090)\nnone\n[\"first.txt\", \"-5\", \"--not-a-flag\", \"-v\"]\nfalse\n\
         false\nsome(\"out.txt\")\nnone\nsome(8080)\nsome(0)\n[]\n"
    );
}

#[test]
fn parser_handles_help_and_help_text() {
    let out = run_with_args(
        &[],
        r#"import args

fn main() -> Result[()] {
    let p = args.parser("serve", "Start the web server")
    p.flag("verbose", short: "v", help: "Verbose logs")
    p.option("host", short: "H", default: "127.0.0.1", help: "Listen host")
    p.required_option("config", short: "c", help: "Config file")
    p.int_option("port", short: "p", default: 3000, help: "Port")
    p.positional("root", help: "Document root")

    // `-h` and `--help` bypass required option validation
    let h1 = p.parse(["-h"])?
    let h2 = p.parse(["--help"])?
    print(h1.help_requested())
    print(h2.help_requested())

    let txt = p.help_text()
    print(txt.contains("Usage: serve [OPTIONS] [root]"))
    print(txt.contains("Start the web server"))
    print(txt.contains("Arguments:"))
    print(txt.contains("Options:"))
    print(txt.contains("-h, --help"))
    print(txt.contains("[default: 127.0.0.1]"))
    print(txt.contains("[default: 3000]"))
    print(txt.contains("[required]"))
    return ok(())
}
"#,
    );
    assert_eq!(
        out,
        "true\ntrue\ntrue\ntrue\ntrue\ntrue\ntrue\ntrue\ntrue\ntrue\n"
    );
}

#[test]
fn parser_reports_typed_errors() {
    let out = run_with_args(
        &[],
        r#"import args

fn kind(e: Error) -> str {
    match e.as[args.Error]() {
        some(k) => return "{k}"
        none => return "untyped"
    }
}

fn main() {
    let p = args.parser("app")
    p.flag("verbose", short: "v")
    p.option("output", short: "o")
    p.required_option("config", short: "c")
    p.int_option("count", short: "n")

    let e1 = p.parse(["-c", "a", "--verbos"]).err().expect("unknown")
    print("{kind(e1)}|{e1.message()}")

    let e2 = p.parse(["-c", "a", "-vz"]).err().expect("unknown in group")
    print("{kind(e2)}|{e2.message()}")

    let e3 = p.parse(["-c", "a", "--output"]).err().expect("missing val")
    print("{kind(e3)}")

    let e4 = p.parse(["-c", "a", "-o"]).err().expect("missing short val")
    print("{kind(e4)}")

    let e5 = p.parse(["--verbose"]).err().expect("missing required")
    print("{kind(e5)}")

    let e6 = p.parse(["-c", "a", "--count", "abc"]).err().expect("bad int")
    print("{kind(e6)}")

    let e7 = p.parse(["-c", "a", "-n=xyz"]).err().expect("bad short int")
    print("{kind(e7)}")

    let e8 = p.parse(["-c", "a", "--verbose=yes"]).err().expect("flag with val")
    print("{kind(e8)}")
}
"#,
    );
    assert_eq!(
        out,
        "UnknownFlag|unknown flag `--verbos` (did you mean `--verbose`?)\n\
         UnknownFlag|unknown flag `-z` in `-vz`\n\
         MissingValue\n\
         MissingValue\n\
         MissingRequired\n\
         InvalidInt\n\
         InvalidInt\n\
         Other\n"
    );
}

#[test]
fn parser_parse_args_reads_program_arguments() {
    let out = run_with_args(
        &["-v", "--port=4000", "input.colibri"],
        r#"import args

fn main() -> Result[()] {
    let p = args.parser("cli")
    p.flag("verbose", short: "v")
    p.int_option("port", short: "p", default: 8080)
    p.positional("file")
    let r = p.parse_args()?
    print(r.flag("verbose"))
    print(r.int_option("port"))
    print(r.positionals())
    return ok(())
}
"#,
    );
    assert_eq!(out, "true\nsome(4000)\n[\"input.colibri\"]\n");
}

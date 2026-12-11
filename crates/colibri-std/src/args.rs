//! `args`: a small command-line parser over the arguments of the script (`os.args()`).
//!
//! The grammar, which is all of it:
//!
//! - `--` ends the options: everything after it is positional, even `--x` and `-v`.
//! - `--name` is a flag, `--name=value` and `--name value` give `name` a value. `-v` is the
//!   short form of a flag, `-vq` is `-v -q`, and `-o value` or `-o=value` gives `o` a value.
//! - `-` alone and a negative number (`-5`) are positional.
//! - The last occurrence of an option wins.
//!
//! Which words are values and which are positional cannot be known without a declaration, so
//! `value("out")` accepts `--out file`, but `positional()` only knows `--out=file`; with the
//! space form use `positional_with(["out"])` to name the options that take the next word.

use std::collections::BTreeMap;

use colibri_runtime::{Ctx, Error, HostType, TypeBuilder, TypedError, Vm};

use crate::config::State;
use crate::errors::error_kind;
use crate::plain;

error_kind!(
    "args",
    /// Why an `args` call failed (`args.Error.UnknownOption`, `args.Error.UnknownFlag`).
    Kind {
        /// An option that the program does not know (`args.check`).
        UnknownOption,
        /// A flag or option that the parser does not recognize.
        UnknownFlag,
        /// An option that requires a value was given without one.
        MissingValue,
        /// A required option was not provided.
        MissingRequired,
        /// An integer option's value could not be parsed as an integer.
        InvalidInt,
        /// A float option's value could not be parsed as a number.
        #[allow(dead_code)]
        InvalidFloat,
        /// Too many positional arguments were provided.
        #[allow(dead_code)]
        TooManyArgs,
        /// Any other argument parsing failure.
        Other,
    }
);

#[derive(Debug, PartialEq)]
enum Item<'a> {
    /// `--name` or `-n` (one letter of a group).
    Flag(&'a str),
    /// `--name=value`, or a word taken as the value of the option before it.
    Value(&'a str, &'a str),
    Positional(&'a str),
}

fn is_option(word: &str) -> bool {
    let bytes = word.as_bytes();
    bytes.len() > 1
        && bytes[0] == b'-'
        && !(bytes[1].is_ascii_digit() || (bytes[1] == b'.' && word.len() > 2))
}

/// Reads the words. `takes_value` names the options that take the next word as their value
/// when they are written without `=`.
fn parse<'a>(words: &'a [String], takes_value: &dyn Fn(&str) -> bool) -> Vec<Item<'a>> {
    parse_origin(words, takes_value)
        .into_iter()
        .map(|(item, _)| item)
        .collect()
}

/// [`parse`], with the word each item was read from (`-qz` for `q` and for `z`).
fn parse_origin<'a>(
    words: &'a [String],
    takes_value: &dyn Fn(&str) -> bool,
) -> Vec<(Item<'a>, &'a str)> {
    let mut items: Vec<(Item<'a>, &'a str)> = Vec::new();
    let mut i = 0;
    while i < words.len() {
        let word = words[i].as_str();
        i += 1;
        if word == "--" {
            items.extend(words[i..].iter().map(|w| (Item::Positional(w), w.as_str())));
            break;
        }
        if !is_option(word) {
            items.push((Item::Positional(word), word));
            continue;
        }
        if let Some(long) = word.strip_prefix("--") {
            match long.split_once('=') {
                Some((name, value)) => items.push((Item::Value(name, value), word)),
                None if takes_value(long) && i < words.len() && words[i] != "--" => {
                    items.push((Item::Value(long, &words[i]), word));
                    i += 1;
                }
                None => items.push((Item::Flag(long), word)),
            }
            continue;
        }
        // One dash: `-o=value`, `-o value`, or a group of one-letter flags.
        let short = &word[1..];
        if let Some((name, value)) = short.split_once('=') {
            items.push((Item::Value(name, value), word));
        } else if short.chars().count() == 1
            && takes_value(short)
            && i < words.len()
            && words[i] != "--"
        {
            items.push((Item::Value(short, &words[i]), word));
            i += 1;
        } else {
            for (at, c) in short.char_indices() {
                items.push((Item::Flag(&short[at..at + c.len_utf8()]), word));
            }
        }
    }
    items
}

fn flag(words: &[String], name: &str) -> bool {
    parse(words, &|_| false)
        .iter()
        .any(|item| matches!(item, Item::Flag(n) if *n == name))
}

fn value(words: &[String], name: &str) -> Option<String> {
    parse(words, &|n| n == name)
        .iter()
        .rev()
        .find_map(|item| match item {
            Item::Value(n, v) if *n == name => Some((*v).to_string()),
            _ => None,
        })
}

fn positional(words: &[String], with_values: &[String]) -> Vec<String> {
    parse(words, &|n| with_values.iter().any(|v| v == n))
        .into_iter()
        .filter_map(|item| match item {
            Item::Positional(p) => Some(p.to_string()),
            _ => None,
        })
        .collect()
}

/// The edit distance of two words (insert, delete or change one letter).
pub(crate) fn distance(a: &str, b: &str) -> usize {
    let b: Vec<char> = b.chars().collect();
    let mut row: Vec<usize> = (0..=b.len()).collect();
    for (i, ca) in a.chars().enumerate() {
        let mut diagonal = row[0];
        row[0] = i + 1;
        for (j, cb) in b.iter().enumerate() {
            let above = row[j + 1];
            row[j + 1] = (diagonal + usize::from(ca != *cb))
                .min(row[j] + 1)
                .min(above + 1);
            diagonal = above;
        }
    }
    row[b.len()]
}

/// The first option in `words` that is neither in `flags` nor in `values`, as an error that
/// names it and, when one is close, the known option it may be a typo of. `values` also say
/// which options take the next word, so that `--out file` does not read `file` as an option.
fn check(words: &[String], flags: &[String], values: &[String]) -> Result<(), TypedError> {
    let known = |n: &str| flags.iter().chain(values).any(|k| k == n);
    let dashed = |n: &str| {
        if n.chars().count() == 1 {
            format!("-{n}")
        } else {
            format!("--{n}")
        }
    };
    for (item, word) in parse_origin(words, &|n| values.iter().any(|v| v == n)) {
        let (Item::Flag(name) | Item::Value(name, _)) = item else {
            continue;
        };
        if known(name) {
            continue;
        }
        // The option as it was typed: the word up to an `=`, or one letter of a group.
        let typed = word.split_once('=').map_or(word, |(head, _)| head);
        let in_group = !word.starts_with("--") && typed.chars().count() > 2;
        let mut message = if in_group {
            format!("unknown option `-{name}` in `{typed}`")
        } else {
            format!("unknown option `{typed}`")
        };
        // `-quiet` for `--quiet`, or a close name.
        let whole = typed.strip_prefix('-').unwrap_or(typed);
        let guess = if in_group && known(whole) {
            Some(whole)
        } else {
            flags
                .iter()
                .chain(values)
                .map(|k| (distance(name, k), k))
                .filter(|(d, k)| *d <= 2 && *d * 2 <= name.chars().count().max(k.chars().count()))
                .min()
                .map(|(_, k)| k.as_str())
        };
        if let Some(near) = guess {
            message.push_str(&format!(" (did you mean `{}`?)", dashed(near)));
        }
        return Err(Kind::UnknownOption.error(message));
    }
    Ok(())
}

fn script_args(cx: &mut Ctx) -> Vec<String> {
    cx.state_mut::<State>()
        .map(|s| s.args.clone())
        .unwrap_or_default()
}

#[derive(Clone, Debug)]
enum OptionKind {
    Flag,
    Str {
        default: Option<String>,
        required: bool,
    },
    Int {
        default: Option<i64>,
    },
}

#[derive(Clone, Debug)]
struct OptionSpec {
    name: String,
    short: Option<String>,
    help: String,
    kind: OptionKind,
}

#[derive(Clone, Debug)]
struct PositionalSpec {
    name: String,
    help: String,
}

/// Declarative command-line argument parser (`args.parser`).
#[derive(Clone, Debug)]
pub(crate) struct Parser {
    name: String,
    about: String,
    options: Vec<OptionSpec>,
    positionals: Vec<PositionalSpec>,
}

/// Parsed command-line arguments returned by `Parser.parse` and `Parser.parse_args`.
#[derive(Clone, Debug)]
pub(crate) struct Parsed {
    flags: BTreeMap<String, bool>,
    options: BTreeMap<String, String>,
    int_options: BTreeMap<String, i64>,
    positionals: Vec<String>,
    help_requested: bool,
}

impl Parser {
    fn new(name: String, about: String) -> Self {
        Parser {
            name,
            about,
            options: Vec::new(),
            positionals: Vec::new(),
        }
    }

    fn add_option(&mut self, name: String, short: String, help: String, kind: OptionKind) {
        let name = name.strip_prefix("--").unwrap_or(&name).to_string();
        let short = short.strip_prefix('-').unwrap_or(&short);
        let short = (!short.is_empty()).then(|| short.to_string());
        let spec = OptionSpec {
            name,
            short,
            help,
            kind,
        };
        if let Some(existing) = self.options.iter_mut().find(|o| o.name == spec.name) {
            *existing = spec;
        } else {
            self.options.push(spec);
        }
    }

    fn add_positional(&mut self, name: String, help: String) {
        let spec = PositionalSpec { name, help };
        if let Some(existing) = self.positionals.iter_mut().find(|p| p.name == spec.name) {
            *existing = spec;
        } else {
            self.positionals.push(spec);
        }
    }

    fn find_long(&self, name: &str) -> Option<&OptionSpec> {
        self.options.iter().find(|o| o.name == name)
    }

    fn find_short(&self, short: &str) -> Option<&OptionSpec> {
        self.options
            .iter()
            .find(|o| o.short.as_deref() == Some(short))
    }

    fn suggest_long(&self, unknown: &str) -> Option<&str> {
        let has_help = self.find_long("help").is_some();
        self.options
            .iter()
            .map(|o| o.name.as_str())
            .chain((!has_help).then_some("help"))
            .map(|k| (distance(unknown, k), k))
            .filter(|(d, k)| *d <= 2 && *d * 2 <= unknown.chars().count().max(k.chars().count()))
            .min()
            .map(|(_, k)| k)
    }

    fn unknown_flag(&self, typed: &str, name: &str, in_group: bool) -> TypedError {
        let mut message = if in_group {
            format!("unknown flag `-{name}` in `{typed}`")
        } else {
            format!("unknown flag `{typed}`")
        };
        let whole = typed.strip_prefix('-').unwrap_or(typed);
        if in_group
            && (self.find_long(whole).is_some()
                || (whole == "help" && self.find_long("help").is_none()))
        {
            message.push_str(&format!(" (did you mean `--{whole}`?)"));
        } else if let Some(near) = self.suggest_long(name) {
            message.push_str(&format!(" (did you mean `--{near}`?)"));
        }
        Kind::UnknownFlag.error(message)
    }

    fn help_text(&self) -> String {
        use std::fmt::Write;
        let mut out = String::new();
        let prog = if self.name.is_empty() {
            "program"
        } else {
            self.name.as_str()
        };
        let _ = write!(out, "Usage: {prog} [OPTIONS]");
        for pos in &self.positionals {
            let _ = write!(out, " [{}]", pos.name);
        }
        if !self.about.is_empty() {
            let _ = write!(out, "\n\n{}", self.about);
        }
        if !self.positionals.is_empty() {
            out.push_str("\n\nArguments:");
            let pos_width = self
                .positionals
                .iter()
                .map(|p| p.name.chars().count())
                .max()
                .unwrap_or(0);
            for pos in &self.positionals {
                if pos.help.is_empty() {
                    let _ = write!(out, "\n  {}", pos.name);
                } else {
                    let _ = write!(out, "\n  {:<pos_width$}  {}", pos.name, pos.help);
                }
            }
        }
        out.push_str("\n\nOptions:");
        let mut rows: Vec<(String, String)> = Vec::with_capacity(self.options.len() + 1);
        for opt in &self.options {
            let short_prefix = match &opt.short {
                Some(s) => format!("-{s}, "),
                None => "    ".to_string(),
            };
            let label = match &opt.kind {
                OptionKind::Flag => format!("{short_prefix}--{}", opt.name),
                OptionKind::Str { .. } => format!("{short_prefix}--{} <VALUE>", opt.name),
                OptionKind::Int { .. } => format!("{short_prefix}--{} <INT>", opt.name),
            };
            let suffix = match &opt.kind {
                OptionKind::Flag => String::new(),
                OptionKind::Str { required: true, .. } => "[required]".to_string(),
                OptionKind::Str {
                    default: Some(d), ..
                } => format!("[default: {d}]"),
                OptionKind::Str { default: None, .. } => String::new(),
                OptionKind::Int { default: Some(d) } => format!("[default: {d}]"),
                OptionKind::Int { default: None } => String::new(),
            };
            let desc = match (opt.help.is_empty(), suffix.is_empty()) {
                (true, true) => String::new(),
                (false, true) => opt.help.clone(),
                (true, false) => suffix,
                (false, false) => format!("{} {suffix}", opt.help),
            };
            rows.push((label, desc));
        }
        if self.find_long("help").is_none() {
            let help_label = if self.find_short("h").is_none() {
                "-h, --help".to_string()
            } else {
                "    --help".to_string()
            };
            rows.push((help_label, "Print help".to_string()));
        }
        let opt_width = rows
            .iter()
            .map(|(l, _)| l.chars().count())
            .max()
            .unwrap_or(0);
        for (label, desc) in rows {
            if desc.is_empty() {
                let _ = write!(out, "\n  {label}");
            } else {
                let _ = write!(out, "\n  {label:<opt_width$}  {desc}");
            }
        }
        out
    }

    fn parse(&self, argv: &[String]) -> Result<Parsed, TypedError> {
        let mut flags = BTreeMap::new();
        let mut options = BTreeMap::new();
        let mut int_options = BTreeMap::new();
        let mut positionals = Vec::new();
        let mut help_requested = false;

        for spec in &self.options {
            match &spec.kind {
                OptionKind::Flag => {
                    flags.insert(spec.name.clone(), false);
                }
                OptionKind::Str {
                    default: Some(val), ..
                } => {
                    options.insert(spec.name.clone(), val.clone());
                }
                OptionKind::Str { default: None, .. } => {}
                OptionKind::Int { default: Some(val) } => {
                    int_options.insert(spec.name.clone(), *val);
                }
                OptionKind::Int { default: None } => {}
            }
        }

        let mut i = 0;
        while i < argv.len() {
            let word = argv[i].as_str();
            i += 1;
            if word == "--" {
                positionals.extend(argv[i..].iter().cloned());
                break;
            }
            if !is_option(word) {
                positionals.push(word.to_string());
                continue;
            }
            if let Some(long) = word.strip_prefix("--") {
                if let Some((name, val)) = long.split_once('=') {
                    let Some(spec) = self.find_long(name) else {
                        return Err(self.unknown_flag(&format!("--{name}"), name, false));
                    };
                    match &spec.kind {
                        OptionKind::Flag => {
                            return Err(
                                Kind::Other.error(format!("flag `--{name}` does not take a value"))
                            );
                        }
                        OptionKind::Str { .. } => {
                            options.insert(spec.name.clone(), val.to_string());
                        }
                        OptionKind::Int { .. } => {
                            let parsed = val.parse::<i64>().map_err(|_| {
                                Kind::InvalidInt.error(format!(
                                    "option `--{name}` expects an integer, got `{val}`"
                                ))
                            })?;
                            int_options.insert(spec.name.clone(), parsed);
                        }
                    }
                    continue;
                }
                if let Some(spec) = self.find_long(long) {
                    match &spec.kind {
                        OptionKind::Flag => {
                            flags.insert(spec.name.clone(), true);
                        }
                        OptionKind::Str { .. } | OptionKind::Int { .. } => {
                            if i >= argv.len() || argv[i] == "--" {
                                return Err(Kind::MissingValue
                                    .error(format!("option `--{long}` requires a value")));
                            }
                            let val = &argv[i];
                            i += 1;
                            match &spec.kind {
                                OptionKind::Str { .. } => {
                                    options.insert(spec.name.clone(), val.clone());
                                }
                                OptionKind::Int { .. } => {
                                    let parsed = val.parse::<i64>().map_err(|_| {
                                        Kind::InvalidInt.error(format!(
                                            "option `--{long}` expects an integer, got `{val}`"
                                        ))
                                    })?;
                                    int_options.insert(spec.name.clone(), parsed);
                                }
                                OptionKind::Flag => {}
                            }
                        }
                    }
                    continue;
                }
                if long == "help" {
                    help_requested = true;
                    continue;
                }
                return Err(self.unknown_flag(word, long, false));
            }

            // Short option(s): `-o=val`, `-o val`, or combined boolean flags like `-vf`.
            let short = &word[1..];
            if let Some((s, val)) = short.split_once('=') {
                let Some(spec) = (s.chars().count() == 1)
                    .then(|| self.find_short(s))
                    .flatten()
                else {
                    return Err(self.unknown_flag(&format!("-{s}"), s, false));
                };
                match &spec.kind {
                    OptionKind::Flag => {
                        return Err(Kind::Other.error(format!("flag `-{s}` does not take a value")));
                    }
                    OptionKind::Str { .. } => {
                        options.insert(spec.name.clone(), val.to_string());
                    }
                    OptionKind::Int { .. } => {
                        let parsed = val.parse::<i64>().map_err(|_| {
                            Kind::InvalidInt
                                .error(format!("option `-{s}` expects an integer, got `{val}`"))
                        })?;
                        int_options.insert(spec.name.clone(), parsed);
                    }
                }
                continue;
            }
            if short.chars().count() == 1 {
                if let Some(spec) = self.find_short(short) {
                    match &spec.kind {
                        OptionKind::Flag => {
                            flags.insert(spec.name.clone(), true);
                        }
                        OptionKind::Str { .. } | OptionKind::Int { .. } => {
                            if i >= argv.len() || argv[i] == "--" {
                                return Err(Kind::MissingValue
                                    .error(format!("option `-{short}` requires a value")));
                            }
                            let val = &argv[i];
                            i += 1;
                            match &spec.kind {
                                OptionKind::Str { .. } => {
                                    options.insert(spec.name.clone(), val.clone());
                                }
                                OptionKind::Int { .. } => {
                                    let parsed = val.parse::<i64>().map_err(|_| {
                                        Kind::InvalidInt.error(format!(
                                            "option `-{short}` expects an integer, got `{val}`"
                                        ))
                                    })?;
                                    int_options.insert(spec.name.clone(), parsed);
                                }
                                OptionKind::Flag => {}
                            }
                        }
                    }
                    continue;
                }
                if short == "h" {
                    help_requested = true;
                    continue;
                }
                return Err(self.unknown_flag(word, short, false));
            }

            // Combined short flags (`-vf`): every flag in the group must be boolean.
            for (at, c) in short.char_indices() {
                let ch = &short[at..at + c.len_utf8()];
                if let Some(spec) = self.find_short(ch) {
                    match &spec.kind {
                        OptionKind::Flag => {
                            flags.insert(spec.name.clone(), true);
                        }
                        OptionKind::Str { .. } | OptionKind::Int { .. } => {
                            return Err(Kind::Other.error(format!(
                                "option `-{ch}` in `{word}` takes a value and cannot be combined with other flags"
                            )));
                        }
                    }
                } else if ch == "h" {
                    help_requested = true;
                } else {
                    return Err(self.unknown_flag(word, ch, true));
                }
            }
        }

        if !help_requested {
            for spec in &self.options {
                if matches!(spec.kind, OptionKind::Str { required: true, .. })
                    && !options.contains_key(&spec.name)
                {
                    return Err(Kind::MissingRequired
                        .error(format!("missing required option `--{}`", spec.name)));
                }
            }
        }

        Ok(Parsed {
            flags,
            options,
            int_options,
            positionals,
            help_requested,
        })
    }
}

impl HostType for Parsed {
    const NAME: &'static str = "Parsed";

    fn describe(d: &mut TypeBuilder<Self>) {
        d.show(|_| "<Parsed>".to_string());
        d.method("flag", ["name"], |this: &Parsed, name: String| {
            let key = name.strip_prefix("--").unwrap_or(&name);
            this.flags.get(key).copied().unwrap_or(false)
        });
        d.method("option", ["name"], |this: &Parsed, name: String| {
            let key = name.strip_prefix("--").unwrap_or(&name);
            this.options.get(key).cloned()
        });
        d.method("int_option", ["name"], |this: &Parsed, name: String| {
            let key = name.strip_prefix("--").unwrap_or(&name);
            this.int_options.get(key).copied()
        });
        d.method("positionals", [], |this: &Parsed| this.positionals.clone());
        d.method("help_requested", [], |this: &Parsed| this.help_requested);
    }
}

impl HostType for Parser {
    const NAME: &'static str = "Parser";

    fn describe(d: &mut TypeBuilder<Self>) {
        d.show(|p| format!("<Parser {}>", p.name));
        d.method_mut(
            "flag",
            ["name", "short", "help"],
            |this: &mut Parser, name: String, short: String, help: String| {
                this.add_option(name, short, help, OptionKind::Flag);
            },
        )
        .default("short", "")
        .default("help", "");
        d.method_mut(
            "option",
            ["name", "short", "default", "help"],
            |this: &mut Parser, name: String, short: String, default: String, help: String| {
                let default = (!default.is_empty()).then_some(default);
                this.add_option(
                    name,
                    short,
                    help,
                    OptionKind::Str {
                        default,
                        required: false,
                    },
                );
            },
        )
        .default("short", "")
        .default("default", "")
        .default("help", "");
        d.method_mut(
            "required_option",
            ["name", "short", "help"],
            |this: &mut Parser, name: String, short: String, help: String| {
                this.add_option(
                    name,
                    short,
                    help,
                    OptionKind::Str {
                        default: None,
                        required: true,
                    },
                );
            },
        )
        .default("short", "")
        .default("help", "");
        d.method_mut(
            "int_option",
            ["name", "short", "default", "help"],
            |this: &mut Parser, name: String, short: String, default: i64, help: String| {
                let default = (default != 0).then_some(default);
                this.add_option(name, short, help, OptionKind::Int { default });
            },
        )
        .default("short", "")
        .default("default", 0i64)
        .default("help", "");
        d.method_mut(
            "positional",
            ["name", "help"],
            |this: &mut Parser, name: String, help: String| {
                this.add_positional(name, help);
            },
        )
        .default("help", "");
        d.method("help_text", [], |this: &Parser| this.help_text());
        d.method("parse", ["argv"], |this: &Parser, argv: Vec<String>| {
            this.parse(&argv)
        });
        d.method("parse_args", [], |cx: &mut Ctx, this: &Parser| {
            this.parse(&script_args(cx))
        });
    }
}

pub(crate) fn register(vm: &mut Vm) -> Result<(), Error> {
    Kind::declare(vm)?;
    let mut m = vm.std_module("args");
    m.register_type::<Parsed>()?;
    m.register_type::<Parser>()?;
    // Like `os.args()`: what the host handed the script, in order, nothing removed.
    plain(m.register_fn_named("list", [], script_args))?;
    plain(
        m.register_fn_named("flag", ["name"], |cx: &mut Ctx, name: String| {
            flag(&script_args(cx), &name)
        }),
    )?;
    plain(
        m.register_fn_named("value", ["name"], |cx: &mut Ctx, name: String| {
            value(&script_args(cx), &name)
        }),
    )?;
    plain(m.register_fn_named("positional", [], |cx: &mut Ctx| {
        positional(&script_args(cx), &[])
    }))?;
    plain(m.register_fn_named(
        "positional_with",
        ["value_options"],
        |cx: &mut Ctx, value_options: Vec<String>| positional(&script_args(cx), &value_options),
    ))?;
    plain(m.register_fn_named(
        "check",
        ["flags", "values"],
        |cx: &mut Ctx, flags: Vec<String>, values: Vec<String>| {
            check(&script_args(cx), &flags, &values)
        },
    ))?;
    plain(
        m.register_fn_named(
            "parser",
            ["name", "about"],
            |name: String, about: String| Parser::new(name, about),
        )?
        .default("about", ""),
    )?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn w(words: &[&str]) -> Vec<String> {
        words.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn flags_long_short_and_grouped() {
        let a = w(&["--verbose", "-qx", "file"]);
        assert!(flag(&a, "verbose") && flag(&a, "q") && flag(&a, "x"));
        assert!(!flag(&a, "file") && !flag(&a, "v"));
    }

    #[test]
    fn values_in_both_forms_and_the_last_wins() {
        let a = w(&["--out=a", "--out", "b", "-n", "3", "-m=4"]);
        assert_eq!(value(&a, "out").as_deref(), Some("b"));
        assert_eq!(value(&a, "n").as_deref(), Some("3"));
        assert_eq!(value(&a, "m").as_deref(), Some("4"));
        assert_eq!(value(&a, "x"), None);
        assert_eq!(value(&w(&["--out"]), "out"), None);
    }

    #[test]
    fn the_terminator_and_negative_numbers() {
        let a = w(&["x", "-5", "-", "--", "--flag", "-v"]);
        assert_eq!(positional(&a, &[]), ["x", "-5", "-", "--flag", "-v"]);
        assert!(!flag(&a, "flag") && !flag(&a, "v"));
        assert_eq!(value(&w(&["--out", "--", "f"]), "out"), None);
    }

    #[test]
    fn positional_with_value_options() {
        let a = w(&["--out", "f", "in", "--k=v", "more"]);
        assert_eq!(positional(&a, &[]), ["f", "in", "more"]);
        assert_eq!(positional(&a, &w(&["out"])), ["in", "more"]);
    }

    #[test]
    fn check_names_the_first_unknown_option() {
        let known = w(&["quiet", "q", "v"]);
        let vals = w(&["status", "n"]);
        let ok = w(&[
            "-qv", "--status", "5xx", "-n", "3", "--quiet", "file", "--", "--zzz",
        ]);
        assert!(check(&ok, &known, &vals).is_ok());
        let err = check(&w(&["--staus", "5xx"]), &known, &vals).unwrap_err();
        assert_eq!(
            err.message(),
            "unknown option `--staus` (did you mean `--status`?)"
        );
        // One letter of a group, and an option given with `=`.
        let err = check(&w(&["-qz"]), &known, &vals).unwrap_err();
        assert_eq!(err.message(), "unknown option `-z` in `-qz`");
        let err = check(&w(&["-z"]), &known, &vals).unwrap_err();
        assert_eq!(err.message(), "unknown option `-z`");
        // As typed: `--x` stays `--x`, `-quiet` is a group that is a known long name.
        let err = check(&w(&["--x"]), &known, &vals).unwrap_err();
        assert_eq!(err.message(), "unknown option `--x`");
        let err = check(&w(&["-quiet"]), &known, &vals).unwrap_err();
        assert_eq!(
            err.message(),
            "unknown option `-u` in `-quiet` (did you mean `--quiet`?)"
        );
        let err = check(&w(&["-n3"]), &known, &vals).unwrap_err();
        assert_eq!(err.message(), "unknown option `-3` in `-n3`");
        assert!(check(&w(&["--nothing=1"]), &known, &vals).is_err());
        // The word after an option that takes a value is its value, whatever it looks like.
        assert!(check(&w(&["--status", "--bogus"]), &known, &vals).is_ok());
        assert!(check(&w(&[]), &[], &[]).is_ok());
    }

    #[test]
    fn parser_parses_flags_options_ints_positionals_and_help() {
        let mut p = Parser::new("tool".into(), "A small CLI tool".into());
        p.add_option(
            "verbose".into(),
            "v".into(),
            "Verbose".into(),
            OptionKind::Flag,
        );
        p.add_option("force".into(), "f".into(), "Force".into(), OptionKind::Flag);
        p.add_option(
            "out".into(),
            "o".into(),
            "Output file".into(),
            OptionKind::Str {
                default: Some("stdout".into()),
                required: false,
            },
        );
        p.add_option(
            "count".into(),
            "n".into(),
            "Repeat count".into(),
            OptionKind::Int { default: Some(1) },
        );
        p.add_option(
            "config".into(),
            "c".into(),
            "Config path".into(),
            OptionKind::Str {
                default: None,
                required: true,
            },
        );
        p.add_positional("input".into(), "Input file".into());

        let parsed = p
            .parse(&w(&[
                "-vf",
                "-c",
                "app.toml",
                "--out=res.txt",
                "-n",
                "-5",
                "main.colibri",
                "--",
                "--raw",
            ]))
            .unwrap();
        assert!(parsed.flags["verbose"]);
        assert!(parsed.flags["force"]);
        assert_eq!(
            parsed.options.get("config").map(String::as_str),
            Some("app.toml")
        );
        assert_eq!(
            parsed.options.get("out").map(String::as_str),
            Some("res.txt")
        );
        assert_eq!(parsed.int_options.get("count").copied(), Some(-5));
        assert_eq!(parsed.positionals, ["main.colibri", "--raw"]);
        assert!(!parsed.help_requested);

        // Help short-circuits required options.
        let help = p.parse(&w(&["--help"])).unwrap();
        assert!(help.help_requested);

        // Errors.
        assert!(p.parse(&w(&[])).is_err());
        assert!(p.parse(&w(&["-c", "a", "--bogus"])).is_err());
        assert!(p.parse(&w(&["-c", "a", "--out"])).is_err());
        assert!(p.parse(&w(&["-c", "a", "-n", "nope"])).is_err());

        let text = p.help_text();
        assert!(text.contains("Usage: tool [OPTIONS] [input]"), "{text}");
        assert!(text.contains("Arguments:"), "{text}");
        assert!(text.contains("Options:"), "{text}");
        assert!(text.contains("-h, --help"), "{text}");
    }
}

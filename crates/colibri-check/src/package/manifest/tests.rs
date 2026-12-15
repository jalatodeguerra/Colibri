use colibri_syntax::FileId;

use super::validate::option_like;
use super::*;

fn ok(text: &str) -> Manifest {
    parse(FileId(0), text).expect("a valid manifest")
}

fn errs(text: &str) -> Vec<String> {
    parse(FileId(0), text)
        .expect_err("an invalid manifest")
        .into_iter()
        .map(|d| d.message)
        .collect()
}

#[test]
fn a_name_and_path_dependencies() {
    let m = ok(
        "[package]\nname = \"game\"\n\n[dependencies]\nphysics = { path = \"../physics\" }\n\n[dependencies.audio]\npath = \"libs/audio\"\n",
    );
    assert_eq!(m.name, "game");
    assert_eq!(m.dependencies.len(), 2);
    assert_eq!(m.dependencies[0].name, "physics");
    let paths: Vec<&str> = m
        .dependencies
        .iter()
        .filter_map(|d| match &d.source {
            Source::Path { path, .. } => Some(path.as_str()),
            Source::Git(_) => None,
        })
        .collect();
    assert_eq!(paths, ["../physics", "libs/audio"]);
}

#[test]
fn the_build_table_lists_asset_patterns() {
    let m = ok(
        "[package]\nname = \"x\"\n\n[build]\nassets = [\"data/\", \"img/*.png\", \"logo.svg\"]\n",
    );
    let texts: Vec<&str> = m.build.assets.iter().map(|(t, _)| t.as_str()).collect();
    assert_eq!(texts, ["data/", "img/*.png", "logo.svg"]);
    assert!(ok("[package]\nname = \"x\"\n").build.assets.is_empty());
    assert!(
        ok("[package]\nname = \"x\"\n[build]\n")
            .build
            .assets
            .is_empty()
    );
}

#[test]
fn a_bad_build_table_is_named() {
    let head = "[package]\nname = \"x\"\n[build]\n";
    let one = |body: &str| errs(&format!("{head}{body}")).join("; ");
    assert!(one("assets = \"data/\"").contains("must be a list"));
    // The reader of `colibri.toml` only knows arrays of strings, and says so first.
    assert!(one("assets = [1]").contains("holds strings"));
    assert!(one("assets = [\"../x\"]").contains("not a valid asset pattern"));
    assert!(one("assets = [\"/etc\"]").contains("not a valid asset pattern"));
    assert!(one("assets = [\"a\\\\b\"]").contains("not a valid asset pattern"));
    assert!(one("other = \"x\"").contains("unknown key `other` in `[build]`"));
}

#[test]
fn the_build_table_names_a_runner() {
    let m =
        ok("[package]\nname = \"x\"\n[build]\nrunner = \"runners/host.so\"\nassets = [\"a/\"]\n");
    assert_eq!(
        m.build.runner.as_ref().map(|(r, _)| r.as_str()),
        Some("runners/host.so")
    );
    assert_eq!(m.build.assets.len(), 1);
    assert!(
        ok("[package]\nname = \"x\"\n[build]\n")
            .build
            .runner
            .is_none()
    );
    let head = "[package]\nname = \"x\"\n[build]\n";
    let one = |body: &str| errs(&format!("{head}{body}")).join("; ");
    // A runner is a file of the package: a plain relative path, as an asset's is.
    for bad in ["../x.so", "/abs/x.so", "a//b", "a\\\\b", "", "a/./b"] {
        let e = one(&format!("runner = \"{bad}\""));
        assert!(e.contains("not a valid runner path"), "{bad}: {e}");
    }
    assert!(one("runner = [\"a.so\"]").contains("must be a path"));
    // The hint for an unknown key lists both keys.
    assert!(one("runners = \"x\"").contains("unknown key `runners` in `[build]`"));
}

#[test]
fn a_manifest_without_dependencies_is_fine() {
    assert!(ok("[package]\nname = \"x\"\n").dependencies.is_empty());
}

fn git_dep(text: &str) -> GitSource {
    let m = ok(&format!(
        "[package]\nname = \"x\"\n[dependencies]\n{text}\n"
    ));
    match &m.dependencies[0].source {
        Source::Git(g) => g.clone(),
        other => panic!("not a git dependency: {other:?}"),
    }
}

fn dep_errs(text: &str) -> Vec<String> {
    errs(&format!(
        "[package]\nname = \"x\"\n[dependencies]\n{text}\n"
    ))
}

#[test]
fn git_dependencies_with_a_rev_a_tag_a_branch_or_nothing() {
    let g = git_dep("foo = { git = \"https://example.com/foo\" }");
    assert_eq!(g.url, "https://example.com/foo");
    assert_eq!(g.spec, GitSpec::DefaultBranch);
    let g = git_dep("foo = { git = \"/srv/foo\", rev = \"abc1234\" }");
    assert_eq!(g.spec, GitSpec::Rev("abc1234".into()));
    let g = git_dep("foo = { git = \"file:///srv/foo\", tag = \"v1.2.0\" }");
    assert_eq!(g.spec, GitSpec::Tag("v1.2.0".into()));
    let g = git_dep("foo = { git = \"git@host:a/foo.git\", branch = \"dev/x\" }");
    assert_eq!(g.spec, GitSpec::Branch("dev/x".into()));
    assert_eq!(g.spec.describe(), "branch `dev/x`");
}

#[test]
fn a_git_dependency_may_name_a_folder_of_the_repository() {
    let g = git_dep("foo = { git = \"/srv/m\", rev = \"abc1234\", dir = \"packages/foo\" }");
    assert_eq!(g.dir.as_deref(), Some("packages/foo"));
    let g = git_dep("foo = { git = \"/srv/m\", dir = \"./a//b/\" }");
    assert_eq!(g.dir.as_deref(), Some("a/b"));
    assert_eq!(git_dep("foo = { git = \"/srv/m\" }").dir, None);
}

#[test]
fn a_bad_dir_is_refused_with_a_message() {
    let said = |dir: &str, want: &str| {
        let e = dep_errs(&format!("foo = {{ git = \"/srv/m\", dir = \"{dir}\" }}"));
        assert!(e.iter().any(|m| m.contains(want)), "{dir}: {e:?}");
    };
    said("..", "goes up out of the repository");
    said("a/../../b", "goes up out of the repository");
    said("/etc", "absolute");
    said("C:/x", "absolute");
    said("a\\\\b", "not `\\`");
    said("", "empty");
    said(".", "empty");
    said("a/b:stream", "cannot have a `:`");
    said("a/b./c", "ends in a `.` or a space");
    said("a/b /c", "ends in a `.` or a space");
    said("a/b.", "ends in a `.` or a space");
    let g = git_dep("foo = { git = \"/srv/m\", dir = \"a/.b/c.d/e f\" }");
    assert_eq!(g.dir.as_deref(), Some("a/.b/c.d/e f"));
    let e = dep_errs("foo = { git = \"/srv/m\", dir = true }");
    assert!(e[0].contains("`dir` must be a string"), "{e:?}");
    let e = dep_errs("foo = { path = \"../foo\", dir = \"x\" }");
    assert!(e[0].contains("only goes with `git`"), "{e:?}");
}

#[test]
fn bad_git_dependencies_each_have_a_message() {
    let both = dep_errs("foo = { git = \"/u\", rev = \"abc1234\", tag = \"v1\" }");
    assert!(both[0].contains("both `rev` and `tag`"), "{both:?}");
    assert!(
        dep_errs("foo = { git = \"/u\", tag = \"a\", branch = \"b\" }")[0].contains("only one of")
    );
    assert!(dep_errs("foo = { git = \"/u\", path = \"p\" }")[0].contains("both `path` and `git`"));
    assert!(dep_errs("foo = { rev = \"abc1234\" }")[0].contains("needs a `git` url"));
    assert!(dep_errs("foo = { path = \"p\", tag = \"v1\" }")[0].contains("only goes with `git`"));
    assert!(dep_errs("foo = { git = \"/u\", rev = \"main\" }")[0].contains("not a commit hash"));
    assert!(dep_errs("foo = { git = \"/u\", rev = \"abc\" }")[0].contains("not a commit hash"));
    assert!(dep_errs("foo = { git = \"/u\", tag = \"\" }")[0].contains("is empty"));
    assert!(dep_errs("foo = { git = \"/u\", branch = \"-x\" }")[0].contains("not a valid branch"));
    assert!(dep_errs("foo = { git = \"\" }")[0].contains("`git` is empty"));
    assert!(dep_errs("foo = { git = \"--upload-pack=x\" }")[0].contains("not a git url"));
    assert!(dep_errs("foo = { git = \"ext::sh -c whoami\" }")[0].contains("remote helper"));
    assert!(dep_errs("foo = { git = \"fd::17\" }")[0].contains("remote helper"));
    assert!(dep_errs("foo = { git = \"http://h/r\" }")[0].contains("transport `http`"));
    assert!(dep_errs("foo = { git = \"../foo\" }")[0].contains("relative path"));
    assert!(dep_errs("foo = { git = true }")[0].contains("must be a string"));
    assert!(dep_errs("foo = { git = \"/u\", tag = true }")[0].contains("`tag` must be a string"));
}

#[test]
fn registry_dependencies_are_refused_clearly() {
    let e = dep_errs("foo = { version = \"1\" }");
    assert!(
        e.iter()
            .any(|m| m.contains("registry dependencies are not supported yet")),
        "{e:?}"
    );
}

#[test]
fn other_mistakes_each_have_a_message() {
    assert!(errs("").iter().any(|m| m.contains("no package name")));
    assert!(
        errs("[package]\n")
            .iter()
            .any(|m| m.contains("no package name"))
    );
    assert!(errs("name = \"x\"\n")[0].contains("must be inside a table"));
    assert!(errs("[package]\nname = \"my game\"\n")[0].contains("not a valid package name"));
    assert!(errs("[package]\nname = \"if\"\n")[0].contains("not a valid package name"));
    assert!(!is_name("fn") && !is_name("true") && is_name("fnord") && is_name("game_2"));
    assert!(errs("[package]\nname = { a = \"b\" }\n")[0].contains("must be a string"));
    assert!(
        errs("[package]\nname = \"x\"\nversion = \"1\"\n")[0].contains("unknown key `version`")
    );
    assert!(errs("[package]\nname = \"x\"\n[lib]\n")[0].contains("unknown table"));
    assert!(
        errs("[package]\nname = \"x\"\n[dependencies]\nfoo = \"../foo\"\n")[0]
            .contains("must say where")
    );
    assert!(
        errs("[package]\nname = \"x\"\n[dependencies]\nfoo = { }\n")[0]
            .contains("no `path` or `git`")
    );
    assert!(
        errs("[package]\nname = \"x\"\n[dependencies]\nfoo = { path = \"a\", x = \"b\" }\n")[0]
            .contains("unknown key `x`")
    );
    assert!(errs("[package]\nname = \"x\"\n[dependencies]\nfoo = { path = \"a\" }\n[dependencies.foo]\npath = \"b\"\n")[0].contains("more than once"));
    assert!(errs("a = 1")[0].contains("numbers"));
}

#[test]
fn a_git_url_is_a_url_an_scp_address_or_an_absolute_path() {
    for (url, kind) in [
        ("https://example.com/r.git", UrlKind::Remote),
        ("ssh://git@host/r", UrlKind::Remote),
        ("git@host:me/r.git", UrlKind::Remote),
        ("file:///srv/r", UrlKind::Local),
        ("/srv/r", UrlKind::Local),
        ("C:\\repos\\r", UrlKind::Local),
        ("C:/repos/r", UrlKind::Local),
    ] {
        assert_eq!(classify_url(url), Ok(kind), "{url}");
    }
    for bad in [
        "r4",
        "sub/repo",
        ".git",
        "..\\x",
        "host:path",
        "@host:p",
        "u@-oProxy:p",
        "u@host:",
        "https://",
        "git://host/r",
        "x/y:z",
    ] {
        let e = classify_url(bad).unwrap_err();
        assert!(
            e.contains("not a git url") || e.contains("not allowed"),
            "{bad}: {e}"
        );
    }
    let git_err = dep_errs("foo = { git = \"git://host/r\" }");
    assert_eq!(git_err.len(), 1);
    assert!(
        git_err[0].contains("unencrypted") && git_err[0].contains("unauthenticated"),
        "{git_err:?}"
    );
    for bad in ["r4", "sub/repo", ".git", "..\\x"] {
        let e = dep_errs(&format!(
            "foo = {{ git = \"{}\" }}",
            bad.replace('\\', "\\\\")
        ));
        assert!(e[0].contains("not a git url"), "{bad}: {e:?}");
    }
}

#[test]
fn an_ssh_or_scp_url_that_looks_like_an_option_is_refused() {
    assert!(option_like("ssh://host/-oProxyCommand=foo").is_some());
    for bad in [
        "ssh://-oProxyCommand=x/r",
        "ssh://-oProxyCommand=x",
        "ssh://git@-oProxyCommand=x/r",
        "ssh://host/-oProxyCommand=foo",
        "ssh://git@host/-r",
        "SSH://-v@host/r",
        "u@h:-oProxyCommand=x",
        "git@-host:r.git",
        "-u@host:r.git",
    ] {
        let e = classify_url(bad).unwrap_err();
        assert!(
            e.contains("not a git url") && e.contains("`-`"),
            "{bad}: {e}"
        );
        let d = dep_errs(&format!("foo = {{ git = \"{bad}\" }}"));
        assert_eq!(d.len(), 1, "{bad}: {d:?}");
        assert!(d[0].contains("not a git url"), "{bad}: {d:?}");
    }
    for ok in [
        "ssh://git@host/me/-r",
        "ssh://git@host:22/r",
        "git@host:me/-r.git",
        "https://host/-x",
    ] {
        assert!(classify_url(ok).is_ok(), "{ok}");
    }
}

#[test]
fn an_option_hidden_by_brackets_or_escapes_or_a_port_is_refused() {
    for bad in [
        "ssh://[-oProxyCommand=x]/r",
        "ssh://%2doProxyCommand=x/r",
        "ssh://git@%2DoProxyCommand=x/r",
        "ssh://git%40-oProxyCommand=id/repo",
        "ssh://host/%2doProxyCommand=foo",
        "git@[-oProxyCommand=x]:r",
        "git@[::1]:-oProxyCommand=id",
        "git@%2doProxyCommand=x:r",
        "u@h:%2doProxyCommand=x",
    ] {
        let e = classify_url(bad).unwrap_err();
        assert!(
            e.contains("not a git url") && e.contains("`-`"),
            "{bad}: {e}"
        );
        let d = dep_errs(&format!("foo = {{ git = \"{bad}\" }}"));
        assert_eq!(d.len(), 1, "{bad}: {d:?}");
    }
    let cred_errs = dep_errs("foo = { git = \"ssh://user%3apass%40host/repo\" }");
    assert_eq!(cred_errs.len(), 1, "{cred_errs:?}");
    assert!(
        cred_errs[0].contains("user name and password")
            && !cred_errs[0].contains("user:pass")
            && !cred_errs[0].contains("user%3apass"),
        "{cred_errs:?}"
    );
    assert!(crate::package::git::userinfo_problem("ssh://user%3apass%40host/repo").is_some());
    let redacted = crate::package::git::redact_url("ssh://user%3apass%40host/repo");
    assert!(
        !redacted.contains("user:pass") && !redacted.contains("user%3apass"),
        "{redacted}"
    );
    for bad in ["ssh://h:-p/r", "ssh://git@h:-oX/r", "ssh://h:2a2/r"] {
        let e = classify_url(bad).unwrap_err();
        assert!(e.contains("the port is not a number"), "{bad}: {e}");
    }
    for ok in [
        "ssh://h:22/r",
        "ssh://git@h:2222/r",
        "ssh://[::1]:22/r",
        "git@[::1]:me/repo.git",
        "ssh://h/r",
    ] {
        assert!(classify_url(ok).is_ok(), "{ok}");
    }
}

#[test]
fn each_url_error_has_only_the_hint_that_fits_it() {
    let hint = |url: &str| {
        let text =
            format!("[package]\nname = \"x\"\n[dependencies]\nfoo = {{ git = \"{url}\" }}\n");
        let d = parse(FileId(0), &text).expect_err("a bad url").remove(0);
        d.hint
    };
    // A relative path: the hint about the folder the tool is started in.
    let h = hint("sub/repo").expect("a hint");
    assert!(h.contains("different place"), "{h}");
    // Not a path at all: nothing about relative paths.
    for url in [
        "ssh://-oX/r",
        "ssh://h:-p/r",
        "git@[-oX]:r",
        "ext::sh -c x",
        "https://",
    ] {
        let h = hint(url);
        assert!(
            h.as_deref().is_none_or(|h| !h.contains("different place")),
            "{url}: {h:?}"
        );
    }
}

#[test]
fn credentials_in_a_git_url_are_refused_without_printing_them() {
    for url in [
        "https://user:s3cret@host/r.git",
        "https://s3cret@host/r.git",
        "HTTPS://user:s3cret@host/r.git",
        "ssh://git:s3cret@host/r.git",
    ] {
        let e = dep_errs(&format!("foo = {{ git = \"{url}\" }}"));
        assert_eq!(e.len(), 1, "{url}: {e:?}");
        assert!(e[0].contains("user name and password"), "{}", e[0]);
        assert!(!e[0].contains("s3cret"), "{}", e[0]);
    }
    let d = parse(
        FileId(0),
        "[package]\nname = \"x\"\n[dependencies]\nfoo = { git = \"https://user:s3cret@host/r.git\" }\n",
    )
    .unwrap_err();
    let hint = d[0].hint.clone().unwrap();
    assert!(
        hint.contains("credential helper") && !hint.contains("s3cret"),
        "{hint}"
    );
    // A user name for ssh and the scp form are fine.
    for url in [
        "ssh://git@host/r.git",
        "git@host:me/r.git",
        "https://host/r.git",
    ] {
        assert_eq!(git_dep(&format!("foo = {{ git = \"{url}\" }}")).url, url);
    }
}

#[test]
fn an_upper_case_scheme_is_written_in_lower_case() {
    let m = ok(
        "[package]\nname = \"x\"\n\n[dependencies]\nfoo = { git = \"HTTPS://Example.com/Foo\" }\nbar = { git = \"FILE:///tmp/Bar\" }\n",
    );
    let urls: Vec<&str> = m
        .dependencies
        .iter()
        .filter_map(|d| match &d.source {
            Source::Git(g) => Some(g.url.as_str()),
            _ => None,
        })
        .collect();
    assert_eq!(urls, ["https://Example.com/Foo", "file:///tmp/Bar"]);
}

#[test]
fn allow_ffi_lists_package_names() {
    let m = ok("[package]\nname = \"x\"\nallow-ffi = [\"gfx\", \"audio\"]\n");
    assert_eq!(m.allow_ffi, ["gfx", "audio"]);
    assert!(ok("[package]\nname = \"x\"\n").allow_ffi.is_empty());
    assert!(errs("[package]\nname = \"x\"\nallow-ffi = \"gfx\"\n")[0].contains("must be a list"));
    assert!(
        errs("[package]\nname = \"x\"\nallow-ffi = [\"a b\"]\n")[0].contains("lists package names")
    );
}

#[test]
fn branch_and_tag_names_follow_git_check_ref_format() {
    for ok in [
        "main",
        "v1.2.0",
        "dev/x",
        "release-1_2",
        "a@b",
        "feature/x.y",
        "ünï",
    ] {
        assert!(valid_ref_name(ok), "{ok}");
    }
    for bad in [
        "", "@", "-x", "a b", "a~1", "a^", "a:b", "a?", "a*", "a[0]", "a\\b", "a..b", "a//b", "/a",
        "a/", "a.", "a.lock", "x/a.lock", "x.lock/a", ".hidden", "a/.b", "a@{1}", "a\tb",
        "a\u{7f}",
    ] {
        assert!(!valid_ref_name(bad), "{bad:?}");
    }
    assert!(dep_errs("foo = { git = \"/u\", tag = \"v1.lock\" }")[0].contains("not a valid tag"));
    assert!(
        dep_errs("foo = { git = \"/u\", branch = \"a@{1}\" }")[0].contains("not a valid branch")
    );
}

#[test]
fn a_dependency_may_ask_for_features_and_turn_defaults_off() {
    let m = ok(
        "[package]\nname = \"a\"\n\n[dependencies]\nlib = { path = \"../lib\", features = [\"x\", \"y\"], default-features = false }\nother = { path = \"../o\" }\n",
    );
    let lib = &m.dependencies[0];
    let names: Vec<&str> = lib.features.iter().map(|(n, _)| n.as_str()).collect();
    assert_eq!(names, ["x", "y"]);
    assert!(!lib.default_features);
    let other = &m.dependencies[1];
    assert!(other.features.is_empty() && other.default_features);
}

#[test]
fn bad_dependency_features_are_errors() {
    let bad = |dep: &str| {
        let text = format!(
            "[package]\nname = \"a\"\n\n[dependencies]\nlib = {{ path = \"../lib\", {dep} }}\n"
        );
        parse(FileId(0), &text).unwrap_err()[0].message.clone()
    };
    assert_eq!(
        bad("features = \"x\""),
        "`features` must be a list of feature names"
    );
    assert!(bad("features = [\"debug\"]").contains("`debug` is not a valid feature name"));
    assert_eq!(
        bad("default-features = \"no\""),
        "`default-features` must be `true` or `false`"
    );
}

fn rust(text: &str) -> Vec<RustDependency> {
    ok(&format!(
        "[package]\nname = \"x\"\n[rust-dependencies]\n{text}\n"
    ))
    .rust_dependencies
}

fn rust_errs(text: &str) -> Vec<String> {
    errs(&format!(
        "[package]\nname = \"x\"\n[rust-dependencies]\n{text}\n"
    ))
}

/// The message and the text its span covers, for the first error.
fn rust_err_at(text: &str) -> (String, String) {
    let full = format!("[package]\nname = \"x\"\n[rust-dependencies]\n{text}\n");
    let d = parse(FileId(0), &full).expect_err("an error").remove(0);
    let at = full[d.span.start as usize..d.span.end as usize].to_string();
    (d.message, at)
}

#[test]
fn rust_dependencies_in_each_form() {
    let all = rust(
        "rapier = { binding = \"colibri-rapier\", version = \"0.1\" }\nnative = { path = \"native/\" }\nextra = { git = \"https://example.com/x.git\", rev = \"abc1234\", crate = \"x\" }",
    );
    assert_eq!(all.len(), 3);
    assert_eq!(all[0].name, "rapier");
    assert_eq!(
        all[0].source,
        RustSource::Binding {
            crate_name: "colibri-rapier".into(),
            version: "0.1".into()
        }
    );
    assert_eq!(
        all[1].source,
        RustSource::Path {
            path: "native/".into()
        }
    );
    assert_eq!(
        all[2].source,
        RustSource::Git {
            url: "https://example.com/x.git".into(),
            spec: GitSpec::Rev("abc1234".into()),
            crate_name: "x".into()
        }
    );
    assert!(
        all.iter()
            .all(|r| r.default_features && r.features.is_empty())
    );
}

#[test]
fn rust_git_takes_a_tag_a_branch_or_nothing() {
    let spec = |extra: &str| match &rust(&format!(
        "x = {{ git = \"https://example.com/x.git\", crate = \"x\"{extra} }}"
    ))[0]
        .source
    {
        RustSource::Git { spec, .. } => spec.clone(),
        other => panic!("{other:?}"),
    };
    assert_eq!(spec(""), GitSpec::DefaultBranch);
    assert_eq!(spec(", tag = \"v1\""), GitSpec::Tag("v1".into()));
    assert_eq!(spec(", branch = \"dev\""), GitSpec::Branch("dev".into()));
}

#[test]
fn rust_dependency_as_its_own_table_with_features() {
    let m = ok(
        "[package]\nname = \"x\"\n[rust-dependencies.native]\npath = \"native\"\nfeatures = [\"a\", \"b\"]\ndefault-features = false\n",
    );
    let r = &m.rust_dependencies[0];
    assert_eq!(r.name, "native");
    let names: Vec<&str> = r.features.iter().map(|(n, _)| n.as_str()).collect();
    assert_eq!(names, ["a", "b"]);
    assert!(!r.default_features);
}

#[test]
fn no_rust_dependencies_by_default() {
    let m = ok("[package]\nname = \"x\"\n");
    assert!(m.rust_dependencies.is_empty() && m.allow_rust.is_empty());
}

#[test]
fn allow_rust_lists_names_with_their_places() {
    let m = ok("[package]\nname = \"x\"\nallow-rust = [\"physics\", \"audio\"]\n");
    assert_eq!(m.allow_rust, ["physics", "audio"]);
    assert_eq!(m.allow_rust_spans.len(), 2);
    assert!(errs("[package]\nname = \"x\"\nallow-rust = \"a\"\n")[0].contains("must be a list"));
    assert!(
        errs("[package]\nname = \"x\"\nallow-rust = [\"fn\"]\n")[0].contains("lists package names")
    );
}

#[test]
fn rust_unknown_keys_are_reported_at_the_key() {
    let (m, at) = rust_err_at("n = { path = \"p\", colour = \"red\" }");
    assert!(m.contains("unknown key `colour`"), "{m}");
    assert_eq!(at, "colour");
    // `registry` and `optional` are cargo's, not ours.
    assert!(rust_errs("n = { path = \"p\", optional = true }")[0].contains("unknown key"));
}

#[test]
fn rust_needs_exactly_one_source() {
    let (m, at) = rust_err_at("n = { features = [\"a\"] }");
    assert!(m.contains("has no `binding`, `path` or `git`"), "{m}");
    assert!(at.contains("features"), "{at}");
    let (m, at) = rust_err_at("n = { path = \"p\", binding = \"c\", version = \"1\" }");
    assert!(m.contains("both `path` and `binding`"), "{m}");
    assert_eq!(at, "binding");
    let (m, at) =
        rust_err_at("n = { path = \"p\", git = \"https://example.com/x.git\", crate = \"c\" }");
    assert!(m.contains("both `path` and `git`"), "{m}");
    assert_eq!(at, "git");
    assert!(rust_errs("n = \"p\"")[0].contains("must say where the crate is"));
}

#[test]
fn rust_binding_needs_a_version_and_only_it_takes_one() {
    let (m, at) = rust_err_at("n = { binding = \"colibri-x\" }");
    assert!(m.contains("`binding` but no `version`"), "{m}");
    assert_eq!(at, "binding");
    let (m, at) = rust_err_at("n = { path = \"p\", version = \"1\" }");
    assert!(
        m.contains("`version`") && m.contains("only goes with `binding`"),
        "{m}"
    );
    assert_eq!(at, "version");
}

#[test]
fn rust_git_needs_a_crate_and_only_it_takes_one() {
    let (m, at) = rust_err_at("n = { git = \"https://example.com/x.git\" }");
    assert!(m.contains("`git` but no `crate`"), "{m}");
    assert_eq!(at, "git");
    let (m, at) = rust_err_at("n = { binding = \"c\", version = \"1\", crate = \"c\" }");
    assert!(
        m.contains("`crate`") && m.contains("only goes with `git`"),
        "{m}"
    );
    assert_eq!(at, "crate");
    let (m, at) = rust_err_at("n = { path = \"p\", rev = \"abc1234\" }");
    assert!(
        m.contains("`rev`") && m.contains("only goes with `git`"),
        "{m}"
    );
    assert_eq!(at, "rev");
    let (m, _) = rust_err_at(
        "n = { git = \"https://example.com/x.git\", crate = \"c\", rev = \"abc1234\", tag = \"t\" }",
    );
    assert!(
        m.contains("use only one of `rev`, `tag` and `branch`"),
        "{m}"
    );
    // The url and revision rules of `[dependencies]` apply too.
    assert!(rust_errs("n = { git = \"../x\", crate = \"c\" }")[0].contains("relative path"));
    assert!(
        rust_errs("n = { git = \"https://u:s3cret@example.com/x\", crate = \"c\" }")[0]
            .contains("user name and password")
    );
    assert!(
        rust_errs("n = { git = \"https://example.com/x\", crate = \"c\", rev = \"zz\" }")[0]
            .contains("not a commit hash")
    );
}

#[test]
fn rust_key_must_be_a_module_name() {
    for key in ["fn", "my-lib", "1x", "a.b"] {
        // A dotted key is a nested table in TOML, so quote it.
        let (m, at) = rust_err_at(&format!("\"{key}\" = {{ path = \"p\" }}"));
        assert!(
            m.contains("not a valid name for a Rust dependency"),
            "{key}: {m}"
        );
        assert!(at.contains(key), "{key}: {at}");
    }
}

#[test]
fn rust_key_may_not_repeat_or_match_a_dependency() {
    let (m, at) = rust_err_at("n = { path = \"a\" }\n[rust-dependencies.n]\npath = \"b\"");
    assert!(m.contains("listed more than once"), "{m}");
    assert!(at.contains("rust-dependencies.n"), "{at}");
    let text = "[package]\nname = \"x\"\n[dependencies]\nnative = { path = \"../n\" }\n[rust-dependencies]\nnative = { path = \"native\" }\n";
    let d = parse(FileId(0), text).expect_err("a clash").remove(0);
    assert!(
        d.message
            .contains("both a dependency and a Rust dependency")
    );
    assert_eq!(&text[d.span.start as usize..d.span.end as usize], "native");
    // The rust key, not the dependency key, is the one the error points at.
    assert!(d.span.start as usize > text.find("[rust-dependencies]").unwrap());
}

#[test]
fn one_crate_under_two_keys_is_an_error_at_the_second() {
    let text = "[package]\nname = \"x\"\n[rust-dependencies]\na = { binding = \"colibri-x\", version = \"0.1\" }\nb = { binding = \"colibri-x\", version = \"0.2\" }\n";
    let d = parse(FileId(0), text).expect_err("same crate").remove(0);
    assert!(
        d.message.contains("`b` is the same crate as `a`"),
        "{}",
        d.message
    );
    assert_eq!(&text[d.span.start as usize..d.span.end as usize], "b");
    // The same folder written two ways, and the same crate from the registry and from git.
    assert!(
        rust_errs("a = { path = \"native\" }\nb = { path = \"./native/\" }")[0]
            .contains("same crate")
    );
    assert!(
        rust_errs(
            "a = { binding = \"c\", version = \"1\" }\nb = { binding = \"c\", version = \"1\" }"
        )[0]
        .contains("same crate")
    );
    // Different crates, or the same name from another place, are fine.
    assert_eq!(
        rust("a = { path = \"one\" }\nb = { path = \"two\" }").len(),
        2
    );
}

#[test]
fn a_git_crate_is_the_same_with_or_without_dot_git_and_a_slash() {
    let e = rust_errs(
        "a = { git = \"https://example.com/r.git\", crate = \"c\" }\nb = { git = \"https://example.com/r/\", crate = \"c\" }",
    );
    assert!(e[0].contains("same crate"), "{e:?}");
    // Another crate of the same repository is another crate.
    assert_eq!(
        rust("a = { git = \"https://example.com/r\", crate = \"c\" }\nb = { git = \"https://example.com/r\", crate = \"d\" }")
            .len(),
        2
    );
}

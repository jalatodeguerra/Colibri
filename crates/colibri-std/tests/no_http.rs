//! `colibri-std` without its `http` feature (`default-features = false`): no `ureq`, no `rustls`
//! and no C-building TLS crate, and `import http` is the error of any module that does not
//! exist. Everything that does not need TLS is still there, `net` and `httpd` included.
//!
//! Run with `cargo test -p colibri-std --no-default-features --test no_http`.
#![cfg(not(feature = "http"))]

use colibri_runtime::{self as colibri, Cap};

fn vm() -> colibri::Vm {
    let mut vm = colibri::Vm::builder()
        .stdout(Box::new(colibri::SharedBuffer::new()))
        .allow(Cap::Net)
        .allow(Cap::Os)
        .allow(Cap::Fs)
        .build();
    colibri_std::install(&mut vm).unwrap();
    vm
}

#[test]
fn http_is_not_in_the_module_list_or_the_interfaces() {
    assert!(!colibri_std::MODULES.contains(&"http"));
    let names: Vec<&str> = colibri_std::MODULES.to_vec();
    for kept in ["net", "process", "fs", "json", "url", "regex"] {
        assert!(names.contains(&kept), "{kept}");
    }
    assert_eq!(colibri_std::interfaces().len(), colibri_std::MODULES.len());
    assert!(colibri_std::sources().iter().any(|s| s.name == "httpd"));
}

#[test]
fn importing_http_is_the_unknown_module_error() {
    let mut vm = vm();
    let err = vm
        .load_source(
            "app/main.colibri",
            "import http\nfn main() {\n    let _ = http.get(\"http://x\")\n}\n",
        )
        .expect_err("there is no http module in this build")
        .render(false);
    assert!(err.contains("no module `http`"), "{err}");
    // The same without the standard library's `Vm`, as `colibri check` and a language server
    // see it.
    let config = colibri::CheckConfig {
        interfaces: colibri_std::interfaces(),
        caps: colibri::CapSet::all(),
        ..colibri::CheckConfig::default()
    };
    let report = colibri::check_source_with("a.colibri", "import http\n", &config);
    assert!(report.has_errors());
    assert!(report.render(false).contains("no module `http`"));
}

#[test]
fn the_rest_of_the_network_stack_is_still_there() {
    let mut vm = vm();
    vm.load_source(
        "app/main.colibri",
        "import net\nimport httpd\nimport url\nfn main() {\n    let u = url.parse(\"https://example.com/a?b=1\").expect(\"parses\")\n    print(u.scheme)\n}\n",
    )
    .unwrap_or_else(|e| panic!("{}", e.render(false)));
}

#[test]
fn net_keeps_its_tls_names_and_they_fail_with_one_clear_error() {
    let out = colibri::SharedBuffer::new();
    let mut vm = colibri::Vm::builder()
        .stdout(Box::new(out.clone()))
        .allow(Cap::Net)
        .allow(Cap::Fs)
        .build();
    colibri_std::install(&mut vm).unwrap();
    vm.load_source(
        "app/main.colibri",
        r#"import net

fn main() {
    let client = net.tls_client()
    client.set_insecure(true)
    match net.tls_server("x", "y") {
        ok(_) => print("unexpected")
        err(e) => print(e.message())
    }
    match net.connect_tls("127.0.0.1:1", client) {
        ok(_) => print("unexpected")
        err(e) => print(e.message())
    }
}
"#,
    )
    .unwrap_or_else(|e| panic!("{}", e.render(false)));
    vm.run_main().unwrap_or_else(|e| panic!("{e}"));
    let text = out.contents();
    assert_eq!(text.matches("has no TLS").count(), 2, "{text}");
}

//! What the TLS part of `net` asks the host for, which the reference (`guide/std/net.md`) states:
//! connecting and listening need `net`, reading a certificate and key from files needs `fs`, and
//! building a client or a server configuration from text asks for nothing. The same in a build
//! without the `tls` feature, where the names exist and fail when used.

use colibri_runtime as colibri;

fn check(source: &str, caps: &[colibri::Cap]) -> String {
    let mut set = colibri::CapSet::none();
    for cap in caps {
        set.insert(*cap);
    }
    let config = colibri::CheckConfig {
        interfaces: colibri_std::interfaces(),
        sources: colibri_std::sources(),
        caps: set,
        ..colibri::CheckConfig::default()
    };
    colibri::check_source_with("a.colibri", source, &config).render(false)
}

#[test]
fn configurations_from_text_need_no_capability() {
    let text = "import net\nfn main() -> Result[()] {\n    let c = net.tls_client()\n    c.add_roots(\"x\")?\n    c.set_insecure(false)\n    let s = net.tls_server(\"a\", \"b\")?\n    s.reload_pem(\"a\", \"b\")?\n    return ok(())\n}\n";
    assert_eq!(check(text, &[]), "");
}

#[test]
fn connecting_and_listening_need_net() {
    let connect = "import net\nfn main() -> Result[()] {\n    let c = net.tls_client()\n    let _ = net.connect_tls(\"h:1\", c)?\n    return ok(())\n}\n";
    let text = check(connect, &[]);
    assert!(
        text.contains("`net.connect_tls` needs the `net` capability"),
        "{text}"
    );
    assert_eq!(text.matches("Error:").count(), 1, "{text}");
    assert_eq!(check(connect, &[colibri::Cap::Net]), "");

    let listen = "import net\nfn main() -> Result[()] {\n    let s = net.tls_server(\"a\", \"b\")?\n    let _ = net.listen_tls(\"127.0.0.1:0\", s)?\n    return ok(())\n}\n";
    let text = check(listen, &[]);
    assert!(
        text.contains("`net.listen_tls` needs the `net` capability"),
        "{text}"
    );
    assert_eq!(text.matches("Error:").count(), 1, "{text}");
    assert_eq!(check(listen, &[colibri::Cap::Net]), "");
}

#[test]
fn certificate_files_need_fs_and_only_that() {
    let files = "import net\nfn main() -> Result[()] {\n    let _ = net.tls_server_files(\"c.pem\", \"k.pem\")?\n    return ok(())\n}\n";
    let text = check(files, &[]);
    assert!(
        text.contains("`net.tls_server_files` needs the `fs` capability"),
        "{text}"
    );
    assert_eq!(text.matches("Error:").count(), 1, "{text}");
    assert_eq!(check(files, &[colibri::Cap::Fs]), "");
}

#[test]
fn starting_tls_on_a_connection_needs_nothing_more() {
    let text = "import net\nfn upgrade(c: net.Conn, t: net.TlsClient, s: net.TlsServer) -> Result[()] {\n    c.start_tls(\"h\", t)?\n    c.accept_tls(s)?\n    c.handshake()?\n    let _ = c.is_tls()\n    return ok(())\n}\n";
    assert_eq!(check(text, &[]), "");
}

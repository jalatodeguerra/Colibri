//! What `websocket` asks the host for, which the reference (`guide/std/websocket.md`) states:
//! connecting needs `net` (as `net.connect` does); everything that works on a connection or a
//! request that something else already gave (`accept`, `adopt`, `negotiate`, the settings and
//! every method of a socket) needs nothing, and `httpd.websocket` is part of `httpd`, which needs
//! `net` and the clock and nothing more for it.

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
fn connecting_needs_net_and_only_that() {
    for call in [
        "websocket.connect(\"ws://h/\")?",
        "websocket.connect_with(\"ws://h/\", websocket.options())?",
    ] {
        let text = format!(
            "import websocket\nfn main() -> Result[()] {{\n    let _ = {call}\n    return ok(())\n}}\n"
        );
        let name = call.split('(').next().unwrap();
        let said = check(&text, &[]);
        assert!(
            said.contains(&format!("`{name}` needs the `net` capability")),
            "{said}"
        );
        assert_eq!(said.matches("Error:").count(), 1, "{said}");
        assert_eq!(check(&text, &[colibri::Cap::Net]), "");
    }
}

#[test]
fn settings_and_the_work_on_a_connection_that_was_given_need_no_capability() {
    let text = r#"import net
import websocket

fn serve(c: net.Conn, t: net.TlsClient) -> Result[()] {
    let o = websocket.options()
    o.add_header("Origin", "https://example.com")
    o.add_subprotocol("chat")
    o.set_tls(t)
    o.set_max_message(1000)
    o.set_max_frame(1000)
    o.set_handshake_timeout(1.0)
    o.set_close_timeout(1.0)
    let ws = websocket.accept(c, o)?
    let other = websocket.adopt(c, o, "")
    let _ = websocket.negotiate("websocket", "upgrade", "k", "13", "", o)?
    ws.set_timeout(1.0)
    ws.set_max_message(10)
    ws.set_max_frame(10)
    ws.send_text("a")?
    ws.send_bytes(Bytes())?
    ws.ping(Bytes())?
    let _ = ws.receive()?
    let _ = (ws.subprotocol(), ws.close_code(), ws.close_reason(), ws.is_open(), ws.path())
    let _ = (ws.header("x"), ws.peer_addr(), ws.local_addr())
    ws.close(1000, "")?
    other.abort()
    return ok(())
}
"#;
    assert_eq!(check(text, &[]), "");
}

#[test]
fn httpd_websocket_asks_for_what_httpd_asks_for() {
    let text = "import httpd\nimport websocket\nfn on(ws: websocket.Socket) -> Result[()] => ok(())\nfn h(r: httpd.Request) -> httpd.Response => httpd.websocket(r, on)\n";
    let said = check(text, &[]);
    assert!(said.contains("needs the `net` capability"), "{said}");
    assert_eq!(check(text, &[colibri::Cap::Net, colibri::Cap::Clock]), "");
}

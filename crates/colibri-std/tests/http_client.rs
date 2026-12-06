//! Integration tests for `http.Client` and `http.Options` against local `TcpListener` servers.

use std::collections::BTreeMap;
use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::sync::mpsc;
use std::thread;
use std::time::Duration;

use colibri_runtime as colibri;

struct Req {
    method: String,
    path: String,
    headers: BTreeMap<String, String>,
    body: String,
}

fn read_request(stream: &mut TcpStream) -> Option<Req> {
    let mut data = Vec::new();
    let mut buf = [0u8; 1024];
    let end = loop {
        let n = stream.read(&mut buf).ok()?;
        if n == 0 {
            return None;
        }
        data.extend_from_slice(&buf[..n]);
        if let Some(i) = data.windows(4).position(|w| w == b"\r\n\r\n") {
            break i + 4;
        }
    };
    let head = String::from_utf8_lossy(&data[..end]).into_owned();
    let mut lines = head.split("\r\n");
    let first = lines.next().unwrap_or("");
    let mut parts = first.split(' ');
    let method = parts.next().unwrap_or("").to_string();
    let path = parts.next().unwrap_or("").to_string();
    let mut headers = BTreeMap::new();
    for line in lines {
        if line.is_empty() {
            break;
        }
        if let Some((k, v)) = line.split_once(':') {
            headers.insert(k.trim().to_ascii_lowercase(), v.trim().to_string());
        }
    }
    let length: usize = headers
        .get("content-length")
        .and_then(|v| v.parse().ok())
        .unwrap_or(0);
    while data.len() < end + length {
        let n = stream.read(&mut buf).ok()?;
        if n == 0 {
            break;
        }
        data.extend_from_slice(&buf[..n]);
    }
    let body = String::from_utf8_lossy(&data[end..end.saturating_add(length).min(data.len())])
        .into_owned();
    Some(Req {
        method,
        path,
        headers,
        body,
    })
}

fn write_response(stream: &mut TcpStream, status: &str, extra_headers: &str, body: &str) {
    let _ = write!(
        stream,
        "HTTP/1.1 {status}\r\nContent-Length: {}\r\nConnection: close\r\n{extra_headers}\r\n{body}",
        body.len()
    );
    let _ = stream.flush();
}

fn spawn_server(handler: impl Fn(TcpStream) + Send + Sync + 'static) -> String {
    let listener = TcpListener::bind("127.0.0.1:0").expect("binds");
    let port = listener.local_addr().unwrap().port();
    let handler = std::sync::Arc::new(handler);
    thread::spawn(move || {
        for stream in listener.incoming().flatten() {
            let handler = std::sync::Arc::clone(&handler);
            thread::spawn(move || handler(stream));
        }
    });
    format!("http://127.0.0.1:{port}")
}

fn run(vars: &[(&str, &str)], body: &str) -> String {
    let mut header = String::from("import http\nfn main() {\n");
    for (k, v) in vars {
        header.push_str(&format!("    let {k} = \"{v}\"\n"));
    }
    let source = format!("{header}{body}\n}}\n");
    let (done, finished) = mpsc::channel();
    thread::spawn(move || {
        let out = colibri::SharedBuffer::new();
        let mut vm = colibri::Vm::builder()
            .stdout(Box::new(out.clone()))
            .allow(colibri::Cap::Net)
            .build();
        colibri_std::install(&mut vm).expect("installs");
        vm.load_source("app/main.colibri", &source)
            .unwrap_or_else(|e| panic!("{}", e.render(false)));
        vm.run_main()
            .unwrap_or_else(|e| panic!("{}", e.render(false)));
        let _ = done.send(out.contents());
    });
    finished
        .recv_timeout(Duration::from_secs(30))
        .expect("the script finished")
}

#[test]
fn base_url_joining_and_get_post_request() {
    let main_base = spawn_server(|mut stream| {
        let Some(req) = read_request(&mut stream) else {
            return;
        };
        let ct = req
            .headers
            .get("content-type")
            .cloned()
            .unwrap_or_else(|| "none".to_string());
        let resp = format!("{} {} ct={} body={}", req.method, req.path, ct, req.body);
        write_response(&mut stream, "200 OK", "", &resp);
    });
    let other_base = spawn_server(|mut stream| {
        let Some(req) = read_request(&mut stream) else {
            return;
        };
        let resp = format!("other:{}", req.path);
        write_response(&mut stream, "200 OK", "", &resp);
    });

    let out = run(
        &[("base", &main_base), ("other", &other_base)],
        r#"
    let c = http.client()
    c.set_base_url("{base}/api/")
    print((c.get("/hello") or panic("g1")).body)
    print((c.get("items?page=2") or panic("g2")).body)
    print((c.get("{other}/abs") or panic("g3")).body)
    print((c.post("/echo", "hi") or panic("p1")).body)
    c.set_header("Content-Type", "application/json")
    print((c.post("/echo", "json-body") or panic("p2")).body)
    c.set_base_url("{base}/items")
    print((c.get("?page=3") or panic("g4")).body)
"#,
    );
    assert_eq!(
        out,
        "GET /api/hello ct=none body=\n\
         GET /api/items?page=2 ct=none body=\n\
         other:/abs\n\
         POST /api/echo ct=text/plain; charset=utf-8 body=hi\n\
         POST /api/echo ct=application/json body=json-body\n\
         GET /items?page=3 ct=none body=\n"
    );
}

#[test]
fn default_headers_merge_override_and_remove() {
    let base = spawn_server(|mut stream| {
        let Some(req) = read_request(&mut stream) else {
            return;
        };
        let tok = req
            .headers
            .get("x-token")
            .cloned()
            .unwrap_or_else(|| "-".to_string());
        let shared = req
            .headers
            .get("x-shared")
            .cloned()
            .unwrap_or_else(|| "-".to_string());
        let per = req
            .headers
            .get("x-per")
            .cloned()
            .unwrap_or_else(|| "-".to_string());
        let resp = format!(
            "{} {} tok={} shared={} per={} body={}",
            req.method, req.path, tok, shared, per, req.body
        );
        write_response(&mut stream, "200 OK", "", &resp);
    });

    let out = run(
        &[("base", &base)],
        r#"
    let c = http.client()
    c.set_base_url(base)
    c.set_header("X-Token", "secret")
    c.set_header("X-Shared", "default")
    print((c.get("/a") or panic("a")).body)

    let mut o = http.options()
    o.headers = {"x-shared": "override", "X-Per": "req"}
    o.body = "put-body"
    print((c.request("put", "/b", o) or panic("b")).body)

    c.remove_header("x-token")
    print((c.get("/c") or panic("c")).body)
"#,
    );
    assert_eq!(
        out,
        "GET /a tok=secret shared=default per=- body=\n\
         PUT /b tok=secret shared=override per=req body=put-body\n\
         GET /c tok=- shared=default per=- body=\n"
    );
}

#[test]
fn streaming_and_timeouts() {
    let base = spawn_server(|mut stream| {
        let Some(req) = read_request(&mut stream) else {
            return;
        };
        if req.path == "/slow" {
            thread::sleep(Duration::from_millis(800));
            write_response(&mut stream, "200 OK", "", "late");
            return;
        }
        let tag = req
            .headers
            .get("x-tag")
            .cloned()
            .unwrap_or_else(|| "none".to_string());
        let body = format!("{}:{}:{}\n", req.method, tag, req.body);
        let chunk = format!("{:x}\r\n{body}\r\n0\r\n\r\n", body.len());
        let _ = write!(
            stream,
            "HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n{chunk}"
        );
    });

    let out = run(
        &[("base", &base)],
        r#"
    let c = http.client()
    c.set_base_url(base)
    c.set_header("X-Tag", "cli")

    let s1 = c.get_stream("/s1") or panic("s1")
    print(s1.status)
    print(s1.body.read_line() or panic("l1"))

    let mut o = http.options()
    o.headers = {"X-Tag": "req"}
    o.body = "stream-in"
    let s2 = c.request_stream("POST", "/s2", o) or panic("s2")
    print(s2.body.read_line() or panic("l2"))

    let mut fast = http.options()
    fast.timeout = some(0.1)
    print(c.request("GET", "/slow", fast).err().expect("opt timeout").as[http.Error]())

    c.set_timeout(0.1)
    print(c.get("/slow").err().expect("client timeout").as[http.Error]())
"#,
    );
    assert_eq!(
        out,
        "200\nsome(\"GET:cli:\")\nsome(\"POST:req:stream-in\")\nsome(Timeout)\nsome(Timeout)\n"
    );
}

#[test]
fn redirects_max_bytes_and_allow_loopback() {
    let base = spawn_server(|mut stream| {
        let Some(req) = read_request(&mut stream) else {
            return;
        };
        match req.path.as_str() {
            "/r1" => write_response(&mut stream, "302 Found", "Location: /r2\r\n", ""),
            "/r2" => write_response(&mut stream, "302 Found", "Location: /final\r\n", ""),
            "/final" => write_response(&mut stream, "200 OK", "", "ok"),
            "/five" => write_response(&mut stream, "200 OK", "", "12345"),
            "/six" => write_response(&mut stream, "200 OK", "", "123456"),
            _ => write_response(&mut stream, "404 Not Found", "", ""),
        }
    });

    let out = run(
        &[("base", &base)],
        r#"
    let c = http.client()
    c.set_base_url(base)

    // Redirect limits
    c.set_max_redirects(0)
    print((c.get("/r1") or panic("r0")).status)
    c.set_max_redirects(1)
    print(c.get("/r1").err().expect("too many").as[http.Error]())
    c.set_max_redirects(5)
    print((c.get("/r1") or panic("r5")).body)

    // Body size limit
    c.set_max_bytes(5)
    print((c.get("/five") or panic("five")).body)
    print(c.get("/six").err().expect("too large").as[http.Error]())

    // Loopback control
    c.set_allow_loopback(false)
    let e = c.get("/final").err().expect("blocked")
    print(e.as[http.Error]())
    print(e.message().contains("loopback"))
    c.set_allow_loopback(true)
    print((c.get("/final") or panic("allowed")).body)
"#,
    );
    assert_eq!(
        out,
        "302\nsome(Other)\nok\n12345\nsome(TooLarge)\nsome(Other)\ntrue\nok\n"
    );
}

#[test]
fn client_and_options_need_net_capability() {
    for (name, call) in [
        ("http.client", "http.client()"),
        ("http.options", "http.options()"),
    ] {
        let mut vm = colibri::Vm::builder().build();
        colibri_std::install(&mut vm).expect("installs");
        let source = format!("import http\nfn main() {{\n    let _ = {call}\n}}\n");
        let err = vm
            .load_source("app/main.colibri", &source)
            .expect_err("refused without net")
            .render(false);
        assert!(
            err.contains(&format!("`{name}` needs the `net` capability")),
            "{err}"
        );
    }
}

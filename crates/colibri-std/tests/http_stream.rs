//! `http.get_stream` and `http.request_stream` against a server inside the test process whose
//! pieces go out when the script says so: the script asks `/next` for the next piece after it
//! has read what came before, so a client that waited for the whole body would hang (the test
//! gives up after a while and fails).

#![cfg(feature = "http")]

use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::mpsc;
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::Duration;

use colibri_runtime as colibri;

/// One piece of what `/stream` sends; the first goes out at once, the others one for each
/// request of `/next`. `Close` ends the connection.
enum Piece {
    Bytes(Vec<u8>),
    Close,
}

fn bytes(s: &str) -> Piece {
    Piece::Bytes(s.as_bytes().to_vec())
}

/// A chunk of the chunked transfer coding.
fn chunk(s: &str) -> String {
    format!("{:x}\r\n{s}\r\n", s.len())
}

const CHUNKED_HEAD: &str =
    "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nTransfer-Encoding: chunked\r\n\r\n";

/// The head of a request, and its body if it has a length.
fn read_request(stream: &mut TcpStream) -> Option<(String, String)> {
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
    let length: usize = head
        .lines()
        .find_map(|l| {
            let (n, v) = l.split_once(':')?;
            n.eq_ignore_ascii_case("content-length")
                .then(|| v.trim().parse().ok())?
        })
        .unwrap_or(0);
    while data.len() < end + length {
        let n = stream.read(&mut buf).ok()?;
        if n == 0 {
            break;
        }
        data.extend_from_slice(&buf[..n]);
    }
    let body = String::from_utf8_lossy(&data[end..]).into_owned();
    let first = head.lines().next().unwrap_or("");
    let line = first.split(' ').take(2).collect::<Vec<_>>().join(" ");
    Some((line, body))
}

/// Serves `/stream` (and `/next`, which releases the next piece of it); returns the base URL.
fn serve(pieces: Vec<Piece>) -> String {
    let listener = TcpListener::bind("127.0.0.1:0").expect("binds");
    let port = listener.local_addr().unwrap().port();
    let (gate, released) = mpsc::channel::<()>();
    let pieces = Arc::new(Mutex::new(Some((pieces, released))));
    thread::spawn(move || {
        for stream in listener.incoming().flatten() {
            let (pieces, gate) = (Arc::clone(&pieces), gate.clone());
            thread::spawn(move || handle(stream, &pieces, &gate));
        }
    });
    format!("http://127.0.0.1:{port}")
}

type Script = Arc<Mutex<Option<(Vec<Piece>, mpsc::Receiver<()>)>>>;

fn handle(mut stream: TcpStream, script: &Script, gate: &mpsc::Sender<()>) {
    let Some((line, body)) = read_request(&mut stream) else {
        return;
    };
    match line.as_str() {
        "GET /next" => {
            let _ = gate.send(());
            let _ = stream
                .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\nok");
        }
        "POST /echo-stream" => {
            let text = format!("{}\n{}\n", line, body.to_uppercase());
            let _ = write!(
                stream,
                "HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n{}{}0\r\n\r\n",
                chunk(&text[..4]),
                chunk(&text[4..])
            );
        }
        "GET /stream" => {
            let Some((pieces, released)) = script.lock().unwrap().take() else {
                return;
            };
            for (i, piece) in pieces.into_iter().enumerate() {
                if i > 0 && released.recv_timeout(Duration::from_secs(20)).is_err() {
                    return;
                }
                match piece {
                    Piece::Bytes(b) => {
                        if stream.write_all(&b).and_then(|()| stream.flush()).is_err() {
                            return;
                        }
                    }
                    Piece::Close => return,
                }
            }
        }
        _ => {
            let _ = stream.write_all(
                b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
            );
        }
    }
}

/// Runs `body` as the contents of `main` (with `base` bound to the server's URL and `r` to the
/// streamed answer of `/stream`) on a thread, and gives what it printed; fails if it does not
/// finish in time.
fn run(base: &str, body: &str) -> String {
    let source = format!("import http\nfn main() {{\n    let base = \"{base}\"\n{body}\n}}\n");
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
        .expect("the script finished (or it panicked)")
}

#[test]
fn events_are_read_before_the_server_has_finished() {
    let base = serve(vec![
        bytes(&format!("{CHUNKED_HEAD}{}", chunk("data: one\n\n"))),
        bytes(&chunk("data: two\n\n")),
        bytes(&format!("{}0\r\n\r\n", chunk("data: three\n\n"))),
    ]);
    let out = run(
        &base,
        r#"
    let r = http.get_stream("{base}/stream") or panic("open")
    print(r.status)
    print(r.headers["content-type"])
    print(r.headers["transfer-encoding"])
    for i in 0..3 {
        print(r.body.read_line() or panic("read"))
        print(r.body.read_line() or panic("blank"))
        // Only now does the server send the next one: a client that waited for the end of the
        // body would never get here.
        if i < 2 {
            http.get("{base}/next") or panic("next")
        }
    }
    print(r.body.read_line() or panic("end"))
    print(r.body.read(10) or panic("r"))
"#,
    );
    assert_eq!(
        out,
        "200\ntext/event-stream\nchunked\nsome(\"data: one\")\nsome(\"\")\nsome(\"data: two\")\nsome(\"\")\nsome(\"data: three\")\nsome(\"\")\nnone\nb\"\"\n"
    );
}

#[test]
fn a_line_is_whole_whatever_the_chunks_are_and_a_read_gives_what_has_come() {
    let base = serve(vec![
        bytes(&format!("{CHUNKED_HEAD}{}", chunk("da"))),
        bytes(&chunk("ta: x\nrest")),
        bytes(&format!("{}0\r\n\r\n", chunk("!"))),
    ]);
    let out = run(
        &base,
        r#"
    let r = http.get_stream("{base}/stream") or panic("open")
    // The line is in two chunks, and the second goes out when asked for.
    http.get("{base}/next") or panic("next")
    print(r.body.read_line() or panic("a"))
    // What has arrived of the next line, as soon as there is some.
    let first = r.body.read(100) or panic("b")
    print(first.to_str_lossy())
    http.get("{base}/next") or panic("next")
    print(r.body.read_exact(1) or panic("c"))
    print(r.body.read_line() or panic("d"))
    match r.body.read_exact(1) {
        ok(_) => print("more?")
        err(e) => print(e.as[http.Error]())
    }
"#,
    );
    assert_eq!(
        out,
        "some(\"data: x\")\nrest\nb\"!\"\nnone\nsome(UnexpectedEnd)\n"
    );
}

#[test]
fn a_content_length_body_arrives_in_pieces() {
    let base = serve(vec![
        bytes("HTTP/1.1 200 OK\r\nContent-Length: 10\r\n\r\nabcd"),
        bytes("efghij"),
    ]);
    let out = run(
        &base,
        r#"
    let r = http.get_stream("{base}/stream") or panic("open")
    print(r.headers["content-length"])
    print(r.body.read(100) or panic("r"))
    http.get("{base}/next") or panic("next")
    print(r.body.read_until("hi".to_bytes(), 100) or panic("b"))
    print(r.body.read(100) or panic("r"))
    print(r.body.read(100) or panic("r"))
"#,
    );
    assert_eq!(out, "10\nb\"abcd\"\nsome(b\"efg\")\nb\"j\"\nb\"\"\n");
}

#[test]
fn a_body_cut_short_is_read_to_the_cut_and_then_an_error() {
    let base = serve(vec![
        bytes("HTTP/1.1 200 OK\r\nContent-Length: 50\r\n\r\nhello\n"),
        Piece::Close,
    ]);
    let out = run(
        &base,
        r#"
    let r = http.get_stream("{base}/stream") or panic("open")
    print(r.body.read_line() or panic("a"))
    http.get("{base}/next") or panic("next")
    match r.body.read_line() {
        ok(line) => print("line {line}")
        err(e) => {
            print(e.as[http.Error]())
            print(e.message().contains("cut short"))
        }
    }
"#,
    );
    assert_eq!(out, "some(\"hello\")\nsome(UnexpectedEnd)\ntrue\n");
}

#[test]
fn close_ends_a_read_that_waits_and_later_reads_fail() {
    let base = serve(vec![
        bytes(&format!("{CHUNKED_HEAD}{}", chunk("one\n"))),
        bytes(&chunk("two\n")),
    ]);
    let out = run(
        &base,
        r#"
    let r = http.get_stream("{base}/stream") or panic("open")
    print(r.body.read_line() or panic("a"))
    let waiting = go (fn() -> str {
        match r.body.read_line() {
            ok(line) => return "line"
            err(e) => return "{e.as[http.Error]()}"
        }
    })()
    wait(0.05)
    print(waiting.done())
    r.body.close()
    r.body.close()
    print(waiting.join())
    match r.body.read_line() {
        ok(_) => print("read?")
        err(e) => print(e.as[http.Error]())
    }
"#,
    );
    assert_eq!(out, "some(\"one\")\nfalse\nsome(Closed)\nsome(Closed)\n");
}

#[test]
fn other_coroutines_run_while_a_read_waits_and_the_timeout_is_for_the_head_only() {
    let base = serve(vec![
        bytes(&format!("{CHUNKED_HEAD}{}", chunk("first\n"))),
        bytes(&format!("{}0\r\n\r\n", chunk("second\n"))),
    ]);
    let out = run(
        &base,
        r#"
    // The body outlives the timeout: it counts for connecting and the head.
    http.set_timeout(0.3)
    let r = http.get_stream("{base}/stream") or panic("open")
    print(r.body.read_line() or panic("a"))
    let mut ticks = 0
    let ticker = go (fn() {
        while true {
            ticks += 1
            wait(0.01)
        }
    })()
    // How fast the ticker runs with no read pending, on this machine and right now: a loaded
    // CI runner can sleep far past 10 ms, so the pace during the read is compared with this
    // instead of with a fixed count.
    wait(0.25)
    let alone = ticks
    let reader = go (fn() -> str {
        return r.body.read_line().expect("line").expect("some")
    })()
    wait(0.5)
    print(reader.done())
    // This window is twice as long as the baseline one, so the same pace gives twice the
    // baseline count; a quarter of that pace still shows that the timers ran during the read.
    let during = ticks - alone
    print(during > 1 && during * 2 >= alone)
    http.get("{base}/next") or panic("next")
    print(reader.join())
    ticker.cancel()
"#,
    );
    assert_eq!(out, "some(\"first\")\nfalse\ntrue\nsecond\n");
}

/// A head and a body of `len` bytes with that `content-length`.
fn sized(body: &[u8]) -> Piece {
    let mut out = format!("HTTP/1.1 200 OK\r\nContent-Length: {}\r\n\r\n", body.len()).into_bytes();
    out.extend_from_slice(body);
    Piece::Bytes(out)
}

#[test]
fn a_line_longer_than_the_buffer_is_read_whole() {
    // 400 KB is more than the 256 KiB the body thread keeps unread and less than the 1 MiB
    // line limit: the reader must let the thread go past its buffer, or both wait for ever.
    let mut body = b"data: ".to_vec();
    body.extend(std::iter::repeat_n(b'x', 400_000));
    body.extend_from_slice(b"\n\nend\n");
    let base = serve(vec![sized(&body)]);
    let out = run(
        &base,
        r#"
    let r = http.get_stream("{base}/stream") or panic("open")
    print((r.body.read_line() or panic("a")).expect("line").len())
    print(r.body.read_line() or panic("b"))
    print(r.body.read_line() or panic("c"))
    print(r.body.read_line() or panic("d"))
"#,
    );
    assert_eq!(out, "400006\nsome(\"\")\nsome(\"end\")\nnone\n");
}

#[test]
fn read_exact_and_read_until_wait_for_more_than_the_buffer_holds() {
    let mut body = vec![b'a'; 300_000];
    body.extend(std::iter::repeat_n(b'b', 300_000));
    body.extend_from_slice(b";rest");
    let base = serve(vec![sized(&body)]);
    let out = run(
        &base,
        r#"
    let r = http.get_stream("{base}/stream") or panic("open")
    let a = r.body.read_exact(300000) or panic("a")
    print(a.len())
    let b = r.body.read_until(";".to_bytes(), 1000000) or panic("b")
    print(b.expect("piece").len())
    print(r.body.read_line() or panic("c"))
"#,
    );
    assert_eq!(out, "300000\n300000\nsome(\"rest\")\n");
}

#[test]
fn request_stream_sends_the_method_headers_and_body() {
    let base = serve(Vec::new());
    let out = run(
        &base,
        r#"
    let r = http.request_stream("post", "{base}/echo-stream", {"x-a": "b"}, "hi there") or panic("open")
    print(r.status)
    print(r.body.read_line() or panic("a"))
    print(r.body.read_line() or panic("b"))
    print(r.body.read_line() or panic("c"))
    print(http.request_stream("no way", "{base}/stream", {:}, "").err().expect("bad").message())
    print(http.get_stream("http://127.0.0.1:1/").err().expect("refused").as[http.Error]())
    print(http.get_stream("not a url").err().expect("url").as[http.Error]())
"#,
    );
    assert_eq!(
        out,
        "200\nsome(\"POST /echo-stream\")\nsome(\"HI THERE\")\nnone\nhttp: `no way` is not an HTTP method\nsome(Connect)\nsome(InvalidUrl)\n"
    );
}

#[test]
fn streaming_needs_the_net_capability() {
    let mut vm = colibri::Vm::builder().build();
    colibri_std::install(&mut vm).expect("installs");
    let err = vm
        .load_source(
            "app/main.colibri",
            "import http\nfn main() {\n    http.get_stream(\"http://127.0.0.1:1/\")\n}\n",
        )
        .and_then(|()| vm.run_main().map(|_| ()))
        .expect_err("refused without the capability");
    assert!(err.render(false).contains("net"), "{}", err.render(false));
}

#[test]
fn a_read_with_a_timeout_ends_with_timeout_and_the_body_stays_usable() {
    let base = serve(vec![
        bytes(&format!("{CHUNKED_HEAD}{}", chunk("one\n"))),
        bytes(&format!("{}0\r\n\r\n", chunk("two\n"))),
    ]);
    let out = run(
        &base,
        r#"
    let r = http.get_stream("{base}/stream") or panic("open")
    r.body.set_timeout(0.2)
    print(r.body.read_line() or panic("a"))
    // The server waits for `/next`: nothing arrives within the timeout.
    match r.body.read_line() {
        ok(_) => print("line?")
        err(e) => {
            print(e.as[http.Error]())
            print(e.message().contains("set_timeout"))
        }
    }
    match r.body.read_exact(3) {
        ok(_) => print("bytes?")
        err(e) => print(e.as[http.Error]())
    }
    // Nothing was taken, and the body goes on when the server does.
    http.get("{base}/next") or panic("next")
    r.body.set_timeout(0.0)
    print(r.body.read_line() or panic("b"))
    print(r.body.read(10) or panic("r"))
"#,
    );
    assert_eq!(
        out,
        "some(\"one\")\nsome(Timeout)\ntrue\nsome(Timeout)\nsome(\"two\")\nb\"\"\n"
    );
}

/// A server whose `/idle` sends one event and then goes quiet, counting how many of its
/// connections the client has closed (`/closed` tells the count); returns the base URL.
fn serve_idle() -> String {
    let listener = TcpListener::bind("127.0.0.1:0").expect("binds");
    let port = listener.local_addr().unwrap().port();
    let closed = Arc::new(AtomicUsize::new(0));
    thread::spawn(move || {
        for mut stream in listener.incoming().flatten() {
            let closed = Arc::clone(&closed);
            thread::spawn(move || {
                let Some((line, _)) = read_request(&mut stream) else {
                    return;
                };
                if line == "GET /idle" {
                    let head = format!("{CHUNKED_HEAD}{}", chunk("data: hi\n\n"));
                    if stream.write_all(head.as_bytes()).is_err() {
                        return;
                    }
                    // Silent from now on: it only watches for the client to go away.
                    let mut buf = [0u8; 64];
                    let _ = stream.set_read_timeout(Some(Duration::from_secs(20)));
                    if matches!(stream.read(&mut buf), Ok(0) | Err(_)) {
                        closed.fetch_add(1, Ordering::SeqCst);
                    }
                } else {
                    let body = closed.load(Ordering::SeqCst).to_string();
                    let _ = write!(
                        stream,
                        "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                        body.len()
                    );
                }
            });
        }
    });
    format!("http://127.0.0.1:{port}")
}

#[test]
fn closing_an_idle_body_lets_the_connection_go_at_once() {
    let base = serve_idle();
    // The server sends nothing more, and the script stays alive for the whole check: the close
    // is seen because the client shut it down, not because the process ended.
    let out = run(
        &base,
        r#"
    let r = http.get_stream("{base}/idle") or panic("open")
    print(r.body.read_line() or panic("a"))
    print(http.get("{base}/closed").expect("count").body)
    r.body.close()
    wait(0.5)
    print(http.get("{base}/closed").expect("count").body)
"#,
    );
    assert_eq!(out, "some(\"data: hi\")\n0\n1\n");
}

#[test]
fn dropping_an_idle_body_lets_the_connection_go_at_once() {
    let base = serve_idle();
    let out = run(
        &base,
        r#"
    let open_and_forget = fn() {
        let r = http.get_stream("{base}/idle") or panic("open")
        print(r.body.read_line() or panic("a"))
    }
    open_and_forget()
    wait(0.5)
    print(http.get("{base}/closed").expect("count").body)
"#,
    );
    assert_eq!(out, "some(\"data: hi\")\n1\n");
}

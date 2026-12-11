//! Many WebSockets wait on the one poller thread: no thread for each. Idle connections (Colibri
//! in `receive`, the peer silent) cost no thread, as plain `net` ones do (`net_idle_threads.rs`);
//! both ends are measured, Colibri as the server of a hundred clients (`httpd.websocket`) and as
//! the client of a hundred connections. This is a file of its own because it counts the threads
//! of the whole process, which the other tests (they run in threads of one process) would
//! pollute. The count is read the way `net_idle_threads.rs` reads it.
#![cfg(any(target_os = "linux", target_os = "macos", windows))]

use std::net::TcpListener;
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use colibri_runtime as colibri;

#[path = "support/ws.rs"]
#[allow(dead_code)]
mod support;

use support::*;

const CONNECTIONS: usize = 100;

/// How many threads the process may have more than before the test, while the connections wait:
/// the `Vm`'s thread, the poller, the peer's thread and the few of the pool that a connect used.
/// With a thread for every connection it would be a hundred more.
const MAY_GROW_BY: usize = 12;

/// How many threads the process has now.
#[cfg(target_os = "linux")]
fn threads() -> usize {
    std::fs::read_dir("/proc/self/task")
        .expect("lists the threads")
        .count()
}

/// How many threads the process has now.
#[cfg(target_os = "macos")]
fn threads() -> usize {
    let mut info = std::mem::MaybeUninit::<libc::proc_taskinfo>::zeroed();
    let size = std::mem::size_of::<libc::proc_taskinfo>() as libc::c_int;
    // SAFETY: `info` is a valid `proc_taskinfo` of `size` bytes for the call to fill in, and the
    // process asks about itself.
    let (got, info) = unsafe {
        let got = libc::proc_pidinfo(
            libc::getpid(),
            libc::PROC_PIDTASKINFO,
            0,
            info.as_mut_ptr().cast(),
            size,
        );
        (got, info.assume_init())
    };
    assert_eq!(got, size, "proc_pidinfo failed");
    usize::try_from(info.pti_threadnum).expect("a thread count")
}

/// How many threads the process has now.
#[cfg(windows)]
fn threads() -> usize {
    use windows_sys::Win32::Foundation::{CloseHandle, INVALID_HANDLE_VALUE};
    use windows_sys::Win32::System::Diagnostics::ToolHelp::{
        CreateToolhelp32Snapshot, TH32CS_SNAPTHREAD, THREADENTRY32, Thread32First, Thread32Next,
    };
    use windows_sys::Win32::System::Threading::GetCurrentProcessId;
    // SAFETY: plain calls of the system; the snapshot handle is checked and closed, and the
    // entry is a valid `THREADENTRY32` with its size set, as `Thread32First` asks.
    unsafe {
        let pid = GetCurrentProcessId();
        let snapshot = CreateToolhelp32Snapshot(TH32CS_SNAPTHREAD, 0);
        assert_ne!(snapshot, INVALID_HANDLE_VALUE, "no thread snapshot");
        let mut entry: THREADENTRY32 = std::mem::zeroed();
        entry.dwSize = std::mem::size_of::<THREADENTRY32>() as u32;
        let mut count = 0;
        let mut more = Thread32First(snapshot, &mut entry);
        while more != 0 {
            if entry.th32OwnerProcessID == pid {
                count += 1;
            }
            more = Thread32Next(snapshot, &mut entry);
        }
        CloseHandle(snapshot);
        count
    }
}

fn wait_for_threads_to_end(before: usize) {
    let began = Instant::now();
    while threads() > before {
        assert!(
            began.elapsed() < LIMIT,
            "{} threads are left from {before} after the Vm was dropped",
            threads()
        );
        thread::sleep(Duration::from_millis(10));
    }
}

/// Colibri serves `CONNECTIONS` sockets, each in a coroutine of the connection, all waiting in
/// `receive` while the count is taken.
fn colibri_is_the_server() {
    let before = threads();
    let source = r#"import httpd

fn echo(ws: websocket.Socket) -> Result[()] {
    while true {
        let m = ws.receive()?
        match m {
            some(msg) => match msg {
                Text(t) => ws.send_text("echo:{t}")?
                Binary(b) => ws.send_bytes(b)?
            }
            none => return ok(())
        }
    }
    return ok(())
}

fn main() -> Result[()] {
    let server = httpd.listen("127.0.0.1:0", httpd.Options { log_errors: false })?
    publish(server.addr())
    let handler = fn(r: httpd.Request) -> Result[httpd.Response] {
        if r.path == "/__stop" {
            server.stop(5.0)
            return ok(httpd.text(200, "stopping\n"))
        }
        return ok(httpd.websocket(r, echo))
    }
    server.serve(handler)?
    return ok(())
}
"#;
    let (addr, done) = serve(
        &[colibri::Cap::Net, colibri::Cap::Os],
        source.to_string(),
        |_| {},
    );
    let mut clients: Vec<Raw> = Vec::new();
    for i in 0..CONNECTIONS {
        let (mut raw, head) = raw_client(&addr, "/", "");
        assert!(head.starts_with("HTTP/1.1 101 "), "{head}");
        // The server's coroutine for this socket has run, and now waits for the next message.
        raw.send(&from_client(true, TEXT, format!("{i}").as_bytes()));
        assert_eq!(
            raw.read(),
            Wire::Frame {
                fin: true,
                opcode: TEXT,
                payload: format!("echo:{i}").into_bytes()
            }
        );
        clients.push(raw);
    }
    let during = threads();
    assert!(
        during <= before + MAY_GROW_BY,
        "{CONNECTIONS} idle sockets: {before} threads before, {during} with them open"
    );
    for raw in &mut clients {
        raw.send(&from_client(true, CLOSE, &close_body(1000, "")));
        assert_eq!(raw.read_close().0, 1000);
    }
    let answer = http(
        &addr,
        "GET /__stop HTTP/1.1\r\nHost: h\r\nConnection: close\r\n\r\n",
    );
    assert!(answer.status().contains("200"), "{}", answer.status());
    done.recv_timeout(LIMIT).unwrap().unwrap();
    wait_for_threads_to_end(before + 2);
}

/// Colibri opens `CONNECTIONS` sockets to one peer thread and waits in `receive` on every one.
fn colibri_is_the_client() {
    use std::io::Write;
    let before = threads();
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap().to_string();
    // The peer answers every handshake, holds the sockets silent until the script has counted
    // the threads, then sends one text to each and answers the close frames.
    let (go_tx, go_rx) = std::sync::mpsc::channel::<()>();
    let peer = thread::spawn(move || {
        let mut held = Vec::new();
        for _ in 0..CONNECTIONS {
            let (mut tcp, _) = listener.accept().unwrap();
            tcp.set_read_timeout(Some(LIMIT)).unwrap();
            let head = read_head(&mut tcp);
            let key = header_of(&head, "sec-websocket-key").unwrap();
            let accept = tungstenite::handshake::derive_accept_key(key.as_bytes());
            tcp.write_all(format!("HTTP/1.1 101 Switching Protocols\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Accept: {accept}\r\n\r\n").as_bytes()).unwrap();
            held.push(Raw::new(tcp));
        }
        go_rx.recv_timeout(LIMIT).unwrap();
        for (i, raw) in held.iter_mut().enumerate() {
            raw.send(&from_server(true, TEXT, format!("to {i}").as_bytes()));
        }
        let mut codes = Vec::new();
        for raw in &mut held {
            let (code, _) = raw.read_close();
            raw.send(&from_server(true, CLOSE, &close_body(code, "")));
            codes.push(code);
        }
        codes
    });
    let marks = Arc::new(Mutex::new(Vec::new()));
    let (mut vm, out) = vm_with(&[colibri::Cap::Net]);
    let m = Arc::clone(&marks);
    vm.register_fn("mark", move || m.lock().unwrap().push(threads()))
        .unwrap();
    let go = Mutex::new(go_tx);
    vm.register_fn("release", move || {
        let _ = go.lock().unwrap().send(());
    })
    .unwrap();
    run_in(
        &mut vm,
        &format!(
            r#"fn reading(ws: websocket.Socket) -> str {{
    match ws.receive() {{
        ok(m) => return show(m)
        err(e) => return describe(e)
    }}
}}

fn main() -> Result[()] {{
    let mut sockets: List[websocket.Socket] = []
    let mut readers: List[Coroutine[str]] = []
    for i in 0..{CONNECTIONS} {{
        let ws = websocket.connect("ws://{addr}/")?
        sockets.push(ws)
        readers.push(go reading(ws))
    }}
    // Every reader is waiting by now, and has been for a moment.
    wait(0.2)
    mark()
    release()
    let mut texts = 0
    for r in readers {{
        if r.join().starts_with("text(to ") {{
            texts += 1
        }}
    }}
    for ws in sockets {{
        ws.close(1000, "")?
    }}
    print("texts {{texts}}")
    return ok(())
}}
"#
        ),
    );
    drop(vm);
    assert_eq!(out.contents(), format!("texts {CONNECTIONS}\n"));
    let marks = marks.lock().unwrap().clone();
    assert_eq!(marks.len(), 1);
    assert!(
        marks[0] <= before + MAY_GROW_BY,
        "{CONNECTIONS} idle sockets: {before} threads before, {} with them open",
        marks[0]
    );
    let codes = peer.join().unwrap();
    assert_eq!(codes, vec![1000; CONNECTIONS]);
    wait_for_threads_to_end(before + 2);
}

/// One test, so that the two halves never run at the same time (the count is the process's).
#[test]
fn a_hundred_sockets_cost_no_thread_each_at_either_end() {
    colibri_is_the_server();
    colibri_is_the_client();
}

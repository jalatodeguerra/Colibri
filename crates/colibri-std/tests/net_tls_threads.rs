//! Many TLS connections wait on the one poller thread: no thread for each. A connection that is
//! idle after its handshake (Colibri reading, the rustls peer silent) costs no thread, as a plain
//! one does not (`net_idle_threads.rs`); both ends are measured, Colibri as the client of a rustls
//! server and as the server of a rustls client. This is a file of its own because it counts the
//! threads of the whole process, which the other tests (they run in threads of one process) would
//! pollute. The count is read the way `net_idle_threads.rs` reads it, on the three systems it is
//! written for.
#![cfg(all(
    any(target_os = "linux", target_os = "macos", windows),
    feature = "tls"
))]

use std::io::Read;
use std::net::{TcpListener, TcpStream};
use std::sync::mpsc;
use std::thread;
use std::time::{Duration, Instant};

use colibri_runtime as colibri;
use rustls::pki_types::ServerName;
use rustls::{ClientConnection, ServerConnection};

#[path = "support/tls.rs"]
#[allow(dead_code)]
mod support;

use support::*;

const CONNECTIONS: usize = 300;

/// How many threads the process may have more than before the test, while the connections wait:
/// the poller, the peer's thread, and the few threads of the pool that the connects used. With a
/// thread for every connection it would be three hundred.
const MAY_GROW_BY: usize = 8;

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

/// Runs `source` (it prints a count of closed connections) on a `Vm` that has `mark` (the thread
/// count, pushed to the returned list), `pem`, and `publish` (sends an address to the peer).
fn run(source: &str, addr_for_peer: Option<mpsc::Sender<String>>) -> (String, Vec<usize>) {
    let marks = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
    let out = colibri::SharedBuffer::new();
    let mut vm = colibri::Vm::builder()
        .stdout(Box::new(out.clone()))
        .allow(colibri::Cap::Net)
        .build();
    colibri_std::install(&mut vm).unwrap();
    let m = std::sync::Arc::clone(&marks);
    vm.register_fn("mark", move || m.lock().unwrap().push(threads()))
        .unwrap();
    vm.register_fn("pem", |name: String| pem_named(&name))
        .unwrap();
    vm.register_fn("publish", move |addr: String| {
        if let Some(tx) = &publish {
            tx.send(addr).unwrap();
        }
    })
    .unwrap();
    vm.load_source("app/main.colibri", source)
        .unwrap_or_else(|e| panic!("{}", e.render(false)));
    vm.run_main().unwrap_or_else(|e| panic!("{e}"));
    // Dropping the `Vm` ends the poller and the pool's threads.
    drop(vm);
    let marks = marks.lock().unwrap().clone();
    (out.contents(), marks)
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

/// Colibri connects `CONNECTIONS` times to a rustls server and reads from every one of them.
fn colibri_is_the_client() {
    let before = threads();
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap().to_string();
    let config = server_config(SERVER, SERVER_KEY);
    // The peer completes every handshake, holds the connections silent until Colibri has closed
    // its ends, and reads what each end sent (close_notify and the end of the stream).
    let peer = thread::spawn(move || {
        let mut held = Vec::new();
        for _ in 0..CONNECTIONS {
            let (mut tcp, _) = listener.accept().unwrap();
            with_timeouts(&tcp);
            let mut conn = ServerConnection::new(config.clone()).unwrap();
            while conn.is_handshaking() {
                conn.complete_io(&mut tcp).expect("the handshake completes");
            }
            held.push((conn, tcp));
        }
        for (_, mut tcp) in held {
            let mut sink = Vec::new();
            let _ = tcp.read_to_end(&mut sink);
        }
    });
    let source = format!(
        r#"import net

fn reading(c: net.Conn) -> str {{
    match c.read(1) {{
        ok(_) => return "data"
        err(e) => return "{{e.as[net.Error]().expect("a net error")}}"
    }}
}}

fn main() -> Result[()] {{
    let cfg = net.tls_client()
    cfg.add_roots(pem("ca"))?
    let mut conns: List[net.Conn] = []
    let mut readers: List[Coroutine[str]] = []
    for i in 0..{CONNECTIONS} {{
        let c = net.connect_tls("{addr}", cfg)?
        conns.push(c)
        readers.push(go reading(c))
    }}
    // Every reader is waiting by now, and has been for a moment.
    wait(0.5)
    mark()
    wait(0.5)
    mark()
    for c in conns {{
        c.close()
    }}
    let mut closed = 0
    for r in readers {{
        if r.join() == "Closed" {{
            closed += 1
        }}
    }}
    print("closed {{closed}}")
    return ok(())
}}
"#
    );
    // The listener is bound to 127.0.0.1, whose name the test certificate carries.
    let (text, marks) = run(&source, None);
    peer.join().unwrap();
    assert_eq!(text, format!("closed {CONNECTIONS}\n"));
    check_marks("Colibri as the client", before, &marks);
    wait_for_threads_to_end(before);
}

/// A rustls client connects `CONNECTIONS` times to a Colibri server, and every connection waits
/// in a read.
fn colibri_is_the_server() {
    let before = threads();
    let (tx, rx) = mpsc::channel::<String>();
    let config = client_config(&[CA]);
    let peer = thread::spawn(move || {
        let addr = rx.recv().unwrap();
        let mut held = Vec::new();
        for _ in 0..CONNECTIONS {
            let mut tcp = TcpStream::connect(&addr).unwrap();
            with_timeouts(&tcp);
            let name = ServerName::try_from("localhost".to_string()).unwrap();
            let mut conn = ClientConnection::new(config.clone(), name).unwrap();
            while conn.is_handshaking() {
                conn.complete_io(&mut tcp).expect("the handshake completes");
            }
            held.push((conn, tcp));
        }
        for (_, mut tcp) in held {
            let mut sink = Vec::new();
            let _ = tcp.read_to_end(&mut sink);
        }
    });
    let source = format!(
        r#"import net

fn reading(c: net.Conn) -> str {{
    match c.read(1) {{
        ok(_) => return "data"
        err(e) => return "{{e.as[net.Error]().expect("a net error")}}"
    }}
}}

fn main() -> Result[()] {{
    let cfg = net.tls_server(pem("server"), pem("server-key"))?
    let l = net.listen_tls("127.0.0.1:0", cfg)?
    publish(l.addr())
    let mut conns: List[net.Conn] = []
    let mut readers: List[Coroutine[str]] = []
    for i in 0..{CONNECTIONS} {{
        let c = l.accept()?
        conns.push(c)
        // The handshake runs in the reader, so that the next accept does not wait for it.
        readers.push(go reading(c))
    }}
    wait(0.5)
    mark()
    wait(0.5)
    mark()
    for c in conns {{
        c.close()
    }}
    let mut closed = 0
    for r in readers {{
        if r.join() == "Closed" {{
            closed += 1
        }}
    }}
    l.close()
    print("closed {{closed}}")
    return ok(())
}}
"#
    );
    let (text, marks) = run(&source, Some(tx));
    peer.join().unwrap();
    assert_eq!(text, format!("closed {CONNECTIONS}\n"));
    check_marks("Colibri as the server", before, &marks);
    wait_for_threads_to_end(before);
}

fn check_marks(what: &str, before: usize, marks: &[usize]) {
    assert_eq!(marks.len(), 2, "{what}: {marks:?}");
    println!("{CONNECTIONS} idle TLS connections, {what}: {before} threads before, {marks:?} then");
    for n in marks {
        assert!(
            *n <= before + MAY_GROW_BY,
            "{what}: {n} threads with {CONNECTIONS} idle connections, from {before}"
        );
    }
}

/// One test, the scenarios one after the other: they count the threads of the whole process, so no
/// other test of this file may run beside them.
#[test]
fn idle_tls_connections_use_a_few_threads() {
    colibri_is_the_client();
    colibri_is_the_server();
}

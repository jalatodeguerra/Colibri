//! `net` sockets make progress while a driver owns the main thread's loop (`Ctx::take_main_loop`):
//! the poller's completions wake the driver's own loop, which sleeps in between. The "window
//! system" is the headless stand-in of the runtime's tests (a queue and a condvar). Loopback only,
//! no fixed ports and no sleep that a result has to beat: a driver that is not woken gives up
//! after its patience and says so.

#[path = "../../colibri-runtime/tests/support/headless.rs"]
mod headless;

use std::io::{BufRead, BufReader, Write};
use std::net::TcpStream;
use std::sync::mpsc;
use std::time::Duration;

use colibri_runtime as colibri;
use headless::{Event, OsLoop};

const PATIENCE: Duration = Duration::from_secs(20);

#[test]
fn a_socket_makes_progress_while_the_driver_sleeps_in_its_own_loop() {
    let os = OsLoop::new().with_patience(PATIENCE);
    let out = colibri::SharedBuffer::new();
    let mut vm = colibri::Vm::builder()
        .stdout(Box::new(out.clone()))
        .allow(colibri::Cap::Net)
        .build();
    colibri_std::install(&mut vm).expect("installs");
    let (addr_tx, addr_rx) = mpsc::channel::<String>();
    vm.register_fn("announce", move |addr: String| {
        let _ = addr_tx.send(addr);
    })
    .unwrap();
    {
        let os = os.clone();
        vm.register_fn("open_window", move |cx: &mut colibri::Ctx| {
            let os = os.clone();
            cx.take_main_loop(move |ml| os.run(ml, true, |_, _| Ok(())))
                .map_err(|e| e.to_string())
        })
        .unwrap();
    }
    {
        let proxy = os.proxy();
        vm.register_fn("close_window", move || proxy.send(Event::Quit))
            .unwrap();
    }
    vm.load_source(
        "app/main.colibri",
        r#"import net

fn serve(l: net.Listener) {
    let c = l.accept().expect("accepted")
    defer c.close()
    print("accepted")
    let hello = c.read_line().expect("read")
    print("got {hello}")
    c.write("world\n").expect("written")
    print("answered")
    close_window()
}

fn main() {
    let l = net.listen("127.0.0.1:0").expect("listens")
    go serve(l)
    announce(l.addr())
    open_window()
}
"#,
    )
    .unwrap();
    // The peer is plain Rust on its own thread: it connects once told where, says hello, and reads
    // the answer. Nothing it does is timed by a sleep.
    let peer = std::thread::spawn(move || {
        let addr = addr_rx
            .recv_timeout(PATIENCE)
            .expect("the program announces its address");
        let mut s = TcpStream::connect(&addr).expect("connects");
        s.set_read_timeout(Some(PATIENCE)).unwrap();
        s.write_all(b"hello\n").unwrap();
        let mut line = String::new();
        BufReader::new(s).read_line(&mut line).unwrap();
        line
    });
    vm.run_main().unwrap();
    vm.run_event_loop().unwrap();
    assert_eq!(peer.join().unwrap(), "world\n");
    assert_eq!(
        out.contents(),
        "accepted\ngot Some(\"hello\")\nanswered\n".replace("Some(\"hello\")", "some(\"hello\")")
    );
    // Woken by the socket's readiness, in a handful of turns: the driver was asleep between.
    assert!(os.wakes() >= 1, "the poller never woke the driver");
    assert!(os.sleeps() >= 1);
    assert!(os.turns() < 40, "{} turns", os.turns());
}

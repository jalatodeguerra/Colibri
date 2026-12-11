//! A peer cannot make a WebSocket hold more than the `Vm`'s memory limit: a frame that is within
//! the frame limit and a message put together from frames that are, both far over the limit of
//! the `Vm`, end the program with the memory limit's error and not with an allocation of the
//! size the peer announced. (This binary installs the counting allocator, which the limit is
//! enforced with.)

use colibri_runtime as colibri;

#[path = "support/ws.rs"]
#[allow(dead_code)]
mod support;

use support::*;

#[global_allocator]
static ALLOC: colibri::CountingAlloc<std::alloc::System> =
    colibri::CountingAlloc(std::alloc::System);

const MIB: usize = 1 << 20;

/// Runs a script that receives one message from a raw peer that sends `bytes` (and then reads
/// until the connection ends) under a memory limit of 8 MiB; the result of the run.
fn receive_under_the_limit(bytes: Vec<u8>) -> Result<String, colibri::Error> {
    let (addr, peer) = raw_server(move |mut raw| {
        // The peer may be cut off part way: that is what the limit does to it.
        use std::io::Write;
        let _ = raw.tcp.write_all(&bytes);
        let mut sink = [0u8; 4096];
        use std::io::Read;
        while matches!(raw.tcp.read(&mut sink), Ok(n) if n > 0) {}
    });
    let out = colibri::SharedBuffer::new();
    let mut vm = colibri::Vm::builder()
        .stdout(Box::new(out.clone()))
        .allow(colibri::Cap::Net)
        .memory_limit(8 * MIB as u64)
        .build();
    colibri_std::install(&mut vm).expect("installs");
    let source = format!(
        r#"{PRELUDE}fn main() -> Result[()] {{
    let ws = websocket.connect("ws://{addr}/")?
    print(show(ws.receive()?))
    return ok(())
}}
"#
    );
    let result = vm
        .load_source("app/main.colibri", &source)
        .and_then(|()| vm.run_main())
        .map(|()| out.contents());
    drop(vm);
    peer.join().unwrap();
    result
}

#[test]
fn a_message_under_the_limit_is_received() {
    let out =
        receive_under_the_limit(from_server(true, BINARY, &vec![7u8; MIB])).expect("received");
    assert_eq!(out, format!("binary({MIB})\n"));
}

#[test]
fn one_big_frame_ends_the_program_with_the_memory_limit_error() {
    let result = receive_under_the_limit(from_server(true, BINARY, &vec![7u8; 15 * MIB]));
    assert!(
        matches!(result, Err(colibri::Error::MemoryLimit { .. })),
        "{result:?}"
    );
}

#[test]
fn a_message_in_many_frames_ends_the_program_with_the_memory_limit_error() {
    let mut bytes = from_server(false, BINARY, &vec![7u8; 3 * MIB]);
    for _ in 0..3 {
        bytes.extend(from_server(false, 0, &vec![7u8; 3 * MIB]));
    }
    bytes.extend(from_server(true, 0, &vec![7u8; 3 * MIB]));
    let result = receive_under_the_limit(bytes);
    assert!(
        matches!(result, Err(colibri::Error::MemoryLimit { .. })),
        "{result:?}"
    );
}

#[test]
fn a_message_in_many_small_frames_is_counted_as_it_grows() {
    // Each frame is small and gone once it is added; only the message adding up is over the limit.
    let mut bytes = from_server(false, BINARY, &vec![7u8; 64 * 1024]);
    for _ in 0..198 {
        bytes.extend(from_server(false, 0, &vec![7u8; 64 * 1024]));
    }
    bytes.extend(from_server(true, 0, &vec![7u8; 64 * 1024]));
    let result = receive_under_the_limit(bytes);
    assert!(
        matches!(result, Err(colibri::Error::MemoryLimit { .. })),
        "{result:?}"
    );
}

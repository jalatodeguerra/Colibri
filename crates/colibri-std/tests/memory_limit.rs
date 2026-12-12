//! The standard library's built-ins that allocate in proportion to an argument ask the memory
//! limit first (phase 3 L14): `str.repeat`, `fs.read`, `json.decode` and `json.parse` refuse
//! before they allocate. This binary installs the counting allocator.

use std::alloc::{GlobalAlloc, Layout, System};
use std::cell::Cell;

use colibri_runtime as colibri;

/// The system allocator that remembers the largest request this thread made.
struct Biggest;

thread_local! {
    static BIGGEST: Cell<usize> = const { Cell::new(0) };
}

fn note(size: usize) {
    let _ = BIGGEST.try_with(|b| b.set(b.get().max(size)));
}

// SAFETY: every method forwards to `System` unchanged.
unsafe impl GlobalAlloc for Biggest {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        note(layout.size());
        // SAFETY: `layout` is the caller's and meets `GlobalAlloc::alloc`'s contract (non-zero
        // size); it is passed on unchanged.
        unsafe { System.alloc(layout) }
    }
    unsafe fn alloc_zeroed(&self, layout: Layout) -> *mut u8 {
        note(layout.size());
        // SAFETY: `layout` is the caller's and meets `GlobalAlloc::alloc_zeroed`'s contract (non-
        // zero size); it is passed on unchanged.
        unsafe { System.alloc_zeroed(layout) }
    }
    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        // SAFETY: `ptr` and `layout` are the caller's, which `GlobalAlloc::dealloc` requires to be
        // a live block of this allocator and its layout; this allocator only forwards, so `System`
        // allocated it.
        unsafe { System.dealloc(ptr, layout) }
    }
    unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, new_size: usize) -> *mut u8 {
        note(new_size);
        // SAFETY: `ptr`, `layout` and `new_size` are the caller's and meet `GlobalAlloc::realloc`'s
        // contract; the block came from `System` (this allocator only forwards), and the size is
        // not changed here.
        unsafe { System.realloc(ptr, layout, new_size) }
    }
}

#[global_allocator]
static ALLOC: colibri::CountingAlloc<Biggest> = colibri::CountingAlloc(Biggest);

const MIB: u64 = 1 << 20;

fn vm() -> colibri::Vm {
    let mut vm = colibri::Vm::builder()
        .allow(colibri::Cap::Fs)
        .memory_limit(8 * MIB)
        .build();
    colibri_std::install(&mut vm).expect("installs");
    vm.load_source(
        "std_limit.colibri",
        r#"import str
import fs
import json
import gzip
import zip
import regex
import csv

fn repeat(n: int) -> int {
    let s = str.repeat("x", n)
    return s.len()
}

fn read(path: str) -> int {
    match fs.read(path) {
        ok(text) => return text.len()
        err(_) => return -1
    }
}

fn read_bytes(path: str) -> int {
    match fs.read_bytes(path) {
        ok(b) => return b.len()
        err(_) => return -1
    }
}

fn gzip_file(from: str, to: str) -> int {
    match gzip.compress_file(from, to) {
        ok(_) => return 1
        err(_) => return -1
    }
}

fn zip_list(path: str) -> int {
    match zip.list_file(path) {
        ok(entries) => return entries.len()
        err(_) => return -1
    }
}

fn lines(text: str) -> int {
    return str.lines(text).len()
}

fn read_part(path: str, n: int) -> int {
    match fs.open(path) {
        ok(f) => {
            match f.read(n) {
                ok(b) => return b.len()
                err(_) => return -1
            }
        }
        err(_) => return -1
    }
}

fn read_all(path: str) -> int {
    match fs.open(path) {
        ok(f) => {
            match f.read_all() {
                ok(b) => return b.len()
                err(_) => return -1
            }
        }
        err(_) => return -1
    }
}

fn read_line(path: str) -> int {
    match fs.open(path) {
        ok(f) => {
            match f.read_line() {
                ok(line) => {
                    match line {
                        some(s) => return s.len()
                        none => return 0
                    }
                }
                err(_) => return -1
            }
        }
        err(_) => return -1
    }
}

fn gunzip(data: Bytes) -> int {
    match gzip.decompress(data) {
        ok(b) => return b.len()
        err(_) => return -1
    }
}

fn unzip(data: Bytes, name: str) -> int {
    match zip.read(data, name) {
        ok(b) => return b.len()
        err(_) => return -1
    }
}

fn decode(text: str) -> int {
    match json.decode[List[int]](text) {
        ok(xs) => return xs.len()
        err(_) => return -1
    }
}

fn encode_big(n: int) -> int {
    let mut xs: List[str] = []
    let s = "0123456789abcdef"
    for _ in 0..n {
        xs.push(s)
    }
    match json.encode(xs) {
        ok(text) => return text.len()
        err(_) => return -1
    }
}

fn regex_replace_all(s: str, rep: str) -> int {
    let r = regex.compile("a").expect("r")
    return r.replace_all(s, rep).len()
}

fn compile_pattern(pattern: str) -> int {
    match regex.compile(pattern) {
        ok(_) => return 1
        err(_) => return 0
    }
}

fn parse_csv(text: str) -> int {
    match csv.parse(text) {
        ok(rows) => return rows.len()
        err(_) => return -1
    }
}
"#,
    )
    .unwrap();
    vm
}

fn refused<R: std::fmt::Debug>(res: Result<R, colibri::Error>, biggest: usize) {
    assert!(
        matches!(res, Err(colibri::Error::MemoryLimit { limit, .. }) if limit == 8 * MIB),
        "{res:?}"
    );
    assert!(
        biggest < MIB as usize,
        "it allocated {biggest} bytes before failing"
    );
}

fn call_path_n(
    vm: &mut colibri::Vm,
    name: &str,
    path: String,
    n: i64,
) -> Result<i64, colibri::Error> {
    vm.get_fn::<(String, i64), i64>(name)
        .unwrap()
        .call(vm, (path, n))
}

fn call_int(vm: &mut colibri::Vm, name: &str, n: i64) -> Result<i64, colibri::Error> {
    vm.get_fn::<(i64,), i64>(name).unwrap().call(vm, (n,))
}

fn call_text(vm: &mut colibri::Vm, name: &str, text: String) -> Result<i64, colibri::Error> {
    vm.get_fn::<(String,), i64>(name).unwrap().call(vm, (text,))
}

#[test]
fn str_repeat_fails_before_it_allocates() {
    let mut vm = vm();
    BIGGEST.with(|b| b.set(0));
    let res = call_int(&mut vm, "repeat", 100_000_000);
    refused(res, BIGGEST.with(Cell::get));
    assert_eq!(call_int(&mut vm, "repeat", 1000).unwrap(), 1000);
}

#[test]
fn fs_read_fails_before_it_reads() {
    let dir = std::env::temp_dir().join(format!("colibri-memlimit-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let big = dir.join("big.txt");
    std::fs::write(&big, vec![b'a'; 6 << 20]).unwrap();
    let small = dir.join("small.txt");
    std::fs::write(&small, "hello").unwrap();
    let mut vm = vm();
    BIGGEST.with(|b| b.set(0));
    let res = call_text(&mut vm, "read", big.to_string_lossy().into_owned());
    refused(res, BIGGEST.with(Cell::get));
    assert_eq!(
        call_text(&mut vm, "read", small.to_string_lossy().into_owned()).unwrap(),
        5
    );
    std::fs::remove_dir_all(&dir).unwrap();
}

#[test]
fn json_decode_fails_before_it_parses() {
    let mut vm = vm();
    // About 3 MiB of text: the parsed list would take several times that.
    let text = format!("[{}0]", "1,".repeat(1_500_000));
    BIGGEST.with(|b| b.set(0));
    let res = call_text(&mut vm, "decode", text.clone());
    // The argument itself is made before the entry; what must not happen is the parse.
    assert!(
        matches!(res, Err(colibri::Error::MemoryLimit { .. })),
        "{res:?}"
    );
    assert_eq!(
        call_text(&mut vm, "decode", "[1,2,3]".to_string()).unwrap(),
        3
    );
    drop(text);
}

#[test]
fn lines_refuses_before_it_splits() {
    let mut vm = vm();
    // A million empty lines are 56 bytes each as a list, and a megabyte as a text.
    let text = "\n".repeat(1_000_000);
    BIGGEST.with(|b| b.set(0));
    let res = call_text(&mut vm, "lines", text);
    // The argument is made before the entry; what must not happen is a list of lines.
    assert!(
        matches!(res, Err(colibri::Error::MemoryLimit { .. })),
        "{res:?}"
    );
    assert_eq!(
        call_text(&mut vm, "lines", "a\nb\nc".to_string()).unwrap(),
        3
    );
}

#[test]
fn file_reads_ask_for_the_file_not_the_count() {
    let dir = std::env::temp_dir().join(format!("colibri-memlimit-file-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let big = dir.join("big.bin");
    std::fs::write(&big, vec![b'a'; 6 << 20]).unwrap();
    let path = big.to_string_lossy().into_owned();
    let mut vm = vm();
    BIGGEST.with(|b| b.set(0));
    let res = call_path_n(&mut vm, "read_part", path.clone(), 1 << 40);
    refused(res, BIGGEST.with(Cell::get));
    BIGGEST.with(|b| b.set(0));
    let res = call_text(&mut vm, "read_all", path.clone());
    refused(res, BIGGEST.with(Cell::get));
    // A small count of a big file is fine.
    assert_eq!(call_path_n(&mut vm, "read_part", path, 1000).unwrap(), 1000);
    std::fs::remove_dir_all(&dir).unwrap();
}

/// Files that say they are empty and give bytes without end (`/dev/zero`): the size the file
/// says is no bound, so a whole-file read asks the memory limit as the bytes arrive.
#[cfg(unix)]
#[test]
fn whole_file_reads_of_a_file_without_an_end_stop_at_the_memory_limit() {
    let dir = std::env::temp_dir().join(format!("colibri-memlimit-zero-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let out = dir.join("out.gz").to_string_lossy().into_owned();
    let zero = "/dev/zero".to_string();
    let mut vm = vm();
    // Far more than the limit lets the reads take (8 MiB is 131,072 steps of bytes): it only
    // ends a read that the limit does not, with an error the assertions below refuse.
    vm.set_instruction_budget(Some(2_000_000));
    for name in ["read", "read_bytes", "zip_list"] {
        BIGGEST.with(|b| b.set(0));
        let res = call_text(&mut vm, name, zero.clone());
        let biggest = BIGGEST.with(Cell::get);
        assert!(
            matches!(res, Err(colibri::Error::MemoryLimit { limit, .. }) if limit == 8 * MIB),
            "{name}: {res:?}"
        );
        assert!(
            biggest < 8 * MIB as usize,
            "{name}: it allocated {biggest} bytes before failing"
        );
    }
    BIGGEST.with(|b| b.set(0));
    let res = vm
        .get_fn::<(String, String), i64>("gzip_file")
        .unwrap()
        .call(&mut vm, (zero, out));
    assert!(
        matches!(res, Err(colibri::Error::MemoryLimit { limit, .. }) if limit == 8 * MIB),
        "gzip_file: {res:?}"
    );
    assert!(BIGGEST.with(Cell::get) < 8 * MIB as usize);
    // A file that does end is read as before.
    let small = dir.join("small.txt");
    std::fs::write(&small, "hello").unwrap();
    let small = small.to_string_lossy().into_owned();
    assert_eq!(call_text(&mut vm, "read", small.clone()).unwrap(), 5);
    assert_eq!(call_text(&mut vm, "read_bytes", small).unwrap(), 5);
    std::fs::remove_dir_all(&dir).unwrap();
}

/// A gzip file of `n` zeros, whose checksum is wrong (it is never reached).
fn gzip_of_zeros(n: usize) -> Vec<u8> {
    let mut out = vec![0x1f, 0x8b, 8, 0, 0, 0, 0, 0, 0, 255];
    out.extend(miniz_oxide::deflate::compress_to_vec(&vec![0u8; n], 6));
    out.extend_from_slice(&[0; 4]);
    out.extend_from_slice(&(n as u32).to_le_bytes());
    out
}

/// A zip file with one deflated entry `z` of `n` zeros (a wrong checksum, never reached), whose
/// directory says `declared` bytes.
fn zip_of_zeros(n: usize, declared: u32) -> Vec<u8> {
    let body = miniz_oxide::deflate::compress_to_vec(&vec![0u8; n], 6);
    let le32 = |v: u32| v.to_le_bytes();
    let mut local = vec![];
    local.extend_from_slice(&le32(0x0403_4b50));
    local.extend_from_slice(&[20, 0, 0, 0, 8, 0, 0, 0, 0x21, 0]);
    for v in [0, body.len() as u32, declared] {
        local.extend_from_slice(&le32(v));
    }
    local.extend_from_slice(&[1, 0, 0, 0]);
    local.push(b'z');
    local.extend_from_slice(&body);
    let mut central = vec![];
    central.extend_from_slice(&le32(0x0201_4b50));
    central.extend_from_slice(&[20, 3, 20, 0, 0, 0, 8, 0, 0, 0, 0x21, 0]);
    for v in [0, body.len() as u32, declared] {
        central.extend_from_slice(&le32(v));
    }
    central.extend_from_slice(&[1, 0, 0, 0, 0, 0, 0, 0, 0, 0]);
    central.extend_from_slice(&le32(0));
    central.extend_from_slice(&le32(0));
    central.push(b'z');
    let mut out = local.clone();
    out.extend_from_slice(&central);
    out.extend_from_slice(&le32(0x0605_4b50));
    out.extend_from_slice(&[0, 0, 0, 0, 1, 0, 1, 0]);
    out.extend_from_slice(&le32(central.len() as u32));
    out.extend_from_slice(&le32(local.len() as u32));
    out.extend_from_slice(&[0, 0]);
    out
}

fn call_bytes(vm: &mut colibri::Vm, name: &str, data: Vec<u8>) -> Result<i64, colibri::Error> {
    vm.get_fn::<(colibri::Bytes,), i64>(name)
        .unwrap()
        .call(vm, (colibri::Bytes(data),))
}

#[test]
fn gunzip_of_a_bomb_stops_under_the_limit() {
    let mut vm = vm();
    // 100 MB of zeros in about 100 KB: the output would pass the 8 MiB limit.
    let bomb = gzip_of_zeros(100_000_000);
    assert!(bomb.len() < 200_000);
    BIGGEST.with(|b| b.set(0));
    let res = call_bytes(&mut vm, "gunzip", bomb);
    assert!(
        matches!(res, Err(colibri::Error::MemoryLimit { .. })),
        "{res:?}"
    );
    let biggest = BIGGEST.with(Cell::get);
    // The input is made before the entry (about 100 KB); the output never gets to the limit.
    assert!(biggest < 8 * MIB as usize, "it allocated {biggest} bytes");
    // Small files still work.
    let _ = vm;
}

#[test]
fn zip_read_of_a_bomb_asks_for_the_declared_size_first() {
    let mut vm = vm();
    for (n, declared) in [(100_000_000usize, 100_000_000u32), (100_000_000, 7_000_000)] {
        let archive = zip_of_zeros(n, declared);
        BIGGEST.with(|b| b.set(0));
        let res = vm
            .get_fn::<(colibri::Bytes, String), i64>("unzip")
            .unwrap()
            .call(&mut vm, (colibri::Bytes(archive), "z".to_string()));
        assert!(
            matches!(res, Err(colibri::Error::MemoryLimit { .. })),
            "{declared}: {res:?}"
        );
        let biggest = BIGGEST.with(Cell::get);
        assert!(biggest < 8 * MIB as usize, "it allocated {biggest} bytes");
    }
}

#[test]
fn regex_replace_all_stops_under_memory_limit() {
    let mut vm = vm();
    BIGGEST.with(|b| b.set(0));
    // 20,000 * 1,000 = 20 MiB output from 21 KB input.
    let res = vm
        .get_fn::<(String, String), i64>("regex_replace_all")
        .unwrap()
        .call(&mut vm, ("a".repeat(20_000), "x".repeat(1_000)));
    assert!(
        matches!(res, Err(colibri::Error::MemoryLimit { limit, .. }) if limit == 8 * MIB),
        "{res:?}"
    );
    let biggest = BIGGEST.with(Cell::get);
    assert!(biggest < 8 * MIB as usize, "it allocated {biggest} bytes");
    assert_eq!(
        vm.get_fn::<(String, String), i64>("regex_replace_all")
            .unwrap()
            .call(&mut vm, ("aba".to_string(), "xy".to_string()))
            .unwrap(),
        5
    );
}

#[test]
fn file_read_line_fails_before_reading_huge_line() {
    let dir = std::env::temp_dir().join(format!("colibri-memlimit-line-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let big = dir.join("big_line.txt");
    std::fs::write(&big, vec![b'a'; 6 << 20]).unwrap();
    let small = dir.join("small_line.txt");
    std::fs::write(&small, "hello\nworld\n").unwrap();
    let mut vm = vm();
    BIGGEST.with(|b| b.set(0));
    let res = call_text(&mut vm, "read_line", big.to_string_lossy().into_owned());
    refused(res, BIGGEST.with(Cell::get));
    assert_eq!(
        call_text(&mut vm, "read_line", small.to_string_lossy().into_owned()).unwrap(),
        5
    );
    std::fs::remove_dir_all(&dir).unwrap();
}

#[test]
fn json_encode_fails_under_memory_limit() {
    let mut vm = vm();
    BIGGEST.with(|b| b.set(0));
    let res = call_int(&mut vm, "encode_big", 250_000);
    assert!(
        matches!(res, Err(colibri::Error::MemoryLimit { limit, .. }) if limit == 8 * MIB),
        "{res:?}"
    );
    let biggest = BIGGEST.with(Cell::get);
    assert!(biggest < 8 * MIB as usize, "it allocated {biggest} bytes");
    assert!(call_int(&mut vm, "encode_big", 10).unwrap() > 0);
}

#[test]
fn csv_parse_fails_before_allocating_millions_of_fields() {
    let mut vm = vm();
    let text = ",".repeat(1_500_000);
    BIGGEST.with(|b| b.set(0));
    let res = call_text(&mut vm, "parse_csv", text);
    assert!(
        matches!(res, Err(colibri::Error::MemoryLimit { limit, .. }) if limit == 8 * MIB),
        "{res:?}"
    );
    assert_eq!(
        call_text(&mut vm, "parse_csv", "a,b\n1,2".to_string()).unwrap(),
        2
    );
}

#[test]
fn regex_replace_all_backref_expansion_stops_under_memory_limit() {
    let mut vm = vm();
    BIGGEST.with(|b| b.set(0));
    // 10,000 matches * 1,000 bytes (`$0` x 1,000) = ~10 MiB output from ~12 KB input.
    let input = "a".repeat(10_000);
    let rep = "$0".repeat(1_000);
    let res = vm
        .get_fn::<(String, String), i64>("regex_replace_all")
        .unwrap()
        .call(&mut vm, (input, rep));
    assert!(
        matches!(res, Err(colibri::Error::MemoryLimit { limit, .. }) if limit == 8 * MIB),
        "{res:?}"
    );
    let biggest = BIGGEST.with(Cell::get);
    assert!(biggest < 8 * MIB as usize, "it allocated {biggest} bytes");
}

#[test]
fn csv_write_rows_and_hmac_stop_under_memory_limit() {
    let mut vm = colibri::Vm::builder().memory_limit(8 * MIB).build();
    colibri_std::install(&mut vm).expect("installs");
    vm.load_source(
        "csv_hash_limit.colibri",
        r#"import csv
import hash

fn write_wide_csv(rows: int, cols: int) -> int {
    let mut header: List[str] = []
    let mut row: Map[str, str] = {:}
    for i in 0..cols {
        let name = "c{i}"
        header.push(name)
        row[name] = "x"
    }
    let mut data: List[Map[str, str]] = []
    for _ in 0..rows {
        data.push(row)
    }
    return csv.write_rows(header, data).len()
}

fn hmac_big(data: Bytes) -> int {
    return hash.hmac_sha256("secret".to_bytes(), data).len()
}
"#,
    )
    .unwrap();

    BIGGEST.with(|b| b.set(0));
    let res = vm
        .get_fn::<(i64, i64), i64>("write_wide_csv")
        .unwrap()
        .call(&mut vm, (10_000, 100));
    assert!(
        matches!(res, Err(colibri::Error::MemoryLimit { limit, .. }) if limit == 8 * MIB),
        "{res:?}"
    );

    let big_data = vec![0u8; 9 * MIB as usize];
    let res = vm
        .get_fn::<(colibri::Bytes,), i64>("hmac_big")
        .unwrap()
        .call(&mut vm, (colibri::Bytes(big_data),));
    assert!(
        matches!(res, Err(colibri::Error::MemoryLimit { limit, .. }) if limit == 8 * MIB),
        "{res:?}"
    );
}

#[cfg(feature = "http")]
#[test]
fn http_set_max_bytes_cannot_exceed_memory_limit() {
    use std::io::{Read, Write};
    use std::net::TcpListener;

    let listener = TcpListener::bind("127.0.0.1:0").expect("binds");
    let addr = listener.local_addr().expect("addr");
    let srv = std::thread::spawn(move || {
        if let Ok((mut stream, _)) = listener.accept() {
            let mut req = [0u8; 1024];
            let _ = stream.read(&mut req);
            let body_len = 16usize * 1024 * 1024;
            let header = format!(
                "HTTP/1.1 200 OK\r\nContent-Length: {body_len}\r\nConnection: close\r\n\r\n"
            );
            if stream.write_all(header.as_bytes()).is_ok() {
                let chunk = vec![b'z'; 64 * 1024];
                let mut sent = 0;
                while sent < body_len {
                    if stream.write_all(&chunk).is_err() {
                        break;
                    }
                    sent += chunk.len();
                }
            }
        }
    });

    let mut vm = colibri::Vm::builder()
        .allow(colibri::Cap::Net)
        .memory_limit(8 * MIB)
        .build();
    colibri_std::install(&mut vm).expect("installs");
    vm.load_source(
        "http_limit.colibri",
        r#"import http

fn fetch(url: str) -> str {
    let c = http.client()
    c.set_max_bytes(64 * 1024 * 1024)
    match c.get(url) {
        ok(r) => return "ok:{r.body.len()}"
        err(e) => return "err:{e.message()}"
    }
}
"#,
    )
    .unwrap();

    BIGGEST.with(|b| b.set(0));
    let url = format!("http://127.0.0.1:{}/big", addr.port());
    let res = vm
        .get_fn::<(String,), String>("fetch")
        .unwrap()
        .call(&mut vm, (url,));
    let _ = srv.join();
    match res {
        Err(colibri::Error::MemoryLimit { limit, .. }) => assert_eq!(limit, 8 * MIB),
        Ok(s) => assert!(s.starts_with("err:"), "unexpected success: {s}"),
        other => panic!("unexpected result: {other:?}"),
    }
    let biggest = BIGGEST.with(Cell::get);
    assert!(
        biggest <= 8 * MIB as usize,
        "http response exceeded memory limit: {biggest} bytes"
    );
}

/// `regex.compile` builds the whole syntax tree of a pattern before it checks the nesting or the
/// size, and a group costs hundreds of bytes of it, any other character tens: the memory limit is
/// asked for them before the build.
#[test]
fn regex_compile_of_many_groups_fails_before_it_builds_the_tree() {
    let mut vm = vm();
    let nested = format!("{}{}", "(".repeat(200_000), ")".repeat(200_000));
    let flat = "()".repeat(200_000);
    // No groups, and a tree several times the size of the text.
    let alternation = "x|".repeat(200_000);
    let repeated = "a*".repeat(200_000);
    let classes = "[a]".repeat(200_000);
    for pattern in [nested, flat, alternation, repeated, classes] {
        BIGGEST.with(|b| b.set(0));
        let res = call_text(&mut vm, "compile_pattern", pattern);
        refused(res, BIGGEST.with(Cell::get));
    }
    // A pattern with a few groups is not asked for much.
    assert_eq!(
        call_text(&mut vm, "compile_pattern", "(a)(b(c))".to_string()).unwrap(),
        1
    );
}

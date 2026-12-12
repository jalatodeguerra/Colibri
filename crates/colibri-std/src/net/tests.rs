// The tests implement `Recv`, which is an `unsafe trait`.
#![allow(unsafe_code)]

use std::io::{self, Error, ErrorKind, Read, Write};
use std::mem::MaybeUninit;
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, mpsc};
use std::time::{Duration, Instant};

use socket2::{Domain, Protocol, SockAddr, SockRef, Socket, Type};

use colibri_runtime::{Bytes, Cap, Ctx, Incomplete, TypedError, Vm};

use super::addr::*;
use super::conn::*;
use super::error::*;
use super::listener::*;
use super::poll;
use super::reader::*;
use super::turn::*;
use super::{ConnectSite, lookup, register};

#[test]
fn io_kinds_map_to_net_kinds() {
    let kind = |k| kind_of(&Error::from(k));
    assert_eq!(kind(ErrorKind::ConnectionRefused), Kind::Refused);
    assert_eq!(kind(ErrorKind::TimedOut), Kind::Timeout);
    assert_eq!(kind(ErrorKind::WouldBlock), Kind::Timeout);
    assert_eq!(kind(ErrorKind::ConnectionReset), Kind::Reset);
    assert_eq!(kind(ErrorKind::ConnectionAborted), Kind::Reset);
    assert_eq!(kind(ErrorKind::BrokenPipe), Kind::BrokenPipe);
    assert_eq!(kind(ErrorKind::AddrInUse), Kind::AddrInUse);
    assert_eq!(kind(ErrorKind::AddrNotAvailable), Kind::AddrNotAvailable);
    assert_eq!(kind(ErrorKind::PermissionDenied), Kind::PermissionDenied);
    assert_eq!(kind(ErrorKind::HostUnreachable), Kind::Unreachable);
    assert_eq!(kind(ErrorKind::Other), Kind::Other);
}

/// The Windows codes are tested on every system: the function is plain arithmetic.
#[test]
fn windows_socket_error_codes_map_to_net_kinds() {
    let kind = |code| kind_of_windows_code(code);
    assert_eq!(kind(10058), Some(Kind::BrokenPipe)); // WSAESHUTDOWN
    assert_eq!(kind(10053), Some(Kind::Reset)); // WSAECONNABORTED
    assert_eq!(kind(10054), Some(Kind::Reset)); // WSAECONNRESET
    assert_eq!(kind(10061), Some(Kind::Refused)); // WSAECONNREFUSED
    assert_eq!(kind(10060), Some(Kind::Timeout)); // WSAETIMEDOUT
    assert_eq!(kind(10048), Some(Kind::AddrInUse)); // WSAEADDRINUSE
    assert_eq!(kind(10049), Some(Kind::AddrNotAvailable)); // WSAEADDRNOTAVAIL
    assert_eq!(kind(10051), Some(Kind::Unreachable)); // WSAENETUNREACH
    assert_eq!(kind(10065), Some(Kind::Unreachable)); // WSAEHOSTUNREACH
    assert_eq!(kind(10013), Some(Kind::PermissionDenied)); // WSAEACCES
    assert_eq!(kind(10035), None); // WSAEWOULDBLOCK is `WouldBlock` for `std`
}

/// `WSAEACCES` from a bind is `AddrInUse`, and from anything else it stays `PermissionDenied`.
/// Run on every system: the function takes the raw code.
#[test]
fn a_windows_access_error_from_bind_is_an_address_in_use() {
    assert_eq!(kind_of_windows_bind_code(10013), Some(Kind::AddrInUse));
    assert_eq!(kind_of_windows_code(10013), Some(Kind::PermissionDenied));
    // The other codes are the ones every call has.
    assert_eq!(kind_of_windows_bind_code(10048), Some(Kind::AddrInUse));
    assert_eq!(
        kind_of_windows_bind_code(10049),
        Some(Kind::AddrNotAvailable)
    );
    assert_eq!(kind_of_windows_bind_code(10061), Some(Kind::Refused));
    assert_eq!(kind_of_windows_bind_code(10035), None);
}

#[cfg(unix)]
#[test]
fn unix_errno_values_map_to_net_kinds() {
    let kind = |code| kind_of(&Error::from_raw_os_error(code));
    assert_eq!(kind(libc::ECONNREFUSED), Kind::Refused);
    assert_eq!(kind(libc::ECONNRESET), Kind::Reset);
    assert_eq!(kind(libc::EPIPE), Kind::BrokenPipe);
    assert_eq!(kind(libc::ESHUTDOWN), Kind::BrokenPipe);
    assert_eq!(kind(libc::EADDRINUSE), Kind::AddrInUse);
    assert_eq!(kind(libc::EADDRNOTAVAIL), Kind::AddrNotAvailable);
    assert_eq!(kind(libc::ETIMEDOUT), Kind::Timeout);
    assert_eq!(kind(libc::ENETUNREACH), Kind::Unreachable);
    assert_eq!(kind(libc::EHOSTUNREACH), Kind::Unreachable);
    assert_eq!(kind(libc::EACCES), Kind::PermissionDenied);
    // Running out of descriptors is `Other`, with a message that says so.
    let e = Error::from_raw_os_error(libc::EMFILE);
    assert_eq!(kind_of(&e), Kind::Other);
    assert!(
        fail("connect to", "x:1", &e)
            .message()
            .contains("too many open files")
    );
}

/// The text of a known kind is Colibri's own, whatever the system says.
#[test]
fn known_kinds_have_their_own_text() {
    let text = |k: ErrorKind| {
        fail("connect to", "h:1", &Error::new(k, "OS TEXT"))
            .message()
            .to_string()
    };
    assert_eq!(
        text(ErrorKind::ConnectionRefused),
        "cannot connect to `h:1`: connection refused (nothing is listening there)"
    );
    assert!(text(ErrorKind::AddrInUse).contains("address already in use"));
    // The advice to listen on port 0 is for a listen only.
    let in_use = |action: &str| {
        fail(action, "h:1", &Error::from(ErrorKind::AddrInUse))
            .message()
            .to_string()
    };
    assert!(in_use("listen on").contains("listen on port 0"));
    assert!(
        !in_use("connect to").contains("port 0"),
        "{}",
        in_use("connect to")
    );
    assert!(text(ErrorKind::ConnectionReset).contains("connection reset by the peer"));
    assert!(text(ErrorKind::BrokenPipe).contains("broken pipe"));
    assert!(text(ErrorKind::TimedOut).contains("timed out"));
    for k in [
        ErrorKind::ConnectionRefused,
        ErrorKind::AddrInUse,
        ErrorKind::AddrNotAvailable,
        ErrorKind::ConnectionReset,
        ErrorKind::BrokenPipe,
        ErrorKind::TimedOut,
        ErrorKind::PermissionDenied,
        ErrorKind::HostUnreachable,
    ] {
        assert!(!text(k).contains("OS TEXT"), "{k:?}: {}", text(k));
    }
    // A connect's hint does not tell a script to use `0.0.0.0`; a listen's does.
    let hint = |action: &str| {
        fail(action, "h:1", &Error::from(ErrorKind::AddrNotAvailable))
            .message()
            .to_string()
    };
    assert!(hint("listen on").contains("0.0.0.0"));
    assert!(
        !hint("connect to").contains("0.0.0.0"),
        "{}",
        hint("connect to")
    );
    // Only `Other` shows the system's words.
    assert!(text(ErrorKind::Other).contains("TEXT"));
}

#[test]
fn addresses_are_checked_before_anything_is_resolved() {
    let bad = |s: &str| resolve(s).unwrap_err();
    for s in [
        "",
        "localhost",
        "127.0.0.1",
        ":80",
        "::1:80",
        "[::1:80",
        "a b:80",
        "127.0.0.1:99999",
        "127.0.0.1:x",
        "127.0.0.1:-1",
        "[]:1",
    ] {
        let e = bad(s);
        assert!(
            e.message().contains("is not an address"),
            "{s}: {}",
            e.message()
        );
    }
    assert_eq!(resolve("127.0.0.1:80").unwrap()[0].port(), 80);
    assert!(resolve("[::1]:0").unwrap()[0].is_ipv6());
}

/// A name that cannot exist is a `Dns` failure without a lookup: the resolver is not asked
/// (the check comes before `to_socket_addrs`), so this test needs no network and takes no time.
#[test]
fn a_name_that_cannot_exist_is_not_looked_up() {
    let label = "x".repeat(64);
    let long = format!("{}.com", "a.".repeat(130));
    for host in [format!("{label}.invalid"), format!("{label}."), long] {
        assert!(cannot_be_a_name(&host), "{host}");
        let started = Instant::now();
        let e = resolve(&format!("{host}:80")).unwrap_err();
        assert_eq!(variant(&e), "Dns", "{}", e.message());
        assert!(started.elapsed() < Duration::from_secs(5));
        let name = format!("{host}:80");
        let e = with_cx(move |cx| {
            let site = ConnectSite::new(&name);
            lookup(cx, &site, &name, None, None).unwrap_err()
        });
        assert_eq!(variant(&e), "Dns", "{host}");
    }
    // 63 bytes in a label, 253 in a name, and a trailing dot are the limits, not beyond them.
    assert!(!cannot_be_a_name(&format!("{}.com", "x".repeat(63))));
    assert!(!cannot_be_a_name("localhost"));
    // A Unicode name is not judged by its bytes: 32 `ü` are 64 bytes but one short label.
    assert!(!cannot_be_a_name(&"ü".repeat(32)));
    assert!(!cannot_be_a_name(&format!("{}.de", "ü".repeat(100))));
    // An ASCII one still is.
    assert!(cannot_be_a_name(&"u".repeat(64)));
    assert!(!cannot_be_a_name("example.com."));
    assert!(!cannot_be_a_name("1.2.3"));
    let max = format!("{0}.{0}.{0}.{1}", "a".repeat(63), "b".repeat(61));
    assert_eq!(max.len(), 253);
    assert!(!cannot_be_a_name(&max));
    assert!(cannot_be_a_name(&format!("{max}c")));
}

fn reader(bytes: &[u8], eof: bool) -> Reader {
    Reader {
        data: bytes.to_vec(),
        eof,
        ..Reader::new()
    }
}

fn line_of(r: &mut Reader) -> Result<Option<String>, TypedError> {
    match line_probe(r, "peer", MAX_LINE) {
        Probe::Failed(e) => Err(e),
        Probe::Pending(_) => panic!("not ready"),
        Probe::Ready => take_line(r, "peer", MAX_LINE),
    }
}

/// A line of exactly the limit is fine with `\n` and with `\r\n`; one byte more is too long
/// with either, and while the end of line has not arrived yet.
#[test]
fn a_line_of_exactly_the_limit_is_not_too_long() {
    let line = |n: usize, end: &[u8]| {
        let mut v = vec![b'x'; n];
        v.extend_from_slice(end);
        v
    };
    for end in [&b"\n"[..], b"\r\n"] {
        let mut r = reader(&line(MAX_LINE, end), false);
        assert_eq!(line_of(&mut r).unwrap().unwrap().len(), MAX_LINE);
        let mut r = reader(&line(MAX_LINE + 1, end), false);
        assert!(line_of(&mut r).is_err());
    }
    // The `\n` has not come: the `\r` after a full line may be its end of line.
    let mut r = reader(&line(MAX_LINE, b"\r"), false);
    assert!(matches!(
        line_probe(&mut r, "p", MAX_LINE),
        Probe::Pending(_)
    ));
    let mut r = reader(&line(MAX_LINE, b"y"), false);
    assert!(matches!(
        line_probe(&mut r, "p", MAX_LINE),
        Probe::Failed(_)
    ));
    let mut r = reader(&line(MAX_LINE + 1, b""), false);
    assert!(matches!(
        line_probe(&mut r, "p", MAX_LINE),
        Probe::Failed(_)
    ));
    // A last line without an end of line.
    let mut r = reader(&line(MAX_LINE, b""), true);
    assert_eq!(line_of(&mut r).unwrap().unwrap().len(), MAX_LINE);
    let mut r = reader(&line(MAX_LINE + 1, b""), true);
    assert!(line_of(&mut r).is_err());
}

// ---- `read_until` and the line limit ----

/// What a `read_until` look gives on `r`: the bytes before the delimiter (`Some`, or `None`
/// at the end), or the name of the error, or "pending".
fn until(r: &mut Reader, delim: &[u8], max: usize) -> Result<Option<Vec<u8>>, String> {
    match delim_probe(r, delim, max, "peer") {
        Probe::Failed(e) => Err(variant(&e)),
        Probe::Pending(_) => Err("pending".to_string()),
        Probe::Ready => Ok(take_until(r, delim, max, "peer").unwrap().map(|b| b.0)),
    }
}

/// A delimiter of one or more bytes is found wherever the stream is cut into arrivals: the
/// pieces come one, two, three bytes at a time and whole, and the bytes after a delimiter are
/// the start of the next call. The cases have delimiters that begin inside themselves and
/// inside the data (`aab` in `xaaab`), a `\r` before `\r\n`, and a `\n` inside the data.
#[test]
fn a_delimiter_is_found_however_the_stream_is_cut_into_reads() {
    // The delimiter, the stream, and the pieces that calls one after the other give.
    type Case = (&'static [u8], &'static [u8], &'static [&'static [u8]]);
    let cases: [Case; 8] = [
        (b"\r\n", b"a\nb\r\n\r\nc", &[b"a\nb", b""]),
        (b"\r\n", b"a\r\r\nbb\r\n", &[b"a\r", b"bb"]),
        (b"\n", b"ab\ncd\n", &[b"ab", b"cd"]),
        (b"--==", b"x-y--=-=--==z--==", &[b"x-y--=-=", b"z"]),
        (b"aab", b"xaaabaab", &[b"xa", b""]),
        (b"ab", b"aab", &[b"a"]),
        (b"\x00", b"\x00\x00a\x00", &[b"", b"", b"a"]),
        (b"abcabd", b"abcabcabdz", &[b"abc"]),
    ];
    for (delim, stream, expected) in cases {
        for piece in [1, 2, 3, stream.len()] {
            let mut r = reader(b"", false);
            let mut got = Vec::new();
            for chunk in stream.chunks(piece) {
                r.data.extend_from_slice(chunk);
                // Every call that can end does, before the next bytes arrive.
                while got.len() < expected.len() {
                    match until(&mut r, delim, 100) {
                        Ok(Some(v)) => got.push(v),
                        Err(e) if e == "pending" => break,
                        other => panic!("{delim:?} {stream:?} {piece}: {other:?}"),
                    }
                }
            }
            let expected: Vec<Vec<u8>> = expected.iter().map(|e| e.to_vec()).collect();
            assert_eq!(got, expected, "{delim:?} in {stream:?}, {piece} at a time");
        }
    }
}

/// A look scans the bytes that came since the last one, backing up by the length of the
/// delimiter less one: the part already searched is not searched again, so a stream that
/// arrives a byte at a time costs a linear amount and not a quadratic one. What the last look
/// covered is `delim_clear` (the number of bytes after the first unread one that hold no
/// start of the delimiter), and the next look begins there.
#[test]
fn a_look_for_a_delimiter_covers_only_the_new_bytes() {
    for delim in [&b"\n"[..], b"\r\n", b"abcd"] {
        let mut r = reader(b"", false);
        for n in 1..=3000usize {
            r.data.push(b'x');
            assert!(until(&mut r, delim, 1 << 20).is_err());
            assert_eq!(
                r.delim_clear,
                n.saturating_sub(delim.len() - 1),
                "{delim:?} after {n} bytes: the next look would start earlier"
            );
        }
        // Taking bytes starts the count again (the positions are relative to the first unread
        // byte), and so does another delimiter (the bytes were searched for the first).
        r.take(10);
        assert_eq!(r.delim_clear, 0);
        r.data.push(b'x');
        assert!(until(&mut r, delim, 1 << 20).is_err());
        assert!(r.delim_clear > 0);
        r.delim_clear = 5;
        let _ = until(&mut r, b"zz", 1 << 20);
        assert_eq!(r.delim, b"zz");
        assert_eq!(r.delim_clear, r.available().len() - 1);
    }
}

/// What one look for a delimiter covered says nothing to a look for another delimiter, nor to
/// a `read_line` (its `scanned` is for `\n` alone): a `read_until` that is cancelled and
/// followed by a `read_until` of another delimiter, or by a `read_line`, or the other way
/// round, finds what is there.
#[test]
fn what_one_look_covered_says_nothing_to_another_kind_of_call() {
    let mut r = reader(b"aaaaaab", false);
    assert!(until(&mut r, b"zz", 100).is_err());
    // `ab` starts at 5: a look that took the cleared bytes of the search for `zz` (6 of them)
    // as its own would start after it.
    assert_eq!(until(&mut r, b"ab", 100), Ok(Some(b"aaaaa".to_vec())));
    let mut r = reader(b"abc\r", false);
    assert!(matches!(
        line_probe(&mut r, "p", MAX_LINE),
        Probe::Pending(_)
    ));
    assert_eq!(r.scanned, 4);
    assert_eq!(until(&mut r, b"c", 100), Ok(Some(b"ab".to_vec())));
    let mut r = reader(b"abc\r\nd", false);
    assert!(until(&mut r, b"zz", 100).is_err());
    assert_eq!(line_of(&mut r).unwrap(), Some("abc".to_string()));
}

/// `max` counts the bytes before the delimiter. With a delimiter of one byte the call fails
/// when the byte after `max` bytes is not the delimiter (`max + 1` bytes and no delimiter),
/// not at `max`; a delimiter of two bytes whose first byte is the byte after `max` waits for
/// its second (the delimiter straddles the limit and the content is `max` bytes).
#[test]
fn read_until_fails_at_one_byte_more_than_max_and_not_at_max() {
    const MAX: usize = 16;
    let x = |n: usize, tail: &[u8]| {
        let mut v = vec![b'x'; n];
        v.extend_from_slice(tail);
        v
    };
    let look = |data: &[u8], delim: &[u8], eof: bool| {
        let mut r = reader(data, eof);
        let got = until(&mut r, delim, MAX);
        let kept = r.available().len();
        (got, kept)
    };
    let content = Ok(Some(vec![b'x'; MAX]));
    let pending = Err("pending".to_string());
    let long = Err("LineTooLong".to_string());
    for delim in [&b"\n"[..], b"\r\n", b"--"] {
        // The delimiter right after `max` bytes: fine. (`max - 1` too.)
        assert_eq!(look(&x(MAX, delim), delim, false).0, content, "{delim:?}");
        assert_eq!(
            look(&x(MAX - 1, delim), delim, false).0,
            Ok(Some(vec![b'x'; MAX - 1]))
        );
        // `max` bytes and nothing more yet: it may still come.
        assert_eq!(look(&x(MAX, b""), delim, false).0, pending, "{delim:?}");
        // One byte more, and it is not the delimiter (nor the start of one): too long, and the
        // bytes stay.
        assert_eq!(
            look(&x(MAX + 1, b""), delim, false),
            (long.clone(), MAX + 1)
        );
        // The delimiter after `max + 1` bytes starts too late.
        assert_eq!(look(&x(MAX + 1, delim), delim, false).0, long, "{delim:?}");
    }
    // A delimiter that straddles the limit: its first byte is the byte after `max` bytes. It
    // waits for the rest, completes, and the content is `max` bytes.
    assert_eq!(look(&x(MAX, b"\r"), b"\r\n", false).0, pending);
    assert_eq!(look(&x(MAX, b"\r\n"), b"\r\n", false).0, content);
    assert_eq!(look(&x(MAX, b"-"), b"--", false).0, pending);
    // ... and fails when what follows is not the rest of it.
    assert_eq!(
        look(&x(MAX, b"\rx"), b"\r\n", false),
        (long.clone(), MAX + 2)
    );
    assert_eq!(look(&x(MAX, b"-x"), b"--", false).0, long);
    // A delimiter of three bytes, cut after one and after two.
    assert_eq!(look(&x(MAX, b"ab"), b"abc", false).0, pending);
    assert_eq!(look(&x(MAX - 1, b"xab"), b"abc", false).0, pending);
    assert_eq!(look(&x(MAX, b"abx"), b"abc", false).0, long);
    // A start that is not at the end of the bytes (`xab` ... a start at `max`) and one past it.
    assert_eq!(look(&x(MAX, b"abc"), b"abc", false).0, content);
    assert_eq!(look(&x(MAX + 1, b"abc"), b"abc", false).0, long);
    // Nothing before the delimiter, and a `max` of 0.
    let mut r = reader(b"\r\n", false);
    assert_eq!(until(&mut r, b"\r\n", 0), Ok(Some(vec![])));
    let mut r = reader(b"x", false);
    assert_eq!(until(&mut r, b"\r\n", 0).unwrap_err(), "LineTooLong");
    let mut r = reader(b"\r", false);
    assert_eq!(until(&mut r, b"\r\n", 0).unwrap_err(), "pending");
    // The bytes that arrive later are looked at again from the start of the unread part:
    // too long when a later arrival shows it.
    let mut r = reader(&x(MAX, b"\r"), false);
    assert_eq!(until(&mut r, b"\r\n", MAX).unwrap_err(), "pending");
    r.data.push(b'y');
    assert_eq!(until(&mut r, b"\r\n", MAX).unwrap_err(), "LineTooLong");
    assert_eq!(r.available().len(), MAX + 2);
}

/// At the end of the stream: nothing pending is `None`; bytes pending are `UnexpectedEnd` (and
/// stay, for `read`), unless there are more than `max` of them, which is `LineTooLong` as it
/// is before the end.
#[test]
fn read_until_at_the_end_of_the_stream() {
    let mut r = reader(b"", true);
    assert_eq!(until(&mut r, b"\r\n", 16), Ok(None));
    let mut r = reader(b"abc\r", true);
    assert_eq!(until(&mut r, b"\r\n", 16).unwrap_err(), "UnexpectedEnd");
    assert_eq!(r.available(), b"abc\r");
    // Again: the same, the bytes are still there.
    assert_eq!(until(&mut r, b"\r\n", 16).unwrap_err(), "UnexpectedEnd");
    // Exactly `max` bytes pending: not too long. One more: too long.
    let mut r = reader(&[b'x'; 16], true);
    assert_eq!(until(&mut r, b"\r\n", 16).unwrap_err(), "UnexpectedEnd");
    let mut r = reader(&[b'x'; 17], true);
    assert_eq!(until(&mut r, b"\r\n", 16).unwrap_err(), "LineTooLong");
    assert_eq!(r.available().len(), 17);
    // A delimiter that was there comes before the end.
    let mut r = reader(b"ab\r\ncd", true);
    assert_eq!(until(&mut r, b"\r\n", 16), Ok(Some(b"ab".to_vec())));
    assert_eq!(until(&mut r, b"\r\n", 16).unwrap_err(), "UnexpectedEnd");
    assert_eq!(r.available(), b"cd");
}

/// The limit of `read_line` is a parameter of the look: a line of `limit` bytes is fine with
/// either end of line, one more byte is too long, and a limit that is changed between two
/// looks of one read counts at the second look.
#[test]
fn the_line_limit_is_the_one_given_at_each_look() {
    let line = |n: usize, end: &[u8]| {
        let mut v = vec![b'x'; n];
        v.extend_from_slice(end);
        v
    };
    for end in [&b"\n"[..], b"\r\n"] {
        let mut r = reader(&line(16, end), false);
        assert_eq!(
            take_line(&mut r, "p", 16).unwrap().unwrap().len(),
            16,
            "{end:?}"
        );
        let mut r = reader(&line(17, end), false);
        assert!(matches!(line_probe(&mut r, "p", 16), Probe::Failed(_)));
        assert_eq!(r.available().len(), 17 + end.len());
    }
    let mut r = reader(&line(16, b""), false);
    assert!(matches!(line_probe(&mut r, "p", 16), Probe::Pending(_)));
    assert!(matches!(line_probe(&mut r, "p", 15), Probe::Failed(_)));
    let mut r = reader(&line(16, b""), false);
    assert!(matches!(line_probe(&mut r, "p", 16), Probe::Pending(_)));
    r.data.extend_from_slice(&line(30, b"\n"));
    assert!(matches!(line_probe(&mut r, "p", 100), Probe::Ready));
    assert!(matches!(line_probe(&mut r, "p", 16), Probe::Failed(_)));
}

/// `read_line` of a line that is not text takes the line off the stream, and the line after
/// it is still there.
#[test]
fn a_line_that_is_not_text_is_taken_off_the_stream() {
    let mut r = reader(b"\xff\xfe\nok\n", false);
    let e = take_line(&mut r, "peer", MAX_LINE).unwrap_err();
    assert_eq!(variant(&e), "InvalidData");
    assert!(
        e.message().contains("taken off the stream"),
        "{}",
        e.message()
    );
    assert_eq!(
        take_line(&mut r, "peer", MAX_LINE).unwrap().as_deref(),
        Some("ok")
    );
}

/// A connect whose deadline has passed ends at once with the right reason and does not touch
/// the network at all (the address is a loopback one with a listener that must see nothing).
/// Runs on every system: this is what covers bounding a connect where a connect cannot be
/// kept pending on loopback. (A connect whose coroutine is cancelled never runs again: the
/// cancel is seen where the call suspends, see `a_cancelled_connect_leaves_no_socket`.)
#[test]
fn a_connect_that_is_late_stops_before_it_connects() {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    listener.set_nonblocking(true).unwrap();
    let addr = listener.local_addr().unwrap();

    let started = Instant::now();
    let past = Instant::now();
    let r = start_connect(addr, Some(past));
    assert!(matches!(r, Err(Attempt::TimedOut)));
    assert!(started.elapsed() < Duration::from_secs(5));

    // Nobody connected.
    let e = listener.accept().expect_err("no connection was made");
    assert_eq!(e.kind(), ErrorKind::WouldBlock);

    // And with time left, the same call does connect.
    let r = start_connect(addr, Some(Instant::now() + Duration::from_secs(60)));
    assert!(r.is_ok());
    // The connect returns when the client's side of the handshake is done. The listener
    // has the connection at once on some systems and a moment later on others, so the
    // accept (which does not block here) is asked again until it has it.
    let began = Instant::now();
    loop {
        match listener.accept() {
            Ok(_) => break,
            Err(e) if e.kind() == ErrorKind::WouldBlock => {
                assert!(
                    began.elapsed() < Duration::from_secs(30),
                    "the connection never reached the listener"
                );
                std::thread::sleep(Duration::from_millis(1));
            }
            Err(e) => panic!("accept: {e}"),
        }
    }
}

/// A listener whose accept queue is full (smallest backlog; nobody accepts) and the
/// connections that filled it, so that a connect to it stays under way: the SYN is dropped
/// and retried. Linux and macOS; Windows answers an overflowing backlog with a reset.
#[cfg(any(target_os = "linux", target_os = "macos"))]
fn full_listener() -> (Socket, SocketAddr, Vec<TcpStream>) {
    let sock = Socket::new(Domain::IPV4, Type::STREAM, Some(Protocol::TCP)).unwrap();
    sock.bind(&SockAddr::from(
        "127.0.0.1:0".parse::<SocketAddr>().unwrap(),
    ))
    .unwrap();
    sock.listen(1).unwrap();
    let addr = sock.local_addr().unwrap().as_socket().unwrap();
    let mut clients = Vec::new();
    loop {
        match TcpStream::connect_timeout(&addr, Duration::from_millis(300)) {
            Ok(c) => clients.push(c),
            Err(e) => {
                assert_eq!(e.kind(), ErrorKind::TimedOut, "the queue did not fill up");
                break;
            }
        }
        assert!(clients.len() < 400, "the accept queue does not fill up");
    }
    (sock, addr, clients)
}

/// What a connect can be left under way against, and what keeps it so. Linux and macOS: a
/// listener whose accept queue is full (the SYN is dropped and retried). Windows answers an
/// overflowing backlog with a reset, but keeps a connect that is refused pending for about
/// two seconds, so there it is a port that nothing is bound to (bound and let go of).
#[cfg(windows)]
fn pending_target() -> (SocketAddr, ()) {
    let l = TcpListener::bind("127.0.0.1:0").unwrap();
    (l.local_addr().unwrap(), ())
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
fn pending_target() -> (SocketAddr, (Socket, Vec<TcpStream>)) {
    let (listener, addr, clients) = full_listener();
    (addr, (listener, clients))
}

/// A connect that is cancelled while it waits for the connection leaves nothing behind: the
/// poller's entry is gone, and nothing holds the socket once the call has been left, so no
/// connect goes on in the background. The hook cancels the wait where it was just armed (the
/// connection cannot finish yet). Where the call is cancelled for real, the coroutine
/// unwinds and drops the same things. On Windows the connect is one to a port that nothing
/// is bound to, which that system keeps pending for about two seconds: if it is refused at
/// once instead, the test says that its precondition did not hold.
#[test]
fn a_cancelled_connect_leaves_no_socket() {
    let (addr, _keep) = pending_target();
    let (error, weak_dead, counts, hook_ran) = with_cx(move |cx| {
        let site = ConnectSite::new("test");
        let sock = match start_connect(addr, None) {
            Ok(Started::Pending(sock)) => sock,
            Ok(Started::Connected(_)) => {
                panic!("precondition: the connect finished at once, it was not left under way")
            }
            Err(Attempt::Io(e)) => {
                panic!("precondition: the connect was refused at once, not left under way: {e}")
            }
            Err(_) => panic!("precondition: the connect did not start"),
        };
        let sock = Arc::new(sock);
        let weak = Arc::downgrade(&sock);
        let ran = Arc::new(AtomicBool::new(false));
        let flag = Arc::clone(&ran);
        arm_probe::set_hook(move |cell| {
            flag.store(true, Ordering::SeqCst);
            cell.fire(poll::Why::Cancelled);
        });
        let error = match finish_connect(cx, &site, sock, None) {
            Err(Attempt::Failed(e)) => e.message().to_string(),
            Err(Attempt::Io(e)) => {
                panic!("precondition: the connect ended with an error before the wait began: {e}")
            }
            Err(Attempt::TimedOut) => panic!("another end"),
            Ok(_) => panic!("connected"),
        };
        let poller = cx
            .state_mut::<poll::NetState>()
            .unwrap()
            .poller()
            .expect("the poller started");
        (
            error,
            weak.strong_count() == 0,
            poller.counts(),
            ran.load(Ordering::SeqCst),
        )
    });
    assert!(hook_ran, "the wait was never armed: nothing was cancelled");
    assert!(error.contains("cancelled"), "{error}");
    assert!(weak_dead, "the socket was still held");
    assert_eq!(counts, (0, 0));
}

/// A connect that is cancelled while its name is being looked up ends at once, leaves nothing
/// armed (the timer of its deadline is gone from the poller), and the late answer of the
/// helper thread is dropped harmlessly: the helper finishes, resolves a cell that is
/// resolved already, and nothing is connected to. The hook cancels where the lookup was
/// armed, and the name is held (no resolver, no network) until after the cancel; then the
/// test lets the helper go and waits for it to report that it is done, with a ceiling.
#[test]
fn a_connect_cancelled_during_its_lookup_ends_and_the_late_answer_is_dropped() {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    listener.set_nonblocking(true).unwrap();
    let name = "held.lookup.test";
    let (go, gate) = std::sync::mpsc::channel::<()>();
    let (done, finished) = std::sync::mpsc::channel::<()>();
    lookup_probe::hold(name, gate, listener.local_addr().unwrap(), done);
    let (error, counts, hook_ran) = with_cx(move |cx| {
        let ran = std::rc::Rc::new(std::cell::Cell::new(false));
        let flag = std::rc::Rc::clone(&ran);
        arm_probe::set_hook(move |cell| {
            flag.set(true);
            cell.fire(poll::Why::Cancelled);
        });
        let error = match connect(cx, format!("{name}:{port}"), Some(Duration::from_secs(60))) {
            Err(e) => e.message().to_string(),
            Ok(_) => panic!("connected"),
        };
        let poller = cx
            .state_mut::<poll::NetState>()
            .unwrap()
            .poller()
            .expect("the poller started");
        (error, poller.counts(), ran.get())
    });
    assert!(hook_ran, "the lookup was never armed");
    assert!(error.contains("cancelled"), "{error}");
    assert_eq!(counts, (0, 0), "something is left armed");
    // The helper has not answered yet (it is held): let it, and wait until it has finished.
    assert!(finished.try_recv().is_err(), "the helper was not held");
    go.send(()).unwrap();
    finished
        .recv_timeout(Duration::from_secs(30))
        .expect("the helper thread did not finish its late answer");
    // Nothing connected to the listener.
    assert!(listener.accept().is_err(), "a connection was made");
}

/// A wake proves nothing by itself: a connect that is under way (Linux and macOS: the queue of
/// the listener is full; Windows: a port that nothing is bound to, which that system keeps
/// pending for about two seconds) is not concluded on the one-second recheck, which is a timer
/// and no event, nor on a "ready" wake that finds it neither failed nor connected (forced by
/// the hook): the wait is armed again. Each of the two wakes is followed by a second arm, where
/// the hook cancels. After the forced "ready" the second arm comes no sooner than
/// `CONNECT_PAUSE`, measured between the two arms: a lower bound that a timer cannot break, so
/// the test cannot fail for being slow, only for a missing pause. A connect that ends before
/// the second arm fails the precondition, and the test says so.
#[test]
fn a_wake_that_finds_the_connect_neither_failed_nor_done_arms_again() {
    for forced_ready in [false, true] {
        let (addr, _keep) = pending_target();
        let (arms, error, gap) = with_cx(move |cx| {
            let site = ConnectSite::new("test");
            let sock = match start_connect(addr, None) {
                Ok(Started::Pending(sock)) => sock,
                Ok(Started::Connected(_)) => {
                    panic!("precondition: the connect finished at once, it was not left under way")
                }
                Err(Attempt::Io(e)) => {
                    panic!("precondition: the connect was refused at once, not left under way: {e}")
                }
                Err(_) => panic!("precondition: the connect did not start"),
            };
            let arms = std::rc::Rc::new(std::cell::Cell::new(0));
            let first = std::rc::Rc::new(std::cell::Cell::new(None::<Instant>));
            let second = std::rc::Rc::new(std::cell::Cell::new(None::<Instant>));
            let (counted, t1, t2) = (
                std::rc::Rc::clone(&arms),
                std::rc::Rc::clone(&first),
                std::rc::Rc::clone(&second),
            );
            arm_probe::set_hook_for_every_arm(move |cell| {
                counted.set(counted.get() + 1);
                if counted.get() == 1 {
                    t1.set(Some(Instant::now()));
                    // The first wake: a "ready" (forced), or none (the recheck comes).
                    if forced_ready {
                        cell.fire(poll::Why::Ready);
                    }
                } else {
                    if counted.get() == 2 {
                        t2.set(Some(Instant::now()));
                    }
                    cell.fire(poll::Why::Cancelled);
                }
            });
            let error = match finish_connect(cx, &site, Arc::new(sock), None) {
                Err(Attempt::Failed(e)) => e.message().to_string(),
                Err(Attempt::Io(e)) => panic!(
                    "precondition: the connect ended before the second arm (forced_ready \
                     {forced_ready}): {e}"
                ),
                Err(Attempt::TimedOut) => panic!("another end"),
                Ok(_) => panic!("concluded that the connect was done"),
            };
            let gap = match (first.get(), second.get()) {
                (Some(a), Some(b)) => b.duration_since(a),
                _ => Duration::ZERO,
            };
            (arms.get(), error, gap)
        });
        assert_eq!(arms, 2, "forced_ready {forced_ready}");
        assert!(error.contains("cancelled"), "{error}");
        if forced_ready {
            assert!(
                gap >= CONNECT_PAUSE,
                "the second arm came {gap:?} after the first, before the pause of \
                 {CONNECT_PAUSE:?} was over"
            );
        }
    }
}

/// A connect that was under way (the queue of the listener was full, so its SYN was dropped)
/// finishes through the wait when the queue is emptied: the system sends the SYN again, the
/// socket becomes writable (or the one-second look at `SO_ERROR` finds it connected) and the
/// call returns the connected stream, which the listener accepts. The test waits for that
/// event, not for a time.
#[cfg(any(target_os = "linux", target_os = "macos"))]
#[test]
fn a_connect_that_was_under_way_finishes_when_the_queue_drains() {
    let (listener, addr, clients) = full_listener();
    let stream = with_cx(move |cx| {
        let site = ConnectSite::new("test");
        let Ok(Started::Pending(sock)) = start_connect(addr, None) else {
            panic!("the connect to a full queue was not left under way");
        };
        // Emptied after the wait has begun: on this thread, from the hook that runs where
        // the wait was armed.
        let listener = Arc::new(listener);
        let draining = Arc::clone(&listener);
        arm_probe::set_hook(move |_| {
            draining.set_nonblocking(true).unwrap();
            while draining.accept().is_ok() {}
            drop(clients);
        });
        let stream = finish_connect(cx, &site, Arc::new(sock), None)
            .unwrap_or_else(|_| panic!("the connect did not finish"));
        (stream, listener)
    });
    assert!(stream.0.peer_addr().is_ok());
}

/// A connect that is waited for ends when the connection is made, and the stream it gives is
/// the connected one (the listener sees it).
#[test]
fn a_pending_connect_is_finished_by_the_wait() {
    let l = bind("127.0.0.1:0".parse().unwrap()).unwrap();
    l.set_nonblocking(false).unwrap();
    let addr = l.local_addr().unwrap();
    let stream = with_cx(move |cx| {
        let site = ConnectSite::new("test");
        match start_connect(addr, Some(Instant::now() + Duration::from_secs(60))) {
            Ok(Started::Connected(s)) => s,
            Ok(Started::Pending(sock)) => finish_connect(cx, &site, Arc::new(sock), None)
                .unwrap_or_else(|_| panic!("a connect that waits")),
            Err(_) => panic!("the connect failed"),
        }
    });
    let (accepted, _) = l.accept().unwrap();
    assert_eq!(accepted.peer_addr().unwrap(), stream.local_addr().unwrap());
}

/// Each address left to try gets its share of the time left, the last one all of it.
#[test]
fn each_address_gets_a_fair_share_of_the_time_left() {
    let now = Instant::now();
    let deadline = now + Duration::from_secs(12);
    let share = |remaining| attempt_deadline(now, Some(deadline), remaining).unwrap() - now;
    assert_eq!(share(1), Duration::from_secs(12));
    assert_eq!(share(2), Duration::from_secs(6));
    assert_eq!(share(3), Duration::from_secs(4));
    // After the first of three took its 4 seconds, 8 are left for two: 4 each.
    let later = now + Duration::from_secs(4);
    assert_eq!(
        attempt_deadline(later, Some(deadline), 2).unwrap() - later,
        Duration::from_secs(4)
    );
    // No deadline, no share; a deadline that has passed leaves nothing, and no count of
    // zero divides by zero.
    assert!(attempt_deadline(now, None, 3).is_none());
    let past = attempt_deadline(deadline + Duration::from_secs(1), Some(deadline), 2);
    assert_eq!(past, Some(deadline + Duration::from_secs(1)));
    assert_eq!(share(0), Duration::from_secs(12));
}

/// `0.0.0.0:P` and `[::]:P` are connected to as the loopback address of their family.
#[test]
fn an_unspecified_address_is_connected_to_as_loopback() {
    let l = |s: &str| loopback_for(s.parse().unwrap()).to_string();
    assert_eq!(l("0.0.0.0:80"), "127.0.0.1:80");
    assert_eq!(l("[::]:80"), "[::1]:80");
    assert_eq!(l("10.1.2.3:80"), "10.1.2.3:80");
    assert_eq!(l("[::1]:80"), "[::1]:80");
    assert_eq!(l("127.0.0.1:0"), "127.0.0.1:0");
}

/// The writes of every system say "broken pipe" for a peer that is gone; reads keep "reset".
#[test]
fn a_write_to_a_peer_that_is_gone_is_a_broken_pipe_everywhere() {
    for k in [
        ErrorKind::ConnectionReset,
        ErrorKind::ConnectionAborted,
        ErrorKind::NotConnected,
        ErrorKind::BrokenPipe,
    ] {
        assert_eq!(write_kind(&Error::from(k)), Kind::BrokenPipe, "{k:?}");
    }
    assert_eq!(
        kind_of(&Error::from(ErrorKind::ConnectionReset)),
        Kind::Reset
    );
    assert_eq!(write_kind(&Error::from(ErrorKind::TimedOut)), Kind::Timeout);
    let (kind, message) = write_failure(
        "write to",
        "h:1",
        &Error::new(ErrorKind::ConnectionReset, "OS"),
    );
    assert_eq!(kind, Kind::BrokenPipe);
    assert!(
        message.contains("broken pipe") && !message.contains("OS"),
        "{message}"
    );
    // The Windows codes, tested on every system: the mapping of the codes is plain data.
    for code in [10054, 10053, 10058] {
        let kind = kind_of_windows_code(code).map(|k| match k {
            Kind::Reset => Kind::BrokenPipe,
            k => k,
        });
        assert_eq!(kind, Some(Kind::BrokenPipe), "{code}");
    }
}

/// The variant of a `net.Error`, by name.
fn variant(e: &TypedError) -> String {
    let text = format!("{e:?}");
    let rest = text.split("variant: \"").nth(1).expect("a variant");
    rest.split('"').next().unwrap().to_string()
}

/// A ticket that parks a cell: the turn comes, a close, a cancel and a deadline each
/// end the wait, with their own reason, at once and with no sleep in the test; and a cell
/// that ended another way leaves the queue, so it neither fires later nor holds up the
/// tickets behind it.
#[test]
fn a_parked_ticket_wakes_on_its_turn_close_cancel_and_deadline() {
    use poll::{Cell, Why};
    use std::sync::mpsc::{self, Receiver};
    let ceiling = Duration::from_secs(30);
    let cell = || -> (Arc<Cell>, Receiver<Why>) {
        let (tx, rx) = mpsc::channel();
        (
            Cell::new(move |why| {
                let _ = tx.send(why);
            }),
            rx,
        )
    };
    let parked = |turns: &Turns| turns.lock().parked.len();

    // Its turn: parks while the ticket ahead is held, and is told when that one is dropped.
    let turns = Turns::new();
    let first = turns.ticket();
    let second = turns.ticket();
    let (c, rx) = cell();
    second.park(&c);
    assert_eq!(parked(&turns), 1);
    assert!(rx.try_recv().is_err());
    drop(first);
    assert_eq!(rx.recv_timeout(ceiling).unwrap(), Why::Turn);
    assert_eq!(parked(&turns), 0);
    // A ticket that has its turn already is told at once.
    let (c, rx) = cell();
    second.park(&c);
    assert_eq!(rx.recv_timeout(ceiling).unwrap(), Why::Turn);
    drop(second);

    // Closed: `wake` resolves every parked cell.
    let turns = Turns::new();
    let _first = turns.ticket();
    let (second, third) = (turns.ticket(), turns.ticket());
    let ((c2, rx2), (c3, rx3)) = (cell(), cell());
    second.park(&c2);
    third.park(&c3);
    turns.wake();
    assert_eq!(rx2.recv_timeout(ceiling).unwrap(), Why::Closed);
    assert_eq!(rx3.recv_timeout(ceiling).unwrap(), Why::Closed);
    assert_eq!(parked(&turns), 0);

    // Cancelled: the cell leaves the queue; the ticket (dropped by the unwinding caller) is
    // skipped, and the one behind it gets the turn when the first is dropped.
    let turns = Turns::new();
    let first = turns.ticket();
    let (second, third) = (turns.ticket(), turns.ticket());
    let ((c2, rx2), (c3, rx3)) = (cell(), cell());
    second.park(&c2);
    third.park(&c3);
    assert!(c2.fire(Why::Cancelled));
    assert_eq!(rx2.recv_timeout(ceiling).unwrap(), Why::Cancelled);
    assert_eq!(parked(&turns), 1);
    drop(second);
    drop(first);
    assert_eq!(rx3.recv_timeout(ceiling).unwrap(), Why::Turn);
    assert_eq!(parked(&turns), 0);
    assert!(rx2.try_recv().is_err(), "the cancelled cell fired again");

    // Its deadline: the poller's timer resolves the cell, which leaves the queue.
    let poller = poll::Poller::start().unwrap();
    let turns = Turns::new();
    let _first = turns.ticket();
    let second = turns.ticket();
    let (c, rx) = cell();
    let deadline = Instant::now() + Duration::from_millis(50);
    second.park(&c);
    poller.timer(deadline, &c).unwrap();
    assert_eq!(rx.recv_timeout(ceiling).unwrap(), Why::TimedOut);
    assert!(Instant::now() >= deadline);
    assert_eq!(parked(&turns), 0);
    assert_eq!(poller.counts(), (0, 0));

    // The turn arrives first: the deadline's timer is taken out of the poller.
    let turns = Turns::new();
    let first = turns.ticket();
    let second = turns.ticket();
    let (c, rx) = cell();
    second.park(&c);
    poller
        .timer(Instant::now() + Duration::from_secs(3600), &c)
        .unwrap();
    assert_eq!(poller.counts(), (0, 1));
    drop(first);
    assert_eq!(rx.recv_timeout(ceiling).unwrap(), Why::Turn);
    assert_eq!(poller.counts(), (0, 0));
    drop(second);

    // A parked ticket that is dropped never gets its turn, and does not hold up the next.
    let turns = Turns::new();
    let first = turns.ticket();
    let (second, third) = (turns.ticket(), turns.ticket());
    let ((c2, rx2), (c3, rx3)) = (cell(), cell());
    second.park(&c2);
    third.park(&c3);
    drop(second);
    drop(first);
    assert_eq!(rx3.recv_timeout(ceiling).unwrap(), Why::Turn);
    assert!(rx2.try_recv().is_err());
    // Nothing of the dropped ticket is left in the queue.
    assert_eq!(parked(&turns), 0);
    drop(c2);
}

/// A callback that panics does not keep the other parked cells from being resolved when a
/// close wakes them, and does not abort the process when the ticket that hands on the turn is
/// dropped by an unwinding thread.
#[test]
fn a_panicking_callback_of_a_parked_cell_is_contained() {
    use poll::{Cell, Why};
    use std::panic::{AssertUnwindSafe, catch_unwind};
    use std::sync::mpsc;
    let ceiling = Duration::from_secs(30);
    let panicking = || Cell::new(|_| panic!("the callback panics"));
    let quiet = || {
        let (tx, rx) = mpsc::channel();
        (
            Cell::new(move |why| {
                let _ = tx.send(why);
            }),
            rx,
        )
    };

    // A close: the first cell panics, the other two are resolved all the same, and the
    // panic reaches the caller of `wake`.
    let turns = Turns::new();
    let _first = turns.ticket();
    let (second, third, fourth) = (turns.ticket(), turns.ticket(), turns.ticket());
    let (c3, rx3) = quiet();
    let (c4, rx4) = quiet();
    second.park(&panicking());
    third.park(&c3);
    fourth.park(&c4);
    assert!(catch_unwind(AssertUnwindSafe(|| turns.wake())).is_err());
    assert_eq!(rx3.recv_timeout(ceiling).unwrap(), Why::Closed);
    assert_eq!(rx4.recv_timeout(ceiling).unwrap(), Why::Closed);

    // A turn handed on to a callback that panics: a panic of the dropper when it is not
    // unwinding already...
    let turns = Turns::new();
    let first = turns.ticket();
    let second = turns.ticket();
    let bomb = panicking();
    second.park(&bomb);
    assert!(catch_unwind(AssertUnwindSafe(|| drop(first))).is_err());
    drop(second);

    // ...and nothing but the first panic when it is (a second one would abort here).
    let turns = Turns::new();
    let first = turns.ticket();
    let second = turns.ticket();
    let bomb = panicking();
    second.park(&bomb);
    let outcome = catch_unwind(AssertUnwindSafe(|| {
        let _held = first;
        panic!("the thread is unwinding");
    }));
    assert!(outcome.is_err());
    drop(second);
}

/// A poller that cannot be made is the system's error (the text for running out of
/// descriptors is Colibri's own); a thread that cannot be started is `Other` and says so.
#[test]
fn a_poller_that_cannot_be_had_is_reported_as_an_error_of_the_wait() {
    // The system's code for "too many open files" differs by system; the text must not.
    #[cfg(unix)]
    let emfile = libc::EMFILE;
    // WSAEMFILE
    #[cfg(windows)]
    let emfile = 10024;
    let e = poll::StartError::System(io::Error::from_raw_os_error(emfile));
    let text = format!("{:?}", poller_error("read from", "peer", &e, ""));
    assert!(text.contains("too many open files"), "{text}");
    assert_eq!(variant(&poller_error("read from", "peer", &e, "")), "Other");
    let e = poll::StartError::Thread(io::Error::other("no more threads"));
    let error = poller_error("read from", "peer", &e, "");
    assert_eq!(variant(&error), "Other");
    let text = format!("{error:?}");
    assert!(
        text.contains("cannot read from `peer`: cannot start the thread that waits for sockets"),
        "{text}"
    );
}

/// A connected pair: the `Conn` of the server side and the peer's stream.
fn conn_pair() -> (Conn, TcpStream) {
    let l = TcpListener::bind("127.0.0.1:0").unwrap();
    let peer = TcpStream::connect(l.local_addr().unwrap()).unwrap();
    let (s, _) = l.accept().unwrap();
    prepare(&s).unwrap();
    (Conn::new(s), peer)
}

/// The size of the buffers of `conn_pair_fixed`.
const BUFFER: usize = 64 * 1024;

/// `conn_pair` with buffers of a fixed size, so that the system's automatic sizing cannot
/// make room in a full pipe later on (macOS does, on loopback): the peer's receive buffer is
/// set before the connection, the connection's send buffer after it.
fn conn_pair_fixed() -> (Conn, TcpStream) {
    let l = TcpListener::bind("127.0.0.1:0").unwrap();
    let peer = Socket::new(Domain::IPV4, Type::STREAM, Some(Protocol::TCP)).unwrap();
    peer.set_recv_buffer_size(BUFFER).unwrap();
    peer.connect(&SockAddr::from(l.local_addr().unwrap()))
        .unwrap();
    let peer = TcpStream::from(peer);
    let (s, _) = l.accept().unwrap();
    SockRef::from(&s).set_send_buffer_size(BUFFER).unwrap();
    prepare(&s).unwrap();
    (Conn::new(s), peer)
}

/// Writes raw into `sock` until it would block.
fn fill_raw(sock: &TcpStream) {
    let chunk = vec![0u8; 64 * 1024];
    let mut total = 0usize;
    loop {
        match (&*sock).write(&chunk) {
            Ok(n) => total += n,
            Err(e) if e.kind() == ErrorKind::WouldBlock => return,
            Err(e) => panic!("filling the send buffer: {e}"),
        }
        assert!(total < 1 << 30, "the send buffer never filled");
    }
}

/// Runs `f` inside a host function of a `Vm` that has the net module, on the main fiber (where
/// a wait drives the event loop), and gives what it returns: the way the unit tests get a
/// `Ctx` to call the interpreter-thread read and write loops with.
fn with_cx<T: Send + 'static>(f: impl FnOnce(&mut Ctx) -> T + Send + 'static) -> T {
    type Job = Box<dyn FnOnce(&mut Ctx) + Send>;
    let job: Arc<Mutex<Option<Job>>> = Arc::new(Mutex::new(None));
    let (tx, rx) = mpsc::channel();
    *job.lock().unwrap() = Some(Box::new(move |cx| {
        let _ = tx.send(f(cx));
    }));
    let out = colibri_runtime::SharedBuffer::new();
    let mut vm = Vm::builder().stdout(Box::new(out)).allow(Cap::Net).build();
    register(&mut vm).unwrap();
    vm.std_module("probe")
        .register_fn_named("run", [], move |cx: &mut Ctx| {
            let job = job.lock().unwrap().take().expect("run once");
            job(cx);
        })
        .unwrap();
    vm.load_source(
        "app/main.colibri",
        "import probe\nfn main() { probe.run() }\n",
    )
    .unwrap();
    vm.run_main().unwrap();
    rx.recv().expect("the probe ran")
}

/// A read that stops at the first line leaves the rest in the buffer: the next read finds it
/// there, in order, whatever the socket does meanwhile. (That a cancelled read takes nothing
/// is `a_read_that_finished_before_its_coroutine_was_cancelled_loses_no_data` in
/// `tests/net.rs`; the read happens where the call runs, so there is no window to test here.)
#[test]
fn a_read_leaves_the_bytes_it_did_not_take_for_the_next_read() {
    let (c, mut peer) = conn_pair();
    peer.write_all(b"hello\nworld\n").unwrap();
    let sh = Arc::clone(&c.sh);
    let lines = with_cx(move |cx| {
        let mut lines = Vec::new();
        for _ in 0..2 {
            let ticket = sh.reads.ticket();
            let line = sh
                .read_call(
                    cx,
                    ticket,
                    Limit::NONE,
                    |r| line_probe(r, "p", MAX_LINE),
                    |r| take_line(r, "p", MAX_LINE),
                )
                .unwrap();
            lines.push(line);
        }
        lines
    });
    assert_eq!(
        lines,
        [Some("hello".to_string()), Some("world".to_string())]
    );
}

/// `close` of a listener whose accept queue is full does not wait for the connection it makes
/// to wake an accept (that handshake cannot end: the system drops the SYN of a full queue).
/// It waited 200 ms for it once. Five listeners are closed and the quickest is measured, so a
/// slow moment of the machine cannot fail the test (it would have to hit all five), while the
/// waiting version is never under 200 ms.
#[test]
fn closing_a_listener_with_a_full_accept_queue_does_not_wait() {
    let mut quickest = Duration::MAX;
    for _ in 0..5 {
        let sock = Socket::new(Domain::IPV4, Type::STREAM, Some(Protocol::TCP)).unwrap();
        sock.bind(&SockAddr::from(
            "127.0.0.1:0".parse::<SocketAddr>().unwrap(),
        ))
        .unwrap();
        sock.listen(1).unwrap();
        let addr = sock.local_addr().unwrap().as_socket().unwrap();
        let sh = ListenShared::new(sock.into(), addr.to_string());
        // Connect until one does not finish (or is refused: then nothing more can be done).
        let mut clients = Vec::new();
        while clients.len() < 400 {
            match TcpStream::connect_timeout(&addr, Duration::from_millis(200)) {
                Ok(c) => clients.push(c),
                Err(_) => break,
            }
        }
        let started = Instant::now();
        sh.close();
        quickest = quickest.min(started.elapsed());
        drop(clients);
    }
    assert!(
        quickest < Duration::from_millis(100),
        "close took {quickest:?} at the quickest"
    );
}

/// The listener of a test, and its address.
fn listen_shared() -> (Arc<ListenShared>, SocketAddr) {
    let l = bind("127.0.0.1:0".parse().unwrap()).unwrap();
    let addr = l.local_addr().unwrap();
    (ListenShared::new(l, addr.to_string()), addr)
}

/// An accept takes a connection that arrived before it was called without suspending, and
/// one that arrives while it waits, in the order they came; the waiting one gets its
/// connection and not another.
#[test]
fn an_accept_takes_the_connections_in_order_whether_it_waits_or_not() {
    let (sh, addr) = listen_shared();
    let first = TcpStream::connect(addr).unwrap();
    let first_addr = first.local_addr().unwrap();
    // Connected before the accept is called, and the loopback handshake is over once
    // `connect` has returned: the accept finds it, or (on macOS, a moment later) waits for it.
    let got = with_cx(move |cx| {
        let one = sh.accept_call(cx, sh.accepts.ticket()).unwrap();
        let poller = cx
            .state_mut::<poll::NetState>()
            .unwrap()
            .poller()
            .expect("the poller starts");
        let second = std::thread::spawn(move || {
            // Not before the second accept waits (armed, and holding no reference of its own).
            let began = Instant::now();
            while poller.counts() != (1, 1) {
                assert!(began.elapsed() < Duration::from_secs(30), "never waited");
                std::thread::yield_now();
            }
            let c = TcpStream::connect(addr).unwrap();
            (c.local_addr().unwrap(), c)
        });
        let two = sh.accept_call(cx, sh.accepts.ticket()).unwrap();
        let (second_addr, _client) = second.join().unwrap();
        (
            one.peer_addr().unwrap(),
            two.peer_addr().unwrap(),
            second_addr,
        )
    });
    assert_eq!(got.0, first_addr);
    assert_eq!(got.1, got.2);
    drop(first);
}

/// `close` of a listener that an accept waits on ends the accept with `Closed`, and the
/// descriptor is released by the time `close` returns: nothing holds the listener while the
/// coroutine is suspended, and the poller's hold goes under its lock. (The closer runs on
/// another thread here, which the product never does; it waits until the accept has armed
/// and let go of its own reference.)
#[test]
fn close_releases_the_listener_of_an_accept_that_waits() {
    for _ in 0..20 {
        let (sh, _addr) = listen_shared();
        let weak = Arc::downgrade(&sh.sock.get().expect("open"));
        let (error, released) = with_cx(move |cx| {
            let poller = cx
                .state_mut::<poll::NetState>()
                .unwrap()
                .poller()
                .expect("the poller starts");
            let closer = {
                let sh = Arc::clone(&sh);
                std::thread::spawn(move || {
                    let began = Instant::now();
                    while poller.counts() != (1, 1) || weak.strong_count() != 2 {
                        assert!(
                            began.elapsed() < Duration::from_secs(30),
                            "the accept never waited"
                        );
                        std::thread::yield_now();
                    }
                    sh.close();
                    weak.strong_count() == 0
                })
            };
            let error = sh
                .accept_call(cx, sh.accepts.ticket())
                .map(|_| ())
                .map_err(|e| variant(&e));
            (error, closer.join().unwrap())
        });
        assert_eq!(error, Err("Closed".to_string()));
        assert!(released, "the listener was still held when close returned");
    }
}

/// A big take hands out the buffer itself: same allocation, nothing copied.
#[test]
fn a_big_take_does_not_copy() {
    let n = 3 * HAND_OUT;
    let mut r = reader(&vec![7u8; n + 10], false);
    let ptr = r.data.as_ptr();
    let out = r.take(n);
    assert_eq!(out.len(), n);
    assert_eq!(out.as_ptr(), ptr);
    assert_eq!(r.available(), &[7u8; 10]);
    // With bytes already consumed in front, they are moved out of the way, not copied
    // into a second buffer of the size taken.
    let mut r = reader(&vec![1u8; n + 20], false);
    let _ = r.take(10);
    let out = r.take(n);
    assert_eq!(out.len(), n);
    assert_eq!(r.available().len(), 10);
    // A small take is a copy, and the buffer stays.
    let mut r = reader(b"hello world", false);
    assert_eq!(r.take(5), b"hello");
    assert_eq!(r.available(), b" world");
}

/// `read_exact` of a gigabyte asks the system for one step of memory when one byte has
/// arrived, and the buffer then grows with what comes in (at most twice what has arrived
/// plus a step), never to the size that was asked for.
#[test]
fn read_exact_reserves_with_what_has_arrived() {
    let mut r = reader(b"x", false);
    r.make_room(MAX_EXACT - 1, GROW_STEP).unwrap();
    assert!(
        r.data.capacity() <= 2 * GROW_STEP + 1,
        "{}",
        r.data.capacity()
    );
    assert!(r.data.capacity() >= GROW_STEP);
    // Grows by what has arrived, a doubling each time, so that a big read stays linear.
    let mut r = reader(&vec![0u8; 8 * GROW_STEP], false);
    r.make_room(MAX_EXACT, GROW_STEP).unwrap();
    let cap = r.data.capacity();
    assert!((16 * GROW_STEP..=17 * GROW_STEP).contains(&cap), "{cap}");
    // A small request is exact: nothing is reserved beyond it.
    let mut r = reader(b"x", false);
    r.make_room(100, 100).unwrap();
    assert!(r.data.capacity() >= 101 && r.data.capacity() < GROW_STEP);
}

/// A peer that sends `piece` bytes at a time (or as many as the room takes, if less).
struct Pieces(usize);

// SAFETY: writes the first `n` bytes of the room before it returns `n`.
unsafe impl Recv for Pieces {
    fn recv(&mut self, buf: &mut [MaybeUninit<u8>]) -> io::Result<usize> {
        let n = self.0.min(buf.len());
        for b in &mut buf[..n] {
            b.write(0xAB);
        }
        Ok(n)
    }
}

/// The buffer of a `read_exact` reallocates a logarithmic number of times whatever the size
/// of the pieces the bytes come in, and ends with a capacity of exactly the bytes asked for.
/// (It was one reallocation per fill until half of the bytes had arrived.)
#[test]
fn read_exact_reallocates_a_logarithmic_number_of_times() {
    let mib = GROW_STEP;
    let big = 64 * mib + 5;
    for n in [mib - 1, mib, mib + 1, 3 * mib + 7, big] {
        for piece in [1, 1_500, 16 * 1024, 64 * 1024, 300_000] {
            // A byte at a time is for the sizes a test can count to.
            if n / piece > 4_000_000 {
                continue;
            }
            let mut r = reader(b"", false);
            let mut src = Pieces(piece);
            let mut changes = 0;
            while r.available().len() < n {
                let want = n - r.available().len();
                let before = r.data.capacity();
                r.read_from(&mut src, want).unwrap().unwrap();
                changes += usize::from(r.data.capacity() != before);
                assert!(r.data.capacity() <= n, "n {n}, piece {piece}");
            }
            let bound = 4 + (n / mib + 1).ilog2() as usize;
            assert!(
                changes <= bound,
                "n {n}, piece {piece}: {changes} capacity changes, bound {bound}"
            );
            assert_eq!(r.data.len(), n, "n {n}, piece {piece}");
            assert_eq!(r.data.capacity(), n, "n {n}, piece {piece}");
            assert!(r.available().iter().all(|&b| b == 0xAB));
        }
    }
}

/// The room a read is handed is never written before the system call: the test fills the
/// capacity of the buffer with a pattern, and the source checks that every byte it is given
/// still has it (a zero-fill of the room, for each read or for each wake, would show) and
/// writes only the bytes that arrive. A peer that sends single bytes thus costs a copy of one
/// byte per read, and the bytes after the data are as they were at the end.
#[test]
fn a_trickle_of_single_bytes_zero_fills_nothing() {
    /// `(piece size, start of the filled capacity, its end)`.
    struct Checked(usize, usize, usize);
    // SAFETY: writes the first `n` bytes of the room before it returns `n`.
    unsafe impl Recv for Checked {
        fn recv(&mut self, buf: &mut [MaybeUninit<u8>]) -> io::Result<usize> {
            // The room must lie in the region the test filled, or it is not read at all.
            let (from, to) = (buf.as_ptr() as usize, buf.as_ptr() as usize + buf.len());
            assert!(
                from >= self.1 && to <= self.2,
                "the room lies outside the capacity the test filled: the buffer moved"
            );
            for b in buf.iter() {
                // SAFETY: the test wrote the pattern to all of the capacity, and the room
                // is inside it (checked above).
                let seen = unsafe { b.assume_init() };
                assert_eq!(seen, 0xCD, "the room was written before the read");
            }
            let n = self.0.min(buf.len());
            for b in &mut buf[..n] {
                b.write(0xAB);
            }
            Ok(n)
        }
    }
    for want in [4 * GROW_STEP, 0] {
        let mut r = reader(b"", false);
        r.data.reserve_exact(8 * GROW_STEP);
        let capacity = r.data.capacity();
        for b in r.data.spare_capacity_mut() {
            b.write(0xCD);
        }
        let start = r.data.as_ptr() as usize;
        let mut src = Checked(1, start, start + capacity);
        for i in 1..=5000 {
            let more = if want == 0 { 0 } else { want - (i - 1) };
            r.read_from(&mut src, more).unwrap().unwrap();
            assert_eq!(r.data.len(), i);
        }
        assert_eq!(
            r.data.capacity(),
            capacity,
            "want {want}: it was reallocated"
        );
        assert!(r.data.iter().all(|&b| b == 0xAB));
        for b in &r.data.spare_capacity_mut()[..READ_STEP] {
            // SAFETY: as above.
            assert_eq!(unsafe { b.assume_init() }, 0xCD, "want {want}");
        }
    }
}

/// The bytes a read appends are the ones its source wrote, no more: small enough for Miri (CI
/// runs it there), where a `set_len` past what was written is a read of uninitialised memory
/// at the `all` below.
#[test]
fn a_read_appends_the_bytes_its_source_wrote_and_no_more() {
    for want in [0, 50] {
        let mut r = reader(b"", false);
        let mut src = Pieces(3);
        for i in 1..=10 {
            let more = if want == 0 {
                0
            } else {
                want - r.available().len()
            };
            assert_eq!(r.read_from(&mut src, more).unwrap().unwrap(), 3);
            assert_eq!(r.available().len(), 3 * i, "want {want}");
        }
        assert!(r.available().iter().all(|&b| b == 0xAB));
    }
}

/// A source that says it wrote more than the room it was given is refused before its count is
/// used, in every build (the room past `buf.len()` is not its to write, and the reader would
/// take bytes nobody wrote).
#[test]
#[should_panic(expected = "a read returned more bytes than the room it was given")]
fn a_source_that_claims_more_than_its_room_is_refused() {
    struct Overstated;
    // SAFETY: writes all of the room; the count it returns is above the room, which the
    // contract allows (it is refused by `read_from`, which is what this test is for).
    unsafe impl Recv for Overstated {
        fn recv(&mut self, buf: &mut [MaybeUninit<u8>]) -> io::Result<usize> {
            for b in buf.iter_mut() {
                b.write(0xAB);
            }
            Ok(buf.len() + 1)
        }
    }
    let mut r = reader(b"", false);
    let _ = r.read_from(&mut Overstated, 0);
}

/// A connection that has read holds no buffer for reading while it is idle: after a read has
/// returned (here a line) the `Reader` has none, and a second read makes it again and lets
/// it go again. A call that fails or is unwound lets go of what it does not need too; the
/// half line that is left is kept.
#[test]
fn a_reader_holds_no_buffer_after_a_read_has_returned() {
    let (c, mut peer) = conn_pair();
    let sh = Arc::clone(&c.sh);
    for expected in ["one", "two"] {
        peer.write_all(format!("{expected}\n").as_bytes()).unwrap();
        let shared = Arc::clone(&sh);
        let line = with_cx(move |cx| {
            let ticket = shared.reads.ticket();
            shared
                .read_call(
                    cx,
                    ticket,
                    Limit::NONE,
                    |r| line_probe(r, "p", MAX_LINE),
                    |r| take_line(r, "p", MAX_LINE),
                )
                .unwrap()
        });
        assert_eq!(line.as_deref(), Some(expected));
        assert_eq!(
            sh.reader.lock().unwrap().data.capacity(),
            0,
            "after {expected}"
        );
    }
    // A call that fails (here: a read that times out half way through a line) keeps the
    // half line for the next read.
    peer.write_all(b"three").unwrap();
    let shared = Arc::clone(&sh);
    let failed = with_cx(move |cx| {
        // The five bytes are in the buffer before the call that times out is made (a call
        // that waits for them and takes none), so the result does not depend on how fast
        // the system delivers them.
        let ticket = shared.reads.ticket();
        shared
            .read_call(
                cx,
                ticket,
                close_test_limit(),
                |r| match r.available().len() {
                    5.. => Probe::Ready,
                    have => Probe::Pending(5 - have),
                },
                |r| Ok(r.take(0)),
            )
            .unwrap();
        let ticket = shared.reads.ticket();
        let limit = Limit {
            deadline: Some(Instant::now() + Duration::from_millis(150)),
            timeout: Duration::from_millis(150),
        };
        shared
            .read_call(
                cx,
                ticket,
                limit,
                |r| line_probe(r, "p", MAX_LINE),
                |r| take_line(r, "p", MAX_LINE),
            )
            .map(|_| ())
            .map_err(|e| variant(&e))
    });
    assert_eq!(failed, Err("Timeout".to_string()));
    assert_eq!(sh.reader.lock().unwrap().available(), b"three");
}

/// A read that waits holds no room for reading: while its wait is armed (the hook runs where
/// it was just armed, and cancels it) the buffer of the connection has no capacity, which is
/// neither resident nor virtual memory. A thousand waiting reads held 64 MB, and 10,000 held
/// 640 MB, when each kept a buffer across its wait.
#[test]
fn a_waiting_read_holds_no_buffer() {
    let (c, _peer) = conn_pair();
    let sh = Arc::clone(&c.sh);
    let (held, ran) = with_cx(move |cx| {
        let seen = Arc::new(Mutex::new(None));
        let probe = Arc::clone(&seen);
        let shared = Arc::clone(&sh);
        arm_probe::set_hook(move |cell| {
            *probe.lock().unwrap() = Some(shared.reader.lock().unwrap().data.capacity());
            cell.fire(poll::Why::Cancelled);
        });
        let ticket = sh.reads.ticket();
        let _ = sh.read_call(
            cx,
            ticket,
            Limit::NONE,
            |r| line_probe(r, "p", MAX_LINE),
            |r| take_line(r, "p", MAX_LINE),
        );
        let seen = *seen.lock().unwrap();
        (seen, sh.reader.lock().unwrap().data.capacity())
    });
    assert_eq!(held, Some(0), "the read kept a buffer across its wait");
    assert_eq!(ran, 0);
}

/// A `read_until` call on `sh`, behind its turn, with the probe and take of the module.
fn until_call(
    cx: &mut Ctx,
    sh: &Arc<Shared>,
    delim: &'static [u8],
    max: usize,
    limit: Limit,
) -> Result<Option<Bytes>, TypedError> {
    let ticket = sh.reads.ticket();
    sh.read_call(
        cx,
        ticket,
        limit,
        move |r| delim_probe(r, delim, max, "p"),
        move |r| take_until(r, delim, max, "p"),
    )
}

/// A `read_until` that waits with nothing buffered holds no buffer (like `read_line`); one
/// that waits with the start of a match buffered keeps its bytes, and with them the room they
/// have, and a cancel of that wait leaves them for the next call: the call after it, with the
/// rest of the delimiter, gives all of it. (The hook runs where the wait was just armed and
/// cancels it.)
#[test]
fn a_read_until_that_waits_keeps_what_it_holds_and_a_cancel_loses_nothing() {
    let (c, mut peer) = conn_pair();
    let sh = Arc::clone(&c.sh);
    let (empty, partial, left, after) = with_cx(move |cx| {
        let seen = Arc::new(Mutex::new(None));
        let probe = Arc::clone(&seen);
        let shared = Arc::clone(&sh);
        arm_probe::set_hook(move |cell| {
            *probe.lock().unwrap() = Some(shared.reader.lock().unwrap().data.capacity());
            cell.fire(poll::Why::Cancelled);
        });
        let first = until_call(cx, &sh, b"\r\n", 100, Limit::NONE);
        assert!(first.is_err(), "the wait was cancelled");
        let empty = seen.lock().unwrap().take();
        // Half a delimiter arrives; the read waits again with it buffered. The order is the
        // slowest one a system can have, and the test makes it so: the call finds nothing and
        // waits (the first arm), the bytes are sent only then, the wake reads them, they are
        // half a match, and the read waits again (the second arm), which is where the buffer
        // is looked at. Whether the system delivers before the first try or after it decides
        // nothing.
        let shared = Arc::clone(&sh);
        let probe = Arc::clone(&seen);
        let mut sender = peer.try_clone().unwrap();
        let mut arms = 0;
        arm_probe::set_hook_for_every_arm(move |cell| {
            arms += 1;
            if arms == 1 {
                assert!(shared.reader.lock().unwrap().available().is_empty());
                sender.write_all(b"ab\r").unwrap();
                return;
            }
            let r = shared.reader.lock().unwrap();
            *probe.lock().unwrap() = Some(r.data.capacity());
            assert_eq!(r.available(), b"ab\r", "the bytes were let go of");
            drop(r);
            cell.fire(poll::Why::Cancelled);
        });
        let second = until_call(cx, &sh, b"\r\n", 100, close_test_limit());
        arm_probe::set_hook_for_every_arm(|_| {});
        assert!(second.is_err(), "the wait was cancelled");
        let partial = seen.lock().unwrap().take();
        let left = sh.reader.lock().unwrap().available().to_vec();
        peer.write_all(b"\nrest").unwrap();
        let after = until_call(cx, &sh, b"\r\n", 100, Limit::NONE)
            .map_err(|e| variant(&e))
            .map(|b| b.map(|b| b.0));
        (empty, partial, left, after)
    });
    assert_eq!(empty, Some(0), "the read kept a buffer across its wait");
    assert!(partial.unwrap() > 0, "the half match has no room");
    assert_eq!(left, b"ab\r");
    assert_eq!(after, Ok(Some(b"ab".to_vec())));
    assert_eq!(c.sh.reader.lock().unwrap().available(), b"rest");
}

/// A delimiter that is buffered is taken without a wait: the call arms nothing (the hook for
/// every arm counts them), and the bytes after it are for the next call.
#[test]
fn a_buffered_delimiter_is_taken_without_a_wait() {
    let (c, mut peer) = conn_pair();
    peer.write_all(b"one\r\ntwo\r\nthree").unwrap();
    let (armed, got) = with_cx(move |cx| {
        // The bytes are in the buffer before the calls under test are made (a call that waits
        // for all fifteen and takes none), so that a system that delivers late cannot make
        // them wait.
        let ticket = c.sh.reads.ticket();
        c.sh.read_call(
            cx,
            ticket,
            close_test_limit(),
            |r| match r.available().len() {
                15.. => Probe::Ready,
                have => Probe::Pending(15 - have),
            },
            |r| Ok(r.take(0)),
        )
        .unwrap();
        let armed = Arc::new(Mutex::new(0usize));
        let count = Arc::clone(&armed);
        arm_probe::set_hook_for_every_arm(move |cell| {
            *count.lock().unwrap() += 1;
            cell.fire(poll::Why::Cancelled);
        });
        let mut got = Vec::new();
        for _ in 0..2 {
            let line = on_read(
                cx,
                &c,
                |r| delim_probe(r, b"\r\n", 100, "p"),
                |r| take_until(r, b"\r\n", 100, "p"),
            );
            got.push(line.map(|b| b.map(|b| b.0)).map_err(|e| variant(&e)));
        }
        let armed = *armed.lock().unwrap();
        arm_probe::set_hook_for_every_arm(|_| {});
        (armed, got)
    });
    assert_eq!(got, [Ok(Some(b"one".to_vec())), Ok(Some(b"two".to_vec()))]);
    assert_eq!(armed, 0);
}

/// The deadline of a call counts from the call and the call ends with `Timeout`, with the
/// half match still readable. The bytes are in the buffer before the call that times out is
/// made (a call without a deadline waits for all five and takes the first), so the result
/// does not depend on how fast the system delivers them; only the deadline has to pass.
#[test]
fn a_read_until_that_times_out_keeps_the_bytes() {
    let (c, mut peer) = conn_pair();
    let sh = Arc::clone(&c.sh);
    peer.write_all(b"half\r").unwrap();
    let shared = Arc::clone(&sh);
    let failed = with_cx(move |cx| {
        let ticket = shared.reads.ticket();
        let first = shared
            .read_call(
                cx,
                ticket,
                Limit::NONE,
                |r| match r.available().len() {
                    5.. => Probe::Ready,
                    have => Probe::Pending(5 - have),
                },
                |r| Ok(r.take(1)),
            )
            .unwrap();
        assert_eq!(first, b"h");
        let limit = Limit {
            deadline: Some(Instant::now() + Duration::from_millis(150)),
            timeout: Duration::from_millis(150),
        };
        until_call(cx, &shared, b"\r\n", 100, limit)
            .map(|_| ())
            .map_err(|e| variant(&e))
    });
    assert_eq!(failed, Err("Timeout".to_string()));
    assert_eq!(sh.reader.lock().unwrap().available(), b"alf\r");
}

/// A wake that said "ready" is owed its try for a `read_until` as for a `read_line` (see
/// `a_ready_wake_that_resumes_after_the_deadline_still_gets_its_read_unit`): the data arrives
/// before the deadline, the thread is held until after it, and the call gets its bytes.
#[test]
fn a_ready_wake_that_resumes_after_the_deadline_still_gets_its_read_until() {
    let (c, mut peer) = conn_pair_fixed();
    let sh = Arc::clone(&c.sh);
    let _keep = peer.try_clone().unwrap();
    let result = with_cx(move |cx| {
        let limit = Limit {
            deadline: Some(Instant::now() + Duration::from_millis(1500)),
            timeout: Duration::from_millis(1500),
        };
        let deadline = limit.deadline.unwrap();
        arm_probe::set_hook(move |cell| {
            peer.write_all(b"line\r\n").unwrap();
            let began = Instant::now();
            while !cell.is_resolved() {
                assert!(began.elapsed() < Duration::from_secs(20), "no wake");
                std::thread::yield_now();
            }
            while Instant::now() < deadline + Duration::from_millis(100) {
                std::hint::spin_loop();
            }
        });
        until_call(cx, &sh, b"\r\n", 100, limit)
            .map(|b| b.map(|b| b.0))
            .map_err(|e| variant(&e))
    });
    assert_eq!(result, Ok(Some(b"line".to_vec())));
}

/// A source that has endless bytes and records how much room each read was given.
struct Endless(Vec<usize>);

// SAFETY: writes the whole room before it returns its length.
unsafe impl Recv for Endless {
    fn recv(&mut self, buf: &mut [MaybeUninit<u8>]) -> io::Result<usize> {
        self.0.push(buf.len());
        for b in &mut buf[..] {
            b.write(b'x');
        }
        Ok(buf.len())
    }
}

/// Reads from an endless source until `probe` stops asking for more; gives its answer, the
/// bytes held then, and the sizes of the reads.
fn read_until_done(
    r: &mut Reader,
    probe: impl Fn(&mut Reader) -> Probe,
) -> (Result<(), String>, usize, Vec<usize>) {
    let mut src = Endless(Vec::new());
    let answer = loop {
        match probe(r) {
            Probe::Pending(want) => {
                r.read_from(&mut src, want).unwrap().unwrap();
            }
            Probe::Ready => break Ok(()),
            Probe::Failed(e) => break Err(variant(&e)),
        }
    };
    (answer, r.available().len(), src.0)
}

/// A call that fails with `LineTooLong` has read no more than the larger of the usual read
/// (32 KiB) and the limit with the end of the line (`read_line`: the limit and `\r\n`;
/// `read_until`: `max` and the delimiter): the read that would pass that is not asked for. The
/// reads are never bigger than 32 KiB, and the first one is one at every limit (the size of a
/// read does not change for the default).
#[test]
fn a_call_that_fails_as_too_long_reads_no_more_than_its_bound() {
    for (max, delim) in [
        (0, &b"\n"[..]),
        (4096, b"\r\n"),
        (16, b"--=="),
        (40_000, b"\r\n"),
        (100_000, b"\0"),
    ] {
        let mut r = reader(b"", false);
        let (answer, held, reads) = read_until_done(&mut r, |r| delim_probe(r, delim, max, "p"));
        assert_eq!(answer, Err("LineTooLong".to_string()), "{max}");
        let bound = (max + delim.len()).max(READ_UNKNOWN);
        assert_eq!(held, bound, "max {max}: the bytes read");
        assert!(reads.iter().all(|&n| n <= READ_UNKNOWN), "{reads:?}");
        assert_eq!(reads[0], READ_UNKNOWN);
    }
    for limit in [1, 16, 4096, 40_000, MAX_LINE] {
        let mut r = reader(b"", false);
        let (answer, held, reads) = read_until_done(&mut r, |r| line_probe(r, "p", limit));
        assert_eq!(answer, Err("LineTooLong".to_string()), "{limit}");
        assert_eq!(
            held,
            (limit + 2).max(READ_UNKNOWN),
            "limit {limit}: the bytes read"
        );
        assert!(reads.iter().all(|&n| n <= READ_UNKNOWN), "{reads:?}");
        assert_eq!(reads[0], READ_UNKNOWN);
    }
    // With bytes already buffered the next read asks for what is left to the bound.
    let mut r = reader(&[b'x'; 10], false);
    let (answer, held, reads) = read_until_done(&mut r, |r| delim_probe(r, b"\r\n", 16, "p"));
    assert_eq!(
        (answer, held),
        (Err("LineTooLong".to_string()), READ_UNKNOWN)
    );
    assert_eq!(reads, [READ_UNKNOWN - 10]);
    let mut r = reader(&[b'x'; 40_000], false);
    let (answer, held, reads) = read_until_done(&mut r, |r| delim_probe(r, b"\r\n", 40_000, "p"));
    assert_eq!(
        (answer, held, reads),
        (Err("LineTooLong".to_string()), 40_002, vec![2])
    );
}

/// A source of records of eight bytes (`1234567\n`), as many as the room takes.
struct Records(Vec<usize>);

// SAFETY: writes the whole room before it returns its length.
unsafe impl Recv for Records {
    fn recv(&mut self, buf: &mut [MaybeUninit<u8>]) -> io::Result<usize> {
        self.0.push(buf.len());
        for (i, b) in buf.iter_mut().enumerate() {
            b.write(if i % 8 == 7 {
                b'\n'
            } else {
                b'0' + (i % 8) as u8
            });
        }
        Ok(buf.len())
    }
}

/// A small `max` does not make the reads small: 4,096 records of eight bytes (32 KiB) that
/// are read with `read_until("\n", 16)`, and with `read_line` at a limit of 16, take one read
/// of 32 KiB, not one read for each record. (A read that asks only for what is left to the
/// bound would be one per record.)
#[test]
fn a_small_max_next_to_pipelined_data_takes_one_read() {
    for until in [true, false] {
        let mut r = reader(b"", false);
        let mut src = Records(Vec::new());
        for _ in 0..4096 {
            loop {
                let probe = if until {
                    delim_probe(&mut r, b"\n", 16, "p")
                } else {
                    line_probe(&mut r, "p", 16)
                };
                match probe {
                    Probe::Pending(want) => {
                        r.read_from(&mut src, want).unwrap().unwrap();
                    }
                    Probe::Ready => break,
                    Probe::Failed(e) => panic!("{}", variant(&e)),
                }
            }
            if until {
                assert_eq!(
                    take_until(&mut r, b"\n", 16, "p").unwrap().unwrap().0.len(),
                    7
                );
            } else {
                assert_eq!(take_line(&mut r, "p", 16).unwrap().unwrap().len(), 7);
            }
        }
        assert_eq!(src.0, [READ_UNKNOWN], "until {until}");
    }
}

/// The same through the socket: a peer that sends 60,000 bytes with no delimiter makes
/// `read_until(.., 40_000)` fail with at most 40,002 bytes read, and a `read_line` at a limit of
/// 40,000 with at most 40,002 (the rest is still in the system). A limit under 32 KiB would not
/// show the bound: the usual read is that big.
#[test]
fn a_peer_that_sends_too_much_is_not_read_past_the_bound() {
    for (until, bound) in [(true, 40_002), (false, 40_002)] {
        let (c, mut peer) = conn_pair();
        peer.write_all(&[b'x'; 60_000]).unwrap();
        let sh = Arc::clone(&c.sh);
        let shared = Arc::clone(&sh);
        let error = with_cx(move |cx| {
            if until {
                until_call(cx, &shared, b"\r\n", 40_000, Limit::NONE)
                    .map(|_| ())
                    .map_err(|e| variant(&e))
            } else {
                let ticket = shared.reads.ticket();
                shared
                    .read_call(
                        cx,
                        ticket,
                        Limit::NONE,
                        |r| line_probe(r, "p", 40_000),
                        |r| take_line(r, "p", 40_000),
                    )
                    .map(|_| ())
                    .map_err(|e| variant(&e))
            }
        });
        assert_eq!(error, Err("LineTooLong".to_string()));
        let held = sh.reader.lock().unwrap().available().len();
        assert!(held <= bound, "until {until}: {held} bytes read");
    }
}

/// `close` of a connection that a `read_until` waits on ends it with `Closed` and releases
/// the descriptor by the time `close` returns, as it does for a `read_line`; also with half a
/// match buffered (what is buffered of a closed connection is for no one).
#[test]
fn close_releases_the_socket_of_a_connection_that_a_read_until_waits_on() {
    for partial in [false, true] {
        for _ in 0..10 {
            let (c, mut peer) = conn_pair();
            if partial {
                peer.write_all(b"ab\r").unwrap();
            }
            let sh = Arc::clone(&c.sh);
            let weak = Arc::downgrade(&sh.sock.get().expect("open"));
            let (error, released) = with_cx(move |cx| {
                let poller = cx
                    .state_mut::<poll::NetState>()
                    .unwrap()
                    .poller()
                    .expect("the poller starts");
                let closer = {
                    let sh = Arc::clone(&sh);
                    std::thread::spawn(move || {
                        // Waiting: armed, and the connection's and the poller's references
                        // are the two left (see the `read_line` test).
                        let began = Instant::now();
                        while poller.counts() != (1, 1) || weak.strong_count() != 2 {
                            assert!(
                                began.elapsed() < Duration::from_secs(30),
                                "the read never waited"
                            );
                            std::thread::yield_now();
                        }
                        sh.close();
                        weak.strong_count() == 0
                    })
                };
                let error = until_call(cx, &sh, b"\r\n", 100, close_test_limit())
                    .map(|_| ())
                    .map_err(|e| variant(&e));
                (error, closer.join().unwrap())
            });
            assert_eq!(error, Err("Closed".to_string()), "partial {partial}");
            assert!(released, "the socket was still held when close returned");
        }
    }
}

/// A wait that ends because the poller stopped (or broke) is an error of `net` that says so,
/// never the runtime's own text for a completer that was dropped, and the connection can be
/// read again afterwards (the next wait starts a poller).
#[test]
fn a_wait_whose_poller_stops_is_a_net_error_and_the_connection_goes_on() {
    let (c, mut peer) = conn_pair();
    let sh = Arc::clone(&c.sh);
    let (first, second) = with_cx(move |cx| {
        let poller = cx
            .state_mut::<poll::NetState>()
            .unwrap()
            .poller()
            .expect("the poller starts");
        let stopper = std::thread::spawn(move || {
            // Stops it when the read has armed its wait (nothing else waits on it).
            let began = Instant::now();
            while poller.counts() != (1, 1) {
                assert!(
                    began.elapsed() < Duration::from_secs(30),
                    "the read never waited"
                );
                std::thread::yield_now();
            }
            poller.stop();
        });
        let read = |cx: &mut Ctx| {
            let ticket = sh.reads.ticket();
            sh.read_call(
                cx,
                ticket,
                Limit::NONE,
                |r| line_probe(r, "p", MAX_LINE),
                |r| take_line(r, "p", MAX_LINE),
            )
        };
        let first = read(cx).map_err(|e| format!("{e:?}"));
        stopper.join().unwrap();
        peer.write_all(b"again\n").unwrap();
        let second = read(cx).map_err(|e| format!("{e:?}"));
        (first, second)
    });
    let text = first.expect_err("the wait was cut off");
    assert!(text.contains("Other"), "{text}");
    assert!(
        text.contains("cannot read from") && text.contains("the thread that waits for sockets"),
        "{text}"
    );
    assert!(!text.contains("ended without a result"), "{text}");
    assert_eq!(second.unwrap().as_deref(), Some("again"));
}

/// The ways a wait can end without a socket being ready are `net` errors in `net`'s words.
#[test]
fn the_ends_of_a_wait_that_are_not_readiness_have_net_wording() {
    let (c, _peer) = conn_pair();
    let sh = &c.sh;
    let text = |end| match sh.ended(end, "write to", Some((3, 10))) {
        Err(e) => format!("{e:?}"),
        Ok(_) => panic!("not an error"),
    };
    let dropped = text(Err(Incomplete::Dropped(
        "the operation ended without a result".into(),
    )));
    assert!(!dropped.contains("without a result"), "{dropped}");
    assert!(
        dropped.contains("the wait for the socket ended without an answer"),
        "{dropped}"
    );
    assert!(dropped.contains("3 of 10 bytes were sent"), "{dropped}");
    let refused = text(Err(Incomplete::NotStarted("the poller has stopped".into())));
    assert!(
        refused.contains("cannot wait for the socket: the poller has stopped"),
        "{refused}"
    );
    let failed = text(Ok(poll::Why::Failed));
    assert!(
        failed.contains("the thread that waits for sockets has stopped"),
        "{failed}"
    );
    for e in [dropped, refused, failed] {
        assert_eq!(
            e.split("variant: \"").nth(1).unwrap().split('"').next(),
            Some("Other")
        );
    }
}

/// The accounting of the burst budget: calls and bytes, each ending the burst once, and the
/// count starting over afterwards (and whenever a call suspends).
#[test]
fn a_burst_is_cut_after_its_calls_or_its_bytes() {
    let burst = Burst::default();
    for _ in 0..MAX_BURST_CALLS {
        assert!(!burst.begin_call());
    }
    assert!(
        burst.begin_call(),
        "the call after the last one in the budget"
    );
    for _ in 0..MAX_BURST_CALLS {
        assert!(!burst.begin_call(), "the count started over");
    }
    burst.reset();
    assert!(!burst.spend(MAX_BURST - 1));
    assert!(burst.spend(1), "the bytes are used up");
    assert!(!burst.spend(1), "and start over");
    // A suspension starts the count over.
    for _ in 0..MAX_BURST_CALLS - 1 {
        burst.begin_call();
    }
    burst.reset();
    assert!(!burst.begin_call());
}

/// The deadline of the waiting reads of the tests of `close`: far above the closer's own limit
/// of 30 s and never what a passing test depends on (a `close` that works ends the read with
/// `Closed` in milliseconds), so that a `close` that does not end the read fails the test on
/// its assertion and does not hang the run.
fn close_test_limit() -> Limit {
    Limit {
        deadline: Some(Instant::now() + Duration::from_secs(60)),
        timeout: Duration::from_secs(60),
    }
}

/// `close` of a connection that a read waits on with the poller ends the wait with `Closed`,
/// and the descriptor is released by the time `close` returns: nothing holds the socket
/// while a coroutine is suspended, and the poller's hold goes under its lock.
#[test]
fn close_releases_the_socket_of_a_connection_that_a_read_waits_on() {
    for _ in 0..20 {
        let (c, _peer) = conn_pair();
        let sh = Arc::clone(&c.sh);
        let weak = Arc::downgrade(&sh.sock.get().expect("open"));
        let (error, released) = with_cx(move |cx| {
            let poller = cx
                .state_mut::<poll::NetState>()
                .unwrap()
                .poller()
                .expect("the poller starts");
            let closer = {
                let sh = Arc::clone(&sh);
                std::thread::spawn(move || {
                    // Armed, and the reader's own reference (it is given to the poller
                    // and let go when the call suspends) gone: the connection's and the
                    // poller's are the two left. A close from another thread before that
                    // would meet the reader's reference, which is not what is tested (on
                    // the interpreter thread a close always comes after the suspension).
                    let began = Instant::now();
                    while poller.counts() != (1, 1) || weak.strong_count() != 2 {
                        assert!(
                            began.elapsed() < Duration::from_secs(30),
                            "the read never waited"
                        );
                        std::thread::yield_now();
                    }
                    sh.close();
                    weak.strong_count() == 0
                })
            };
            let ticket = sh.reads.ticket();
            let error = sh
                .read_call(
                    cx,
                    ticket,
                    close_test_limit(),
                    |r| line_probe(r, "p", MAX_LINE),
                    |r| take_line(r, "p", MAX_LINE),
                )
                .map(|_| ())
                .map_err(|e| variant(&e));
            (error, closer.join().unwrap())
        });
        assert_eq!(error, Err("Closed".to_string()));
        assert!(released, "the socket was still held when close returned");
    }
}

/// The same for a write: `close` of a connection that a write waits on (the peer reads
/// nothing, so the write fills the buffers and waits for room) releases the descriptor by the
/// time it returns. This needs the write slot's wake in `close`: the poller's hold on the
/// socket goes with the resolved cell, and without that nothing resolves it before `close`
/// returns.
///
/// The closer runs on another thread, which the product never does (`close` runs on the
/// interpreter thread, where the writer is suspended). Where a write wait can end `Ready` on
/// its own while the pipe fills (macOS, Windows), the writer may be in its next send when the
/// closer's `close` returns, and that round says nothing: the writer's send attempts are
/// counted, and a round in which one was made after the closer had looked is void and is
/// done again. Twenty valid rounds are required, within a ceiling.
#[test]
fn close_releases_the_socket_of_a_connection_that_a_write_waits_on() {
    let (mut valid, mut rounds) = (0, 0);
    while valid < 20 {
        rounds += 1;
        assert!(
            rounds <= 200,
            "{valid} valid rounds in {} rounds",
            rounds - 1
        );
        let (c, peer) = conn_pair_fixed();
        let sh = Arc::clone(&c.sh);
        let weak = Arc::downgrade(&sh.sock.get().expect("open"));
        let (error, closed, attempts_after) = with_cx(move |cx| {
            let poller = cx
                .state_mut::<poll::NetState>()
                .unwrap()
                .poller()
                .expect("the poller starts");
            let closer = {
                let sh = Arc::clone(&sh);
                std::thread::spawn(move || {
                    let began = Instant::now();
                    let armed = || poller.counts() == (1, 1) && weak.strong_count() == 2;
                    loop {
                        while !armed() {
                            assert!(
                                began.elapsed() < Duration::from_secs(30),
                                "the write never waited"
                            );
                            std::thread::yield_now();
                        }
                        // Read, and then the state looked at once more: a send that began
                        // before the read holds a reference, and one after it counts.
                        let before = sh.send_attempts.load(Ordering::SeqCst);
                        if armed() {
                            sh.close();
                            return (before, weak.strong_count() == 0);
                        }
                    }
                })
            };
            let ticket = sh.writes.ticket();
            let error = sh
                .write_call(cx, ticket, Limit::NONE, &vec![1u8; 64 << 20])
                .map_err(|e| variant(&e));
            let (before, released) = closer.join().unwrap();
            let after = sh.send_attempts.load(Ordering::SeqCst);
            (error, (before, released), after)
        });
        drop(peer);
        assert_eq!(error, Err("Closed".to_string()));
        let (before, released) = closed;
        if before != attempts_after {
            // The writer began a send after the closer looked: not what is tested.
            continue;
        }
        valid += 1;
        assert!(released, "the socket was still held when close returned");
    }
}

/// A deadline in the past by the time the coroutine runs again does not take away the try that
/// a `Ready` wake is owed, for a write: the socket is full, so a write of one byte waits at
/// once; the hook (it runs where the wait was just armed) has the peer read, waits for the
/// poller to say "ready", and then keeps the thread busy past the deadline. With the try
/// owed the byte is written; without it the call times out. The hook waits for conditions,
/// not for a guessed time, so being slow cannot fail the test (a poller that was starved past
/// the deadline makes it a timeout wake, which has its own final try).
#[test]
fn a_ready_wake_that_resumes_after_the_deadline_still_gets_its_write() {
    let (c, mut peer) = conn_pair_fixed();
    let sh = Arc::clone(&c.sh);
    let sock = sh.sock.get().expect("open");
    fill_raw(&sock);
    drop(sock);
    // The hook owns `peer` and drops it when it has run: this one keeps the connection open.
    let _keep = peer.try_clone().unwrap();
    let result = with_cx(move |cx| {
        let limit = Limit {
            deadline: Some(Instant::now() + Duration::from_millis(1500)),
            timeout: Duration::from_millis(1500),
        };
        let deadline = limit.deadline.unwrap();
        arm_probe::set_hook(move |cell| {
            // Room for far more than a byte.
            peer.set_read_timeout(Some(Duration::from_secs(20)))
                .unwrap();
            let mut got = 0;
            let mut buf = [0u8; 16 * 1024];
            while got < 64 * 1024 {
                got += peer.read(&mut buf).unwrap();
            }
            let began = Instant::now();
            while !cell.is_resolved() {
                assert!(began.elapsed() < Duration::from_secs(20), "no wake");
                std::thread::yield_now();
            }
            while Instant::now() < deadline + Duration::from_millis(100) {
                std::hint::spin_loop();
            }
        });
        let ticket = sh.writes.ticket();
        sh.write_call(cx, ticket, limit, b"x")
            .map_err(|e| variant(&e))
    });
    assert_eq!(result, Ok(()));
}

/// The same for a read.
#[test]
fn a_ready_wake_that_resumes_after_the_deadline_still_gets_its_read_unit() {
    let (c, mut peer) = conn_pair_fixed();
    let sh = Arc::clone(&c.sh);
    let _keep = peer.try_clone().unwrap();
    let result = with_cx(move |cx| {
        let limit = Limit {
            deadline: Some(Instant::now() + Duration::from_millis(1500)),
            timeout: Duration::from_millis(1500),
        };
        let deadline = limit.deadline.unwrap();
        arm_probe::set_hook(move |cell| {
            peer.write_all(b"line\n").unwrap();
            let began = Instant::now();
            while !cell.is_resolved() {
                assert!(began.elapsed() < Duration::from_secs(20), "no wake");
                std::thread::yield_now();
            }
            while Instant::now() < deadline + Duration::from_millis(100) {
                std::hint::spin_loop();
            }
        });
        let ticket = sh.reads.ticket();
        sh.read_call(
            cx,
            ticket,
            limit,
            |r| line_probe(r, "p", MAX_LINE),
            |r| take_line(r, "p", MAX_LINE),
        )
        .map_err(|e| variant(&e))
    });
    assert_eq!(result, Ok(Some("line".to_string())));
}

/// Makes the next successful read or write of `sh` use the burst budget up.
fn nearly_spent(sh: &Shared) {
    sh.burst.reset();
    assert!(!sh.burst.spend(MAX_BURST - 1));
}

/// Waits until the connection has bytes to read. A peer's `write_all` returns once the bytes
/// are in its send buffer, and on loopback (macOS) the first of them can reach this side a
/// moment later: a read that starts before that waits for readiness, which starts the burst
/// count over, and the test would no longer see the budget used up by the first read.
fn until_readable(sh: &Shared) {
    let sock = sh.sock.get().expect("open");
    let deadline = std::time::Instant::now() + Duration::from_secs(10);
    let mut byte = [0u8; 1];
    loop {
        match sock.peek(&mut byte) {
            Ok(n) if n > 0 => return,
            Err(e) if e.kind() == ErrorKind::WouldBlock => {}
            other => panic!("peek: {other:?}"),
        }
        assert!(
            std::time::Instant::now() < deadline,
            "the peer's bytes never arrived"
        );
        std::thread::sleep(Duration::from_millis(1));
    }
}

/// The byte half of the burst budget yields at its call sites: a read and a write that use
/// the bytes up give the thread away once, inside the call. (The counter is the test build's
/// `give_way_probe`; the budget is made nearly spent by hand, so that no timing or buffer size
/// decides whether a burst of a mebibyte happened.)
#[test]
fn the_byte_budget_gives_way_inside_a_read_and_inside_a_write() {
    let (c, mut peer) = conn_pair();
    peer.write_all(&vec![7u8; 100_000]).unwrap();
    let sh = Arc::clone(&c.sh);
    until_readable(&sh);
    let (read, written) = with_cx(move |cx| {
        let before = give_way_probe::calls();
        nearly_spent(&sh);
        let ticket = sh.reads.ticket();
        let got = sh
            .read_call(
                cx,
                ticket,
                Limit::NONE,
                |r| {
                    if r.available().len() >= 100_000 {
                        Probe::Ready
                    } else {
                        Probe::Pending(100_000 - r.available().len())
                    }
                },
                |r| Ok(r.take(100_000)),
            )
            .unwrap();
        let read = (got.len(), give_way_probe::calls() - before);
        let before = give_way_probe::calls();
        nearly_spent(&sh);
        let ticket = sh.writes.ticket();
        sh.write_call(cx, ticket, Limit::NONE, &vec![9u8; 100_000])
            .unwrap();
        (read, give_way_probe::calls() - before)
    });
    assert_eq!(read, (100_000, 1), "the read gave way once");
    assert_eq!(written, 1, "the write gave way once");
    let mut got = vec![0u8; 100_000];
    peer.read_exact(&mut got).unwrap();
    assert!(got.iter().all(|&b| b == 9));
}

/// A close that runs while a read or a write has given the thread away after its burst
/// releases the descriptor before `close` returns: the call holds no reference to the socket
/// while it is away. The hook of `give_way_probe` is the other coroutine: it closes at the
/// moment of the yield, on this thread, and looks at who still holds the socket.
#[test]
fn a_close_during_a_give_way_releases_the_socket_of_a_read_and_of_a_write() {
    for writing in [false, true] {
        let (c, mut peer) = conn_pair();
        let sh = Arc::clone(&c.sh);
        let weak = Arc::downgrade(&sh.sock.get().expect("open"));
        let drain = writing.then(|| {
            let mut peer = peer.try_clone().unwrap();
            std::thread::spawn(move || {
                let mut all = Vec::new();
                peer.read_to_end(&mut all).unwrap();
                all.len()
            })
        });
        if !writing {
            peer.write_all(&vec![7u8; 100_000]).unwrap();
            until_readable(&sh);
        }
        let (outcome, released) = with_cx(move |cx| {
            let released = Arc::new(Mutex::new(None));
            {
                let (sh, weak, released) = (Arc::clone(&sh), weak.clone(), Arc::clone(&released));
                give_way_probe::set_hook(move || {
                    sh.close();
                    *released.lock().unwrap() = Some(weak.strong_count() == 0);
                });
            }
            nearly_spent(&sh);
            let outcome = if writing {
                let ticket = sh.writes.ticket();
                // More than one chunk, so that the loop is still going at the yield.
                sh.write_call(cx, ticket, Limit::NONE, &vec![9u8; SEND_CHUNK + 1000])
            } else {
                let ticket = sh.reads.ticket();
                sh.read_call(
                    cx,
                    ticket,
                    Limit::NONE,
                    |r| {
                        if r.available().len() >= 100_000 {
                            Probe::Ready
                        } else {
                            Probe::Pending(100_000 - r.available().len())
                        }
                    },
                    |r| Ok(r.take(100_000).len()).map(|_| ()),
                )
            }
            .map_err(|e| format!("{e:?}"));
            give_way_probe::clear_hook();
            let released = *released.lock().unwrap();
            (outcome, released)
        });
        let text = outcome.expect_err("the call ends: the connection was closed");
        assert!(text.contains("Closed"), "writing {writing}: {text}");
        if writing {
            assert!(
                text.contains("bytes were sent"),
                "the writer says how much it had sent: {text}"
            );
        }
        assert_eq!(
            released,
            Some(true),
            "writing {writing}: the socket was held while the call was away"
        );
        if let Some(drain) = drain {
            drop(c);
            // The peer got what was sent, cut short, and then the end.
            let got = drain.join().unwrap();
            assert!(got > 0 && got < SEND_CHUNK + 1000, "{got}");
        }
    }
}

/// A peer that has seen the end of the stream: the read returns 0 (and does not wait for it
/// longer than the test's patience), or has not yet: a non-blocking read would block.
fn peer_sees_the_end(peer: &mut TcpStream) -> bool {
    peer.set_nonblocking(false).unwrap();
    peer.set_read_timeout(Some(Duration::from_secs(20)))
        .unwrap();
    matches!(peer.read(&mut [0u8; 1]), Ok(0))
}

fn peer_has_not_seen_the_end(peer: &mut TcpStream) -> bool {
    peer.set_nonblocking(true).unwrap();
    let blocked = matches!(peer.read(&mut [0u8; 1]), Err(e) if e.kind() == ErrorKind::WouldBlock);
    peer.set_nonblocking(false).unwrap();
    blocked
}

/// Shutdowns that are scheduled behind a ticket wait for it, run in the order they were
/// scheduled once it is dropped, and leave the queue empty.
#[test]
fn scheduled_shutdowns_wait_for_the_ticket_ahead_and_leave_the_queue_empty() {
    let (c, mut peer) = conn_pair();
    let sh = Arc::clone(&c.sh);
    let ahead = sh.writes.ticket();
    sh.schedule_shutdown();
    sh.schedule_shutdown();
    assert!(peer_has_not_seen_the_end(&mut peer), "shut before its turn");
    assert!(sh.writes.busy());
    drop(ahead);
    assert!(
        !sh.writes.busy(),
        "both shutdowns ran and passed the turn on"
    );
    assert!(peer_sees_the_end(&mut peer));
}

/// A shutdown that is scheduled on a connection that is closed before its turn comes does
/// nothing, and still passes the turn on.
#[test]
fn a_scheduled_shutdown_on_a_closed_connection_passes_the_turn_on() {
    let (c, _peer) = conn_pair();
    let sh = Arc::clone(&c.sh);
    let ahead = sh.writes.ticket();
    sh.schedule_shutdown();
    sh.close();
    drop(ahead);
    assert!(!sh.writes.busy());
}

/// A connection that goes away with a shutdown scheduled does not leave the queue's cell and
/// the ticket in it to keep each other alive: the cell's ticket holds the queue, and the queue
/// holds the cell. The queue is held by the ticket ahead and by this test, and by no one else
/// once the connection is gone.
#[test]
fn a_connection_dropped_with_a_scheduled_shutdown_leaves_nothing_behind() {
    let (c, _peer) = conn_pair();
    let sh = Arc::clone(&c.sh);
    let turns = Arc::clone(&sh.writes);
    let ahead = sh.writes.ticket();
    sh.schedule_shutdown();
    drop(sh);
    drop(c);
    // `turns` and `ahead`; the scheduled ticket is gone with its cell.
    assert_eq!(Arc::strong_count(&turns), 2);
    drop(ahead);
    assert!(!turns.busy());
    assert_eq!(Arc::strong_count(&turns), 1);
}

/// A TLS peer can send records that carry no data without end (TLS 1.3 session tickets, which
/// rustls takes any number of): a read that is fed them gives the thread to the others every
/// `QUIET_LIMIT` bytes, as a read of plain data does every `MAX_BURST`, instead of keeping it
/// until the data comes. The server here sends 250 tickets (about 13 KB, one record: a rustls
/// client refuses a flight of tickets over 64 KiB) before its data, and the limit of the test
/// build is 4 KiB.
#[cfg(feature = "tls")]
#[test]
fn a_tls_read_fed_records_without_data_gives_way() {
    use rustls::pki_types::pem::PemObject;
    use rustls::pki_types::{CertificateDer, PrivateKeyDer};

    const CA: &str = include_str!("../../tests/tls/ca.pem");
    const CERT: &str = include_str!("../../tests/tls/server.pem");
    const KEY: &str = include_str!("../../tests/tls/server-key.pem");

    let l = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = l.local_addr().unwrap();
    let server = std::thread::spawn(move || {
        let chain = CertificateDer::pem_slice_iter(CERT.as_bytes())
            .collect::<Result<Vec<_>, _>>()
            .unwrap();
        let key = PrivateKeyDer::from_pem_slice(KEY.as_bytes()).unwrap();
        let mut config = rustls::ServerConfig::builder_with_provider(Arc::new(
            rustls::crypto::ring::default_provider(),
        ))
        .with_protocol_versions(&[&rustls::version::TLS13])
        .unwrap()
        .with_no_client_auth()
        .with_single_cert(chain, key)
        .unwrap();
        config.send_tls13_tickets = 250;
        let (tcp, _) = l.accept().unwrap();
        tcp.set_read_timeout(Some(Duration::from_secs(30))).unwrap();
        let conn = rustls::ServerConnection::new(Arc::new(config)).unwrap();
        let mut s = rustls::StreamOwned::new(conn, tcp);
        s.write_all(b"end").unwrap();
        s.conn.send_close_notify();
        s.flush().unwrap();
        // Until the client closes, so that nothing is reset.
        let mut sink = Vec::new();
        let _ = s.sock.read_to_end(&mut sink);
    });
    let tcp = TcpStream::connect(addr).unwrap();
    prepare(&tcp).unwrap();
    let c = Conn::new(tcp);
    let sh = Arc::clone(&c.sh);
    let client = super::tls::Client::new();
    client.add_roots(CA).unwrap();
    let session = client.session("localhost").unwrap();
    let (got, gave_way) = with_cx(move |cx| {
        sh.start_tls(cx, session, true).unwrap();
        let before = give_way_probe::calls();
        let ticket = sh.reads.ticket();
        let got = sh
            .read_call(
                cx,
                ticket,
                Limit::NONE,
                |r| {
                    if r.available().len() >= 3 {
                        Probe::Ready
                    } else {
                        Probe::Pending(3 - r.available().len())
                    }
                },
                |r| Ok(r.take(3)),
            )
            .unwrap();
        let gave_way = give_way_probe::calls() - before;
        sh.close();
        (got, gave_way)
    });
    assert_eq!(got, b"end");
    // About 13 KB of tickets: 3 times at 4 KiB; none at all without the limit.
    assert!(gave_way >= 2, "the read gave way {gave_way} times");
    drop(c);
    server.join().unwrap();
}

// `Recv` is an `unsafe trait`: the reader takes the bytes it says it wrote.
#![allow(unsafe_code)]
use std::io;
use std::mem::MaybeUninit;
use std::net::TcpStream;

use socket2::SockRef;

use colibri_runtime::{Bytes, TypedError};

use crate::bytes::utf8_problem;

use super::error::Kind;

/// The longest line `read_line` accepts, without its end of line.
pub(crate) const MAX_LINE: usize = 1 << 20;

/// The longest delimiter `read_until` takes: the check for a delimiter that straddles the limit
/// costs the square of its length, and no protocol has one near this size.
pub(super) const MAX_DELIM: usize = 1024;

/// The most bytes one `read_exact` buffers.
pub(super) const MAX_EXACT: usize = 1 << 30;

/// The least a `read_exact` buffer grows by while the bytes it waits for are still arriving.
pub(super) const GROW_STEP: usize = 1 << 20;

/// The most one `read` call on the socket is given room for.
pub(super) const READ_STEP: usize = 64 * 1024;

/// What a read of unknown size (a line, `read`) is given room for.
pub(super) const READ_UNKNOWN: usize = 32 * 1024;

/// From this many bytes on, reads hand out the buffer itself instead of a copy of it.
pub(super) const HAND_OUT: usize = 64 * 1024;

/// What was read from the socket and not yet handed to the script.
pub(super) struct Reader {
    pub(super) data: Vec<u8>,
    pub(super) pos: usize,
    /// Bytes after `pos` known to hold no `\n`.
    pub(super) scanned: usize,
    /// What `read_until` scans for: the delimiter of the last such call, and how many bytes after
    /// `pos` hold no start of it (so the next look begins there, not at `pos`).
    pub(super) delim: Vec<u8>,
    pub(super) delim_clear: usize,
    pub(super) eof: bool,
}

/// Where a read gets its bytes from: the socket (`recv` into room that holds nothing yet, so the
/// room is never zero-filled and only the bytes that arrive are ever written), or a test's
/// source.
///
/// # Safety
///
/// An implementation must have written (initialised) the first `n` bytes of `buf` when it
/// returns `Ok(n)` with `n <= buf.len()`: `Reader::read_from` takes those bytes as part of its
/// data without looking. An `n` above `buf.len()` is a bug but not undefined behaviour:
/// `read_from` panics on it in every build, before it uses it. (The trait is private to `net`;
/// its implementations are the socket, the connection, which may be TLS, and the tests' sources.)
pub(super) unsafe trait Recv {
    /// Writes up to `buf.len()` bytes at the start of `buf` and returns how many; the bytes
    /// after those are not touched.
    fn recv(&mut self, buf: &mut [MaybeUninit<u8>]) -> io::Result<usize>;
}

// SAFETY: `SockRef::recv` is `recv(2)`, which writes the bytes it returns the count of.
unsafe impl Recv for &TcpStream {
    fn recv(&mut self, buf: &mut [MaybeUninit<u8>]) -> io::Result<usize> {
        SockRef::from(*self).recv(buf)
    }
}

impl Reader {
    pub(super) fn new() -> Reader {
        Reader {
            data: Vec::new(),
            pos: 0,
            scanned: 0,
            delim: Vec::new(),
            delim_clear: 0,
            eof: false,
        }
    }

    pub(super) fn available(&self) -> &[u8] {
        &self.data[self.pos..]
    }

    /// Hands out the first `n` bytes of what is buffered. A small piece is copied; a big one
    /// is the buffer itself, so that a big `read_exact` never holds the data twice.
    pub(super) fn take(&mut self, n: usize) -> Vec<u8> {
        self.scanned = 0;
        self.delim_clear = 0;
        if n >= HAND_OUT {
            if self.pos > 0 {
                self.data.drain(..self.pos);
                self.pos = 0;
            }
            let rest = self.data.split_off(n);
            return std::mem::replace(&mut self.data, rest);
        }
        let out = self.data[self.pos..self.pos + n].to_vec();
        self.pos += n;
        if self.pos == self.data.len() {
            self.data.clear();
            self.pos = 0;
        } else if self.pos >= HAND_OUT && self.pos * 2 >= self.data.len() {
            self.data.drain(..self.pos);
            self.pos = 0;
        }
        out
    }

    /// How much more room a `read_exact` that waits for `want` more bytes asks for now.
    fn step(&self, want: usize) -> usize {
        want.min(self.data.len().max(GROW_STEP))
    }

    /// How many new bytes `make_room` is about to reserve in `self.data`.
    pub(super) fn room_growth(&self, want: usize) -> usize {
        let chunk = if want == 0 {
            READ_UNKNOWN
        } else {
            want.min(READ_STEP)
        };
        let (len, pos) = if self.pos == self.data.len() {
            (0, 0)
        } else {
            (self.data.len(), self.pos)
        };
        if want > 0 {
            let effective_len = len - pos;
            let spare = self.data.capacity().saturating_sub(effective_len);
            if spare < chunk {
                let step = want.min(effective_len.max(GROW_STEP));
                let additional = want.min(step.saturating_add(chunk));
                return effective_len
                    .saturating_add(additional)
                    .saturating_sub(self.data.capacity());
            }
            0
        } else if self.data.capacity().saturating_sub(len) < chunk {
            chunk.max(self.data.capacity())
        } else {
            0
        }
    }

    /// Makes room for the next read of up to `chunk` bytes. `want` is how many more bytes a
    /// `read_exact` waits for (0 when unknown). The room grows with what has arrived, not with
    /// what is asked for: a peer that announces a gigabyte and sends one byte holds one step of
    /// memory, not a gigabyte. Nothing is reserved while the spare room still takes the next
    /// read; when it does not, the buffer grows by a step as big as everything received so far
    /// (at least one mebibyte) and one read more, never past `want`, so that a request ends with
    /// a capacity of exactly the bytes asked for. The buffer thus stays within about twice the
    /// bytes received plus a step, and the number of reallocations of a read of `n` bytes is
    /// about `log2(n / 1 MiB)` plus a few, whatever the size of the pieces it arrives in.
    pub(super) fn make_room(
        &mut self,
        want: usize,
        chunk: usize,
    ) -> Result<(), std::collections::TryReserveError> {
        if self.pos == self.data.len() {
            self.data.clear();
            self.pos = 0;
        }
        if want > 0 {
            if self.pos > 0 {
                self.data.drain(..self.pos);
                self.pos = 0;
            }
            if self.data.capacity() - self.data.len() < chunk {
                self.data
                    .try_reserve_exact(want.min(self.step(want).saturating_add(chunk)))?;
            }
            Ok(())
        } else {
            self.data.try_reserve(chunk)
        }
    }

    /// Lets go of the buffer when it holds nothing that has not been taken: a read that waits
    /// (and a connection that is idle) holds no memory for reading, resident or virtual. The
    /// next read makes room again, which is an allocation and no write. A buffer that holds
    /// bytes keeps them, with the room it has: they are what a later read goes on from.
    pub(super) fn release(&mut self) {
        if self.pos == self.data.len() {
            self.data = Vec::new();
            self.pos = 0;
        }
    }

    /// The end of one read call (`read`, `read_line`, `read_exact`).
    pub(super) fn end_call(&mut self) {
        self.release();
    }

    /// Reads once from `src` into the room of the buffer: up to one `READ_STEP` (or
    /// `READ_UNKNOWN` when `want` is 0). The room is the spare capacity of `data` itself, handed
    /// to the system as it is (`recv` into uninitialised bytes), so no byte is written but the
    /// ones that arrive: a peer that sends single bytes costs a copy of one byte per read, and
    /// a read that finds nothing touches no page. Gives `Err(bytes)` when memory for that many
    /// cannot be had, and otherwise the result of the read (the number of bytes appended; 0 is
    /// the end of the stream).
    pub(super) fn read_from(
        &mut self,
        src: &mut impl Recv,
        want: usize,
    ) -> Result<io::Result<usize>, usize> {
        let chunk = if want == 0 {
            READ_UNKNOWN
        } else {
            want.min(READ_STEP)
        };
        self.make_room(want, chunk)
            .map_err(|_| self.step(want).saturating_add(chunk).min(want.max(chunk)))?;
        let room = &mut self.data.spare_capacity_mut()[..chunk];
        Ok(match src.recv(room) {
            Ok(n) => {
                assert!(
                    n <= chunk,
                    "a read returned more bytes than the room it was given"
                );
                // SAFETY: `recv` wrote the first `n` bytes of `room`, which is the spare
                // capacity of `data` after its `len` bytes, and `n <= chunk` is within it.
                unsafe { self.data.set_len(self.data.len() + n) };
                Ok(n)
            }
            Err(e) => Err(e),
        })
    }
}

/// Whether a read has what it needs.
pub(super) enum Probe {
    /// Not yet; it needs this many more bytes at least (0 when that is unknown).
    Pending(usize),
    Ready,
    Failed(TypedError),
}

/// "1 byte", "2 bytes".
pub(super) fn count_of_bytes(n: usize) -> String {
    if n == 1 {
        "1 byte".to_string()
    } else {
        format!("{n} bytes")
    }
}

pub(super) fn bad_count(this: &str, what: &str, n: i64) -> TypedError {
    Kind::Other.error(format!(
        "cannot {what} `{this}`: {n} is not a number of bytes (use 0 or more)"
    ))
}

fn text_of(line: Vec<u8>, peer: &str) -> Result<String, TypedError> {
    String::from_utf8(line).map_err(|e| {
        Kind::InvalidData.error(format!(
            "cannot read a line from `{peer}`: the line is not valid UTF-8 ({}); the line has been taken off the stream (read data that is not text with `read` or `read_exact`, not `read_line`)",
            utf8_problem(&e.utf8_error())
        ))
    })
}

/// Where the next line is in the buffer.
enum Line {
    /// Its end is not there yet.
    More,
    /// The stream ended after the last line.
    End,
    /// The stream ended inside a last line of this many bytes, which has no end of line.
    Tail(usize),
    /// A line of `content` bytes without its end of line; `consumed` bytes with it.
    Full { content: usize, consumed: usize },
}

/// Looks for the next line in the buffer. A line may be `limit` bytes long, not counting its
/// `\n` or `\r\n`.
fn find_line(r: &mut Reader, peer: &str, limit: usize) -> Result<Line, TypedError> {
    let start = r.pos;
    let from = start + r.scanned;
    if let Some(at) = r.data[from..].iter().position(|&b| b == b'\n') {
        let end = from + at;
        let mut content = end - start;
        if content > 0 && r.data[end - 1] == b'\r' {
            content -= 1;
        }
        if content > limit {
            return Err(too_long(peer, limit));
        }
        return Ok(Line::Full {
            content,
            consumed: end + 1 - start,
        });
    }
    let pending = r.data.len() - start;
    r.scanned = pending;
    if r.eof {
        if pending == 0 {
            return Ok(Line::End);
        }
        if pending > limit {
            return Err(too_long(peer, limit));
        }
        return Ok(Line::Tail(pending));
    }
    // A line of exactly `limit` bytes may be waiting for its `\n` behind a `\r`.
    if pending > limit + 1 || (pending == limit + 1 && r.data.last() != Some(&b'\r')) {
        return Err(too_long(peer, limit));
    }
    Ok(Line::More)
}

fn too_long(peer: &str, limit: usize) -> TypedError {
    Kind::LineTooLong.error(format!(
        "cannot read a line from `{peer}`: it is longer than {limit} bytes without an end of line (close the connection, raise the limit with `set_line_limit`, or read the data with `read`)"
    ))
}

/// How much a read for a line or a delimited piece asks for: no more than can still matter, so
/// that a peer cannot make a call read past the limit and the end of the line (or the delimiter)
/// by a whole read. `bound` is that many bytes, and the read is for what is left to the larger of
/// it and `READ_UNKNOWN` less what is `pending`: a tight limit does not make the reads smaller
/// than the usual ones (a call near its limit would otherwise cost a system call for each record
/// of a stream of short ones). From the size of an ordinary read up the answer is 0 ("unknown":
/// the usual read of `READ_UNKNOWN` bytes), so a limit of a mebibyte reads as before until it is
/// nearly reached; below that it is the exact number (at least 1).
fn want_within(bound: usize, pending: usize) -> usize {
    let room = bound.max(READ_UNKNOWN).saturating_sub(pending);
    if room >= READ_UNKNOWN { 0 } else { room.max(1) }
}

pub(super) fn line_probe(r: &mut Reader, peer: &str, limit: usize) -> Probe {
    match find_line(r, peer, limit) {
        // A line of `limit` bytes with `\r\n` is the longest that can still be taken: with two
        // bytes more and no end the call fails.
        Ok(Line::More) => Probe::Pending(want_within(limit + 2, r.available().len())),
        Ok(_) => Probe::Ready,
        Err(e) => Probe::Failed(e),
    }
}

pub(super) fn take_line(
    r: &mut Reader,
    peer: &str,
    limit: usize,
) -> Result<Option<String>, TypedError> {
    match find_line(r, peer, limit)? {
        Line::Full { content, consumed } => {
            let mut line = r.take(consumed);
            line.truncate(content);
            text_of(line, peer).map(Some)
        }
        Line::End => Ok(None),
        Line::Tail(n) => text_of(r.take(n), peer).map(Some),
        Line::More => Err(Kind::Other.error(format!(
            "cannot read a line from `{peer}`: the buffered line is gone (a bug in `net`)"
        ))),
    }
}

/// Where the next `delim` is in the buffer (see `find_delim`).
enum Found {
    /// Its end is not there yet.
    More,
    /// The stream ended with nothing pending.
    End,
    /// The stream ended after this many bytes without the delimiter.
    Tail(usize),
    /// `content` bytes before the delimiter; `consumed` bytes with it.
    Full { content: usize, consumed: usize },
}

/// Looks for the next `delim` in the buffer, at a start no later than `max` bytes after the
/// first unread byte (`max` counts the bytes before the delimiter). Only the bytes that arrived
/// since the last look are scanned, backing up by the length of the delimiter less one (`r.delim`
/// and `r.delim_clear` say what the last look covered).
///
/// It is `LineTooLong` as soon as the bytes can no longer be followed by a delimiter that starts
/// within `max`: a match that starts after it, or `max + 1` bytes of which no tail is the
/// beginning of the delimiter (a delimiter of one byte: the first byte past `max`). A tail that
/// still is the beginning of the delimiter waits for the rest of it, which is how a delimiter
/// that straddles the limit is found.
fn find_delim(r: &mut Reader, delim: &[u8], max: usize, peer: &str) -> Result<Found, TypedError> {
    if r.delim != delim {
        r.delim = delim.to_vec();
        r.delim_clear = 0;
    }
    let dl = delim.len();
    let start = r.pos;
    let from = start + r.delim_clear;
    if let Some(at) = memchr::memmem::find(&r.data[from..], delim) {
        let content = r.delim_clear + at;
        if content > max {
            return Err(too_long_until(peer, max));
        }
        return Ok(Found::Full {
            content,
            consumed: content + dl,
        });
    }
    let pending = r.data.len() - start;
    r.delim_clear = r.delim_clear.max(pending.saturating_sub(dl - 1));
    if r.eof {
        if pending == 0 {
            return Ok(Found::End);
        }
        if pending > max {
            return Err(too_long_until(peer, max));
        }
        return Ok(Found::Tail(pending));
    }
    if pending > max {
        // A start in `pending - dl + 1 ..= max` whose bytes so far are the beginning of `delim`
        // may still be completed.
        let lowest = (pending + 1).saturating_sub(dl);
        let open = (lowest..=max).any(|s| {
            let tail = &r.data[start + s..start + pending];
            delim.starts_with(tail)
        });
        if !open {
            return Err(too_long_until(peer, max));
        }
    }
    Ok(Found::More)
}

fn too_long_until(peer: &str, max: usize) -> TypedError {
    Kind::LineTooLong.error(format!(
        "cannot read from `{peer}`: more than {max} bytes without the delimiter (close the connection, or raise the limit given to `read_until`)"
    ))
}

pub(super) fn delim_probe(r: &mut Reader, delim: &[u8], max: usize, peer: &str) -> Probe {
    match find_delim(r, delim, max, peer) {
        // `max + delim.len()` pending bytes without a delimiter are too long whatever follows.
        Ok(Found::More) => Probe::Pending(want_within(max + delim.len(), r.available().len())),
        Ok(Found::Tail(have)) => Probe::Failed(Kind::UnexpectedEnd.error(format!(
            "cannot read from `{peer}`: the stream ended after {have} bytes without the delimiter ({})",
            if have == 1 {
                "the 1 byte stays readable with `read`".to_string()
            } else {
                format!("the {have} bytes stay readable with `read`")
            }
        ))),
        Ok(_) => Probe::Ready,
        Err(e) => Probe::Failed(e),
    }
}

pub(super) fn take_until(
    r: &mut Reader,
    delim: &[u8],
    max: usize,
    peer: &str,
) -> Result<Option<Bytes>, TypedError> {
    match find_delim(r, delim, max, peer)? {
        Found::Full { content, consumed } => {
            let mut piece = r.take(consumed);
            piece.truncate(content);
            Ok(Some(Bytes(piece)))
        }
        Found::End => Ok(None),
        Found::Tail(_) | Found::More => Err(Kind::Other.error(format!(
            "cannot read from `{peer}`: the buffered data is gone (a bug in `net`)"
        ))),
    }
}

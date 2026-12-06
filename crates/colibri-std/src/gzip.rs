//! `gzip`: RFC 1952 compression of `Bytes` and of files.
//!
//! - `compress(data) -> Bytes` and `compress_level(data, level) -> Result[Bytes]` (level 0, no
//!   compression, to 9; `compress` uses 6). The header carries no time and no file name, so the
//!   same bytes always give the same output.
//! - `decompress(data) -> Result[Bytes]` and `decompress_up_to(data, max_bytes)`: a gzip
//!   stream, or several one after the other (as `cat a.gz b.gz` makes), checked against their
//!   CRC-32 and length. The output may be at most `max_bytes` long (256 MiB for `decompress`):
//!   a stream that would make more is `gzip.Error.TooLarge`, and it is stopped as soon as it
//!   does, so a small file that expands to gigabytes (a "decompression bomb") costs memory up to
//!   the limit and no more.
//! - `compress_file(from, to)`, `decompress_file(from, to)` and `decompress_file_up_to(from, to,
//!   max_bytes)` read and write files, and need the `fs` capability. Both ends are held in memory
//!   while the work is done; `to` is written only when the work succeeded. A file that cannot be
//!   read or written is `gzip.Error.NotFound`, `PermissionDenied` or `Other`.
//! - The output is made as it grows under the program's memory limit, which ends the work when it
//!   is reached. Zero bytes after the last member (padding) are accepted; the header checksum
//!   (`FHCRC`) is checked when there is one.

use colibri_runtime::{Bytes, Cap, Ctx, Error, TypedError, Vm};

use crate::deflate::{DEFAULT_LIMIT, InflateError, Inflater, crc32, deflate};
use crate::errors::error_kind;
use crate::{needs, plain};

error_kind!(
    "gzip",
    /// Why a gzip call failed (`gzip.Error.TooLarge`).
    Kind {
        /// The data is not gzip, or is damaged or cut short.
        Invalid,
        /// The decompressed data would be longer than the limit.
        TooLarge,
        /// A level outside 0 to 9, or a negative limit.
        Argument,
        /// A file to read or write is not there.
        NotFound,
        /// A file may not be read or written.
        PermissionDenied,
        /// Any other failure to read or write a file.
        Other,
    }
);

const LEVEL: u8 = 6;

fn level_arg(level: i64) -> Result<u8, TypedError> {
    u8::try_from(level).ok().filter(|l| *l <= 9).ok_or_else(|| {
        Kind::Argument.error(format!("gzip: the level is {level}, it must be 0 to 9"))
    })
}

fn limit_arg(max: i64) -> Result<u64, TypedError> {
    u64::try_from(max).map_err(|_| {
        Kind::Argument.error(format!("gzip: the limit is {max}, it cannot be negative"))
    })
}

pub(crate) fn compress(data: &[u8], level: u8) -> Vec<u8> {
    let body = deflate(data, level);
    let mut out = Vec::with_capacity(body.len() + 18);
    // Magic, deflate, no flags, no time, the extra flags for the best and the fastest level,
    // and "unknown" for the operating system.
    let xfl = match level {
        9 => 2,
        0 | 1 => 4,
        _ => 0,
    };
    out.extend_from_slice(&[0x1f, 0x8b, 8, 0, 0, 0, 0, 0, xfl, 255]);
    out.extend_from_slice(&body);
    out.extend_from_slice(&crc32(0, data).to_le_bytes());
    out.extend_from_slice(&(data.len() as u32).to_le_bytes());
    out
}

fn invalid(what: &str) -> TypedError {
    Kind::Invalid.error(format!("gzip: not valid gzip data: {what}"))
}

fn too_large(limit: u64) -> TypedError {
    Kind::TooLarge.error(format!(
        "gzip: the data is longer than {limit} bytes once decompressed (raise the limit with `decompress_up_to` if that is expected)"
    ))
}

/// The header of a member: the bytes it takes.
fn header_len(data: &[u8]) -> Result<usize, TypedError> {
    if data.len() < 2 || data[0] != 0x1f || data[1] != 0x8b {
        return Err(invalid("it does not start with the gzip signature"));
    }
    if data.len() < 10 {
        return Err(invalid("the header is cut short"));
    }
    if data[2] != 8 {
        return Err(invalid("the compression method is not deflate"));
    }
    let flags = data[3];
    if flags & 0xE0 != 0 {
        return Err(invalid("the header sets flags that gzip does not define"));
    }
    let mut at = 10;
    let cut = || invalid("the header is cut short");
    if flags & 4 != 0 {
        let len = data.get(at..at + 2).ok_or_else(cut)?;
        at += 2 + u16::from_le_bytes([len[0], len[1]]) as usize;
    }
    for flag in [8, 16] {
        if flags & flag != 0 {
            let end = data
                .get(at..)
                .and_then(|rest| rest.iter().position(|b| *b == 0))
                .ok_or_else(cut)?;
            at += end + 1;
        }
    }
    if flags & 2 != 0 {
        let stored = data.get(at..at + 2).ok_or_else(cut)?;
        let want = u16::from_le_bytes([stored[0], stored[1]]);
        if want != crc32(0, &data[..at]) as u16 {
            return Err(invalid("the header checksum does not match"));
        }
        at += 2;
    }
    if at > data.len() {
        return Err(cut());
    }
    Ok(at)
}

/// Decompresses every member of `data` into one buffer. `reserve` is asked for the memory the
/// buffer is about to need (see [`Inflater::run`]).
pub(crate) fn decompress(
    data: &[u8],
    limit: u64,
    reserve: &mut dyn FnMut(usize),
) -> Result<Vec<u8>, TypedError> {
    if data.is_empty() {
        return Err(invalid("there is no data"));
    }
    let mut out: Vec<u8> = Vec::new();
    let mut inflater = Inflater::new();
    let mut rest = data;
    let mut members = 0;
    while !rest.is_empty() {
        // Zero padding after the last member is what `gzip` accepts, whatever that member held
        // (it may be empty). Padding with no member before it is not a file.
        if members > 0 && rest.iter().all(|b| *b == 0) {
            break;
        }
        members += 1;
        let start = header_len(rest)?;
        let before = out.len();
        let used = inflater
            .run(&rest[start..], &mut out, limit, reserve)
            .map_err(|e| match e {
                InflateError::TooLarge => too_large(limit),
                InflateError::Corrupt => invalid("the compressed data is damaged or cut short"),
            })?;
        let trailer = start + used;
        let Some(tail) = rest.get(trailer..trailer + 8) else {
            return Err(invalid("the checksum at the end is missing"));
        };
        let crc = u32::from_le_bytes([tail[0], tail[1], tail[2], tail[3]]);
        let size = u32::from_le_bytes([tail[4], tail[5], tail[6], tail[7]]);
        let body = &out[before..];
        if crc != crc32(0, body) {
            return Err(invalid("the checksum does not match (the data is damaged)"));
        }
        if size != body.len() as u32 {
            return Err(invalid("the length does not match (the data is damaged)"));
        }
        rest = &rest[trailer + 8..];
    }
    Ok(out)
}

/// A file that could not be read or written, worded as `fs` words it.
fn io_error(action: &str, path: &str, e: &std::io::Error) -> TypedError {
    let kind = match e.kind() {
        std::io::ErrorKind::NotFound => Kind::NotFound,
        std::io::ErrorKind::PermissionDenied => Kind::PermissionDenied,
        _ => Kind::Other,
    };
    kind.error(crate::fs::fail(action, path, e).message().to_string())
}

fn read_file(cx: &mut Ctx, path: &str) -> Result<Vec<u8>, TypedError> {
    crate::fs::reserve_file(cx, path);
    std::fs::read(path).map_err(|e| io_error("read", path, &e))
}

fn write_file(path: &str, data: &[u8]) -> Result<(), TypedError> {
    std::fs::write(path, data).map_err(|e| io_error("write", path, &e))
}

pub(crate) fn register(vm: &mut Vm) -> Result<(), Error> {
    Kind::declare(vm)?;
    let mut m = vm.std_module("gzip");
    plain(
        m.register_fn_named(
            "compress",
            ["data", "level"],
            |cx: &mut Ctx, data: Bytes, level: i64| {
                let level =
                    level_arg(level).unwrap_or_else(|e| cx.raise(e.message().to_string()));
                Bytes(compress(&data, level))
            },
        )?
        .default("level", i64::from(LEVEL)),
    )?;
    plain(m.register_fn_named(
        "compress_level",
        ["data", "level"],
        |data: Bytes, level: i64| Ok::<_, TypedError>(Bytes(compress(&data, level_arg(level)?))),
    ))?;
    plain(
        m.register_fn_named(
            "decompress",
            ["data", "max_bytes"],
            |cx: &mut Ctx, data: Bytes, max: i64| {
                decompress(&data, limit_arg(max)?, &mut |n| cx.reserve_memory(n)).map(Bytes)
            },
        )?
        .default("max_bytes", DEFAULT_LIMIT as i64),
    )?;
    plain(m.register_fn_named(
        "decompress_up_to",
        ["data", "max_bytes"],
        |cx: &mut Ctx, data: Bytes, max: i64| {
            decompress(&data, limit_arg(max)?, &mut |n| cx.reserve_memory(n)).map(Bytes)
        },
    ))?;
    needs(
        Cap::Fs,
        m.register_fn_named(
            "compress_file",
            ["from", "to"],
            |cx: &mut Ctx, from: String, to: String| {
                let data = read_file(cx, &from)?;
                write_file(&to, &compress(&data, LEVEL))
            },
        ),
    )?;
    needs(
        Cap::Fs,
        m.register_fn_named(
            "decompress_file",
            ["from", "to", "max_bytes"],
            |cx: &mut Ctx, from: String, to: String, max: i64| {
                let limit = limit_arg(max)?;
                let data = read_file(cx, &from)?;
                write_file(
                    &to,
                    &decompress(&data, limit, &mut |n| cx.reserve_memory(n))?,
                )
            },
        )?
        .default("max_bytes", DEFAULT_LIMIT as i64),
    )?;
    needs(
        Cap::Fs,
        m.register_fn_named(
            "decompress_file_up_to",
            ["from", "to", "max_bytes"],
            |cx: &mut Ctx, from: String, to: String, max: i64| {
                let limit = limit_arg(max)?;
                let data = read_file(cx, &from)?;
                write_file(
                    &to,
                    &decompress(&data, limit, &mut |n| cx.reserve_memory(n))?,
                )
            },
        ),
    )?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn round_trips_at_every_level() {
        let data = b"the quick brown fox ".repeat(500);
        for level in 0..=9 {
            let packed = compress(&data, level);
            assert_eq!(&packed[..3], &[0x1f, 0x8b, 8]);
            assert_eq!(
                decompress(&packed, u64::MAX, &mut |_| {}).unwrap(),
                data,
                "level {level}"
            );
        }
        assert_eq!(decompress(&compress(b"", 6), 10, &mut |_| {}).unwrap(), b"");
    }

    #[test]
    fn a_system_gzip_stream_is_read() {
        // `printf 'hello\n' | gzip -n`
        let packed = [
            0x1f, 0x8b, 8, 0, 0, 0, 0, 0, 0, 3, 0xcb, 0x48, 0xcd, 0xc9, 0xc9, 0xe7, 2, 0, 0x20,
            0x30, 0x3a, 0x36, 6, 0, 0, 0,
        ];
        assert_eq!(decompress(&packed, 100, &mut |_| {}).unwrap(), b"hello\n");
        // A header with a name and a comment.
        let mut named = vec![0x1f, 0x8b, 8, 8 | 16, 0, 0, 0, 0, 0, 3];
        named.extend_from_slice(b"name\0note\0");
        named.extend_from_slice(&packed[10..]);
        assert_eq!(decompress(&named, 100, &mut |_| {}).unwrap(), b"hello\n");
    }

    #[test]
    fn members_one_after_the_other_are_joined() {
        let mut both = compress(b"one ", 6);
        both.extend(compress(b"two", 6));
        assert_eq!(decompress(&both, 100, &mut |_| {}).unwrap(), b"one two");
        // The limit counts all of them.
        assert!(decompress(&both, 6, &mut |_| {}).is_err());
    }

    #[test]
    fn damage_is_found() {
        let good = compress(b"some data to damage, some data", 6);
        let at = |i: usize, f: fn(u8) -> u8| {
            let mut bad = good.clone();
            bad[i] = f(bad[i]);
            bad
        };
        let n = good.len();
        assert!(
            decompress(&at(n - 8, |b| b ^ 1), 1000, &mut |_| {}).is_err(),
            "crc"
        );
        assert!(
            decompress(&at(n - 4, |b| b ^ 1), 1000, &mut |_| {}).is_err(),
            "length"
        );
        assert!(
            decompress(&good[..n - 3], 1000, &mut |_| {}).is_err(),
            "cut"
        );
        assert!(
            decompress(&good[..5], 1000, &mut |_| {}).is_err(),
            "cut header"
        );
        assert!(
            decompress(&at(0, |_| 0), 1000, &mut |_| {}).is_err(),
            "magic"
        );
        assert!(decompress(&[], 1000, &mut |_| {}).is_err(), "empty");
        let mut trailing = good.clone();
        trailing.extend_from_slice(b"junk");
        assert!(
            decompress(&trailing, 1000, &mut |_| {}).is_err(),
            "trailing junk"
        );
    }

    #[test]
    fn zero_padding_is_accepted_and_the_header_checksum_is_checked() {
        let mut padded = compress(b"data", 6);
        padded.extend_from_slice(&[0; 512]);
        assert_eq!(decompress(&padded, 100, &mut |_| {}).unwrap(), b"data");
        // The member may be empty: the padding after it is still padding.
        let mut empty = compress(b"", 6);
        assert_eq!(decompress(&empty, 100, &mut |_| {}).unwrap(), b"");
        empty.extend_from_slice(&[0; 512]);
        assert_eq!(decompress(&empty, 100, &mut |_| {}).unwrap(), b"");
        let mut two = compress(b"", 6);
        two.extend_from_slice(&compress(b"x", 6));
        two.extend_from_slice(&[0; 3]);
        assert_eq!(decompress(&two, 100, &mut |_| {}).unwrap(), b"x");
        // Padding alone is not a file.
        assert!(decompress(&[0; 20], 100, &mut |_| {}).is_err());
        // A header with FHCRC: the low 16 bits of the CRC-32 of the header before it.
        let packed = compress(b"data", 6);
        let mut header = packed[..10].to_vec();
        header[3] = 2;
        let crc = crc32(0, &header) as u16;
        let mut with = header.clone();
        with.extend_from_slice(&crc.to_le_bytes());
        with.extend_from_slice(&packed[10..]);
        assert_eq!(decompress(&with, 100, &mut |_| {}).unwrap(), b"data");
        with[10] ^= 1;
        assert!(decompress(&with, 100, &mut |_| {}).is_err());
    }
}

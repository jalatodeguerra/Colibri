//! What `gzip` and `zip` share: raw deflate in and out of memory with a limit on the output,
//! and the CRC-32 both formats check.

use miniz_oxide::deflate::compress_to_vec;
use miniz_oxide::inflate::stream::{InflateState, inflate};
use miniz_oxide::{DataFormat, MZError, MZFlush, MZStatus};

/// What the output of a decompression may be at most when the script gives no limit: 256 MiB.
pub(crate) const DEFAULT_LIMIT: u64 = 256 * 1024 * 1024;

/// Why raw deflate data could not be read.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum InflateError {
    /// The data is not valid deflate, or ends too soon.
    Corrupt,
    /// The output would be longer than the limit.
    TooLarge,
}

/// The CRC-32 (IEEE, the one of gzip, zip and PNG) of `data`, continuing from `crc` (0 to start).
pub(crate) fn crc32(crc: u32, data: &[u8]) -> u32 {
    const TABLE: [u32; 256] = {
        let mut table = [0u32; 256];
        let mut i = 0;
        while i < 256 {
            let mut c = i as u32;
            let mut k = 0;
            while k < 8 {
                c = if c & 1 != 0 {
                    0xEDB8_8320 ^ (c >> 1)
                } else {
                    c >> 1
                };
                k += 1;
            }
            table[i] = c;
            i += 1;
        }
        table
    };
    let mut c = !crc;
    for &b in data {
        c = TABLE[((c ^ b as u32) & 0xFF) as usize] ^ (c >> 8);
    }
    !c
}

/// Compresses `data` as one raw deflate stream. `level` is 0 (stored) to 9.
pub(crate) fn deflate(data: &[u8], level: u8) -> Vec<u8> {
    compress_to_vec(data, level)
}

/// A raw deflate decompressor that can be used for one stream after another (the members of a
/// gzip file): its state and its work buffer are made once.
pub(crate) struct Inflater {
    state: Box<InflateState>,
    chunk: Vec<u8>,
}

impl Inflater {
    pub(crate) fn new() -> Inflater {
        Inflater {
            state: InflateState::new_boxed(DataFormat::Raw),
            chunk: vec![0u8; 64 * 1024],
        }
    }

    /// Decompresses one raw deflate stream at the start of `input`, which may be followed by
    /// more data, and appends the output to `out`. Gives the number of input bytes the stream
    /// took. `out` never grows past `limit` bytes in all: a stream that would make more is
    /// `TooLarge` as soon as it does, not after it has been made. `reserve` is told what the
    /// buffer is about to need (twice its length, as an estimate of the whole allocation)
    /// before each growth, so that a memory limit can end the work before the memory is taken.
    pub(crate) fn run(
        &mut self,
        input: &[u8],
        out: &mut Vec<u8>,
        limit: u64,
        reserve: &mut dyn FnMut(usize),
    ) -> Result<usize, InflateError> {
        self.state.reset(DataFormat::Raw);
        let mut at = 0usize;
        loop {
            let step = inflate(
                &mut self.state,
                &input[at..],
                &mut self.chunk,
                MZFlush::None,
            );
            at += step.bytes_consumed;
            let new_len = out.len() + step.bytes_written;
            if new_len as u64 > limit {
                return Err(InflateError::TooLarge);
            }
            if new_len > out.capacity() {
                reserve(new_len.saturating_mul(2));
            }
            out.extend_from_slice(&self.chunk[..step.bytes_written]);
            match step.status {
                Ok(MZStatus::StreamEnd) => return Ok(at),
                Ok(_) => {
                    if step.bytes_consumed == 0 && step.bytes_written == 0 {
                        return Err(InflateError::Corrupt);
                    }
                }
                // No progress (the input ended in the middle of the stream) or damage.
                Err(MZError::Buf) | Err(_) => return Err(InflateError::Corrupt),
            }
        }
    }
}

/// [`Inflater::run`] for one stream, with no memory limit to ask: gives the output and the
/// input bytes taken.
#[cfg(test)]
pub(crate) fn inflate_prefix(input: &[u8], limit: u64) -> Result<(Vec<u8>, usize), InflateError> {
    let mut out = Vec::new();
    let used = Inflater::new().run(input, &mut out, limit, &mut |_| {})?;
    Ok((out, used))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn crc32_matches_the_known_check_value() {
        assert_eq!(crc32(0, b"123456789"), 0xCBF4_3926);
        assert_eq!(crc32(0, b""), 0);
        // Continuing a checksum gives the checksum of the whole.
        assert_eq!(crc32(crc32(0, b"1234"), b"56789"), 0xCBF4_3926);
    }

    #[test]
    fn deflate_round_trips_and_reports_where_the_stream_ends() {
        let data: Vec<u8> = (0..100_000u32).map(|i| (i % 251) as u8).collect();
        for level in [0, 1, 6, 9] {
            let mut packed = deflate(&data, level);
            let len = packed.len();
            packed.extend_from_slice(b"trailer");
            let (back, used) = inflate_prefix(&packed, u64::MAX).unwrap();
            assert_eq!(back, data, "level {level}");
            assert_eq!(used, len, "level {level}");
        }
    }

    #[test]
    fn the_limit_stops_a_stream_that_grows_too_big() {
        let packed = deflate(&vec![0u8; 10_000_000], 6);
        assert!(packed.len() < 20_000);
        assert_eq!(
            inflate_prefix(&packed, 1_000_000).unwrap_err(),
            InflateError::TooLarge
        );
        assert!(inflate_prefix(&packed, 10_000_000).is_ok());
    }

    #[test]
    fn broken_and_cut_streams_are_corrupt() {
        let packed = deflate(b"hello hello hello hello", 6);
        assert_eq!(
            inflate_prefix(&packed[..packed.len() - 2], u64::MAX).unwrap_err(),
            InflateError::Corrupt
        );
        assert_eq!(
            inflate_prefix(&[0xFF, 0xFF, 0xFF], u64::MAX).unwrap_err(),
            InflateError::Corrupt
        );
        assert_eq!(
            inflate_prefix(&[], u64::MAX).unwrap_err(),
            InflateError::Corrupt
        );
    }
}

//! A gzip reader (RFC 1952 around RFC 1951 "deflate"), for the one place the tool needs it: the
//! web runner is embedded in `colibri` compressed, because the raw 3.6 MB would carry the tool
//! over its 20.5 MB size gate, and `colibri build --web` writes it out again as `colibri.wasm`.
//! The release pipeline compresses it with `gzip -9n`.

/// The longest unpacked output accepted from a gzip stream (the runner is a few megabytes).
const MAX_UNPACKED: usize = 256 * 1024 * 1024;

/// Whether `bytes` start like a gzip file.
pub fn is_gzip(bytes: &[u8]) -> bool {
    bytes.starts_with(&[0x1f, 0x8b])
}

/// The bytes a gzip file holds, or what is wrong with it.
pub fn gunzip(data: &[u8]) -> Result<Vec<u8>, String> {
    let bad = |what: &str| format!("not valid gzip data: {what}");
    if data.len() < 18 || !is_gzip(data) {
        return Err(bad("the header is missing"));
    }
    if data[2] != 8 {
        return Err(bad("the method is not deflate"));
    }
    let flags = data[3];
    if flags & 0xe0 != 0 {
        return Err(bad("reserved flags are set"));
    }
    let mut at = 10;
    if flags & 4 != 0 {
        let len = data
            .get(at..at + 2)
            .map(|b| usize::from(u16::from_le_bytes([b[0], b[1]])))
            .ok_or_else(|| bad("cut short in the header"))?;
        at += 2 + len;
    }
    for flag in [8, 16] {
        if flags & flag != 0 {
            let end = data
                .get(at..)
                .and_then(|rest| rest.iter().position(|&b| b == 0))
                .ok_or_else(|| bad("cut short in the header"))?;
            at += end + 1;
        }
    }
    if flags & 2 != 0 {
        let stored = data
            .get(at..at + 2)
            .ok_or_else(|| bad("cut short in the header"))?;
        let want = u16::from_le_bytes([stored[0], stored[1]]);
        if want != crc32(&data[..at]) as u16 {
            return Err(bad("the header check sum does not match"));
        }
        at += 2;
    }
    if data.len() < at + 8 {
        return Err(bad("cut short"));
    }
    let deflate_slice = &data[at..data.len() - 8];
    let trailer = &data[data.len() - 8..];
    let want_crc = u32::from_le_bytes([trailer[0], trailer[1], trailer[2], trailer[3]]);
    let want_len = u32::from_le_bytes([trailer[4], trailer[5], trailer[6], trailer[7]]);

    // Never pre-allocate from the untrusted trailer `ISIZE`; decompress under `MAX_UNPACKED` and
    // verify `ISIZE` and `CRC32` afterwards.
    let out = miniz_oxide::inflate::decompress_to_vec_with_limit(deflate_slice, MAX_UNPACKED)
        .map_err(|e| bad(&format!("{e}")))?;
    if out.len() as u64 != u64::from(want_len) {
        return Err(bad("its size does not match the size in the trailer"));
    }
    if crc32(&out) != want_crc {
        return Err(bad("its check sum does not match"));
    }
    Ok(out)
}

/// The CRC-32 of the gzip trailer (the reflected polynomial `0xedb88320`).
fn crc32(bytes: &[u8]) -> u32 {
    let mut table = [0u32; 256];
    for (n, slot) in table.iter_mut().enumerate() {
        let mut c = n as u32;
        for _ in 0..8 {
            c = if c & 1 != 0 {
                0xedb8_8320 ^ (c >> 1)
            } else {
                c >> 1
            };
        }
        *slot = c;
    }
    !bytes.iter().fold(!0u32, |crc, &b| {
        table[((crc ^ u32::from(b)) & 0xff) as usize] ^ (crc >> 8)
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    const FIXED_TEXT: &str = "hello hello hello hello\n";

    include!("inflate_vectors.rs");

    fn gzip_encode(raw: &[u8]) -> Vec<u8> {
        let compressed = miniz_oxide::deflate::compress_to_vec(raw, 6);
        let mut out = Vec::with_capacity(10 + compressed.len() + 8);
        out.extend_from_slice(&[0x1f, 0x8b, 0x08, 0x00, 0, 0, 0, 0, 0, 0x03]);
        out.extend_from_slice(&compressed);
        out.extend_from_slice(&crc32(raw).to_le_bytes());
        out.extend_from_slice(&(raw.len() as u32).to_le_bytes());
        out
    }

    #[test]
    fn a_stored_block_is_copied() {
        assert_eq!(gunzip(STORED).unwrap(), b"abcde");
    }

    #[test]
    fn a_fixed_huffman_block_with_a_match_is_decoded() {
        assert_eq!(gunzip(FIXED).unwrap(), FIXED_TEXT.as_bytes());
    }

    #[test]
    fn dynamic_huffman_blocks_are_decoded() {
        assert_eq!(gunzip(DYNAMIC).unwrap(), dynamic_text());
    }

    #[test]
    fn valid_gzip_roundtrips() {
        for payload in [
            b"".as_slice(),
            b"hello world",
            &dynamic_text(),
            &b"repeat me! ".repeat(1000),
        ] {
            let gz = gzip_encode(payload);
            assert_eq!(gunzip(&gz).unwrap(), payload);
        }
    }

    #[test]
    fn the_crc_32_is_the_standard_one() {
        assert_eq!(crc32(b"123456789"), 0xcbf4_3926);
        assert_eq!(crc32(b""), 0);
    }

    #[test]
    fn data_that_is_cut_short_or_changed_is_an_error_and_never_a_panic() {
        for whole in [FIXED, STORED, DYNAMIC] {
            for cut in 0..whole.len() {
                assert!(gunzip(&whole[..cut]).is_err(), "cut at {cut}");
            }
            // Any one byte changed after the header is caught by the codes or the check sum.
            for at in 10..whole.len() {
                let mut changed = whole.to_vec();
                changed[at] ^= 0x55;
                assert!(gunzip(&changed).is_err(), "byte {at} changed");
            }
        }
    }

    #[test]
    fn a_wrong_check_sum_or_size_or_trailing_data_is_refused() {
        let mut bad = FIXED.to_vec();
        let n = bad.len();
        bad[n - 8] ^= 1;
        assert!(gunzip(&bad).unwrap_err().contains("check sum"));
        let mut bad = FIXED.to_vec();
        bad[n - 4] ^= 1;
        assert!(gunzip(&bad).is_err());
        let mut more = FIXED[..n - 8].to_vec();
        more.extend_from_slice(&[0, 0, 0, 0, 0, 0, 0, 0]);
        // (A trailer that does not belong to the data is a size or check sum error as well.)
        assert!(gunzip(&more).is_err());
        assert!(!is_gzip(b"\0asm"));
        assert!(gunzip(b"\0asm\x01\0\0\0").is_err());
    }

    #[test]
    fn a_header_with_a_name_and_extra_fields_is_skipped() {
        // FNAME and FEXTRA set; the deflate data and trailer are those of `STORED`.
        let mut named = vec![0x1f, 0x8b, 0x08, 0x0c, 0, 0, 0, 0, 0, 3, 2, 0, 9, 9];
        named.extend_from_slice(b"name.txt\0");
        named.extend_from_slice(&STORED[10..]);
        assert_eq!(gunzip(&named).unwrap(), b"abcde");
    }

    #[test]
    fn fhcrc_header_checksum_is_verified() {
        let mut with_fhcrc = vec![0x1f, 0x8b, 0x08, 0x02, 0, 0, 0, 0, 0, 0x03];
        let hcrc = (crc32(&with_fhcrc) as u16).to_le_bytes();
        with_fhcrc.extend_from_slice(&hcrc);
        with_fhcrc.extend_from_slice(&STORED[10..]);
        assert_eq!(gunzip(&with_fhcrc).unwrap(), b"abcde");

        with_fhcrc[10] ^= 1;
        assert!(
            gunzip(&with_fhcrc)
                .unwrap_err()
                .contains("header check sum")
        );
    }

    #[test]
    fn crafted_20_byte_gzip_with_256_mib_isize_is_rejected_without_huge_alloc() {
        // Empty fixed-Huffman deflate stream (0x03, 0x00), CRC32 = 0, ISIZE = 256 MiB.
        let mut crafted = vec![0x1f, 0x8b, 0x08, 0x00, 0, 0, 0, 0, 0, 0x03, 0x03, 0x00];
        crafted.extend_from_slice(&0u32.to_le_bytes());
        crafted.extend_from_slice(&(256u32 * 1024 * 1024).to_le_bytes());
        assert_eq!(crafted.len(), 20);
        let err = gunzip(&crafted).unwrap_err();
        assert!(err.contains("size does not match"), "{err}");
    }
}

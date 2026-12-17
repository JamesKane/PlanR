//! Pure-Rust `no_std` + `alloc` implementation of RFC 1951 DEFLATE, RFC 1952
//! GZIP, RFC 1950 ZLIB, IEEE CRC-32, and Adler-32.

#![cfg_attr(not(test), no_std)]

extern crate alloc;

use core::fmt;

mod crc;
mod deflate;
mod gzip;
mod inflate;

pub use crc::{CRC32_POLY, adler32, crc32};
pub use deflate::deflate;
pub use gzip::{
    GZ_DEFLATE, GZ_MAGIC1, GZ_MAGIC2, GzipHeader, GzipMember, gzip_compress, gzip_decompress, gzip_decompress_member,
    gzip_decompress_members, zlib_compress, zlib_decompress,
};
pub use inflate::{inflate, inflate_with_consumed};

/// Why decompression failed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Error {
    UnexpectedEof,
    BadHeader,
    UnsupportedMethod,
    BadBlockType,
    BadStoredLength,
    BadHuffman,
    BadDistance,
    CrcMismatch,
    LengthMismatch,
}

impl Error {
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Error::UnexpectedEof => "unexpected eof",
            Error::BadHeader => "bad header",
            Error::UnsupportedMethod => "unsupported compression method",
            Error::BadBlockType => "bad deflate block type",
            Error::BadStoredLength => "corrupted stored block length",
            Error::BadHuffman => "bad huffman table or code",
            Error::BadDistance => "invalid back-reference distance",
            Error::CrcMismatch => "crc mismatch",
            Error::LengthMismatch => "output length mismatch",
        }
    }
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

#[cfg(test)]
mod tests {
    use alloc::vec::Vec;

    use super::*;

    #[test]
    fn crc32_and_adler32_known_vectors() {
        assert_eq!(crc32(0, b"123456789"), 0xcbf4_3926);
        assert_eq!(crc32(crc32(0, b"1234"), b"56789"), 0xcbf4_3926);
        assert_eq!(adler32(1, b"Wikipedia"), 0x11e6_0398);
    }

    #[test]
    fn deflate_inflate_roundtrip_all_levels() {
        let mut corpus: Vec<Vec<u8>> = alloc::vec![
            Vec::new(),
            alloc::vec![b'x'],
            b"hello world hello world hello world!".to_vec(),
            alloc::vec![0xaa; 40_000],
        ];
        // Pseudo-random incompressible bytes (exercises stored blocks).
        let mut rng = 0x1234_5678_9abc_def0u64;
        let mut rand_buf = Vec::with_capacity(20_000);
        for _ in 0..20_000 {
            rng ^= rng << 13;
            rng ^= rng >> 7;
            rng ^= rng << 17;
            #[allow(clippy::cast_possible_truncation)]
            rand_buf.push((rng & 0xff) as u8);
        }
        corpus.push(rand_buf);

        // Mixed structured text > 64 KiB (exercises multi-block + 32 KiB window wrap).
        let mut big = Vec::with_capacity(80_000);
        for i in 0..2000u32 {
            let line = alloc::format!("line {i:04}: the quick brown fox jumps over the lazy dog!\n");
            big.extend_from_slice(line.as_bytes());
        }
        corpus.push(big);

        for level in 0..=9 {
            for data in &corpus {
                let comp = deflate(data, level);
                let decomp = inflate(&comp).expect("inflate");
                assert_eq!(&decomp, data, "mismatch at level {level}, len {}", data.len());
            }
        }
    }

    #[test]
    fn gzip_multi_member_and_errors() {
        let m1 = gzip_compress(b"first member\n", Some("a.txt"), 1_700_000_000, 6);
        let m2 = gzip_compress(b"second member\n", Some("b.txt"), 1_700_000_001, 9);
        let mut combined = m1.clone();
        combined.extend_from_slice(&m2);

        let members = gzip_decompress_members(&combined).expect("multi-member");
        assert_eq!(members.len(), 2);
        assert_eq!(members[0].header.filename.as_deref(), Some("a.txt"));
        assert_eq!(members[0].header.mtime, 1_700_000_000);
        assert_eq!(members[0].data, b"first member\n");
        assert_eq!(members[1].header.filename.as_deref(), Some("b.txt"));
        assert_eq!(members[1].data, b"second member\n");
        assert_eq!(
            gzip_decompress(&combined).expect("concat"),
            b"first member\nsecond member\n"
        );

        // Corrupt CRC.
        let mut bad_crc = m1.clone();
        let last = bad_crc.len() - 5;
        bad_crc[last] ^= 1;
        assert_eq!(gzip_decompress(&bad_crc), Err(Error::CrcMismatch));

        // Corrupt length.
        let mut bad_len = m1.clone();
        let last = bad_len.len() - 1;
        bad_len[last] ^= 1;
        assert_eq!(gzip_decompress(&bad_len), Err(Error::LengthMismatch));

        // Truncated.
        assert_eq!(gzip_decompress(&m1[..m1.len() - 2]), Err(Error::UnexpectedEof));
    }

    #[test]
    fn zlib_roundtrip() {
        let input = b"Plan R zlib round-trip test! Plan R zlib round-trip test!";
        let z = zlib_compress(input, 6);
        assert_eq!(zlib_decompress(&z).expect("zlib"), input);
    }

    #[test]
    fn interop_with_system_gzip() {
        use std::io::Write;
        use std::process::{Command, Stdio};

        let sample: Vec<u8> = (0..1000)
            .flat_map(|i| alloc::format!("record {i}: plan9/9front/planr flate interop test\n").into_bytes())
            .collect();

        // 1. Compress with our flate, decompress with system gzip -dc.
        let ours = gzip_compress(&sample, Some("sample.txt"), 12345, 6);
        let Ok(mut child) = Command::new("gzip")
            .args(["-dc"])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
        else {
            return;
        };
        child.stdin.take().unwrap().write_all(&ours).unwrap();
        let out = child.wait_with_output().unwrap();
        assert!(out.status.success(), "system gzip failed: {:?}", out.stderr);
        assert_eq!(out.stdout, sample);

        // 2. Compress with system gzip -c, decompress with our flate.
        let mut child = Command::new("gzip")
            .args(["-c", "-9"])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        child.stdin.take().unwrap().write_all(&sample).unwrap();
        let out = child.wait_with_output().unwrap();
        assert!(out.status.success());
        assert_eq!(gzip_decompress(&out.stdout).expect("our gunzip"), sample);
    }
}

//! RFC 1952 GZIP and RFC 1950 ZLIB framing around DEFLATE.

use alloc::string::String;
use alloc::vec::Vec;

use crate::Error;
use crate::crc::{adler32, crc32};
use crate::deflate::deflate;
use crate::inflate::inflate_with_consumed;

pub const GZ_MAGIC1: u8 = 0x1f;
pub const GZ_MAGIC2: u8 = 0x8b;
pub const GZ_DEFLATE: u8 = 8;

const FTEXT: u8 = 1 << 0;
const FHCRC: u8 = 1 << 1;
const FEXTRA: u8 = 1 << 2;
const FNAME: u8 = 1 << 3;
const FCOMMENT: u8 = 1 << 4;
const FRESERVED: u8 = !(FTEXT | FHCRC | FEXTRA | FNAME | FCOMMENT);

const XFL_FAST: u8 = 4;
const XFL_BEST: u8 = 2;
const OS_UNIX: u8 = 3;

/// Metadata from a GZIP member header.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct GzipHeader {
    pub mtime: u32,
    pub filename: Option<String>,
    pub comment: Option<String>,
    pub os: u8,
}

/// One decompressed GZIP member (header + uncompressed payload).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GzipMember {
    pub header: GzipHeader,
    pub data: Vec<u8>,
}

/// Compresses `data` into an RFC 1952 GZIP stream with optional filename and
/// modification time.
#[must_use]
pub fn gzip_compress(data: &[u8], filename: Option<&str>, mtime: u32, level: u8) -> Vec<u8> {
    let mut out = Vec::new();
    out.push(GZ_MAGIC1);
    out.push(GZ_MAGIC2);
    out.push(GZ_DEFLATE);

    let mut flags = 0u8;
    if filename.is_some() {
        flags |= FNAME;
    }
    out.push(flags);
    out.extend_from_slice(&mtime.to_le_bytes());

    let xfl = if level >= 9 {
        XFL_BEST
    } else if level <= 1 {
        XFL_FAST
    } else {
        0
    };
    out.push(xfl);
    out.push(OS_UNIX);

    if let Some(name) = filename {
        for &b in name.as_bytes() {
            if b != 0 {
                out.push(b);
            }
        }
        out.push(0);
    }

    let compressed = deflate(data, level);
    out.extend_from_slice(&compressed);

    let crc = crc32(0, data);
    #[allow(clippy::cast_possible_truncation)] // RFC 1952 ISIZE is mod 2^32
    let isize_val = data.len() as u32;
    out.extend_from_slice(&crc.to_le_bytes());
    out.extend_from_slice(&isize_val.to_le_bytes());
    out
}

fn read_cstr(input: &[u8], pos: &mut usize) -> Result<String, Error> {
    let start = *pos;
    while *pos < input.len() {
        if input[*pos] == 0 {
            let s = String::from_utf8_lossy(&input[start..*pos]).into_owned();
            *pos += 1;
            return Ok(s);
        }
        *pos += 1;
    }
    Err(Error::UnexpectedEof)
}

/// Decompresses one GZIP member starting at `input`, returning `(member,
/// bytes_consumed)`.
pub fn gzip_decompress_member(input: &[u8]) -> Result<(GzipMember, usize), Error> {
    if input.len() < 18 {
        return Err(Error::UnexpectedEof);
    }
    if input[0] != GZ_MAGIC1 || input[1] != GZ_MAGIC2 {
        return Err(Error::BadHeader);
    }
    if input[2] != GZ_DEFLATE {
        return Err(Error::UnsupportedMethod);
    }
    let flags = input[3];
    if flags & FRESERVED != 0 {
        return Err(Error::BadHeader);
    }
    let mtime = u32::from_le_bytes([input[4], input[5], input[6], input[7]]);
    let os = input[9];
    let mut pos = 10usize;

    if flags & FEXTRA != 0 {
        if pos + 2 > input.len() {
            return Err(Error::UnexpectedEof);
        }
        let xlen = usize::from(u16::from_le_bytes([input[pos], input[pos + 1]]));
        pos += 2;
        if pos + xlen > input.len() {
            return Err(Error::UnexpectedEof);
        }
        pos += xlen;
    }

    let filename = if flags & FNAME != 0 {
        Some(read_cstr(input, &mut pos)?)
    } else {
        None
    };

    let comment = if flags & FCOMMENT != 0 {
        Some(read_cstr(input, &mut pos)?)
    } else {
        None
    };

    if flags & FHCRC != 0 {
        if pos + 2 > input.len() {
            return Err(Error::UnexpectedEof);
        }
        let want = u16::from_le_bytes([input[pos], input[pos + 1]]);
        #[allow(clippy::cast_possible_truncation)]
        let got = (crc32(0, &input[..pos]) & 0xffff) as u16;
        if want != got {
            return Err(Error::CrcMismatch);
        }
        pos += 2;
    }

    let (data, used) = inflate_with_consumed(&input[pos..])?;
    pos += used;
    if pos + 8 > input.len() {
        return Err(Error::UnexpectedEof);
    }
    let tcrc = u32::from_le_bytes([input[pos], input[pos + 1], input[pos + 2], input[pos + 3]]);
    let tlen = u32::from_le_bytes([input[pos + 4], input[pos + 5], input[pos + 6], input[pos + 7]]);
    pos += 8;

    if crc32(0, &data) != tcrc {
        return Err(Error::CrcMismatch);
    }
    #[allow(clippy::cast_possible_truncation)] // RFC 1952 ISIZE is mod 2^32
    let got_len = data.len() as u32;
    if got_len != tlen {
        return Err(Error::LengthMismatch);
    }

    Ok((
        GzipMember {
            header: GzipHeader {
                mtime,
                filename,
                comment,
                os,
            },
            data,
        },
        pos,
    ))
}

/// Decompresses a GZIP stream of one or more concatenated members.
pub fn gzip_decompress_members(input: &[u8]) -> Result<Vec<GzipMember>, Error> {
    if input.is_empty() {
        return Err(Error::UnexpectedEof);
    }
    let mut members = Vec::new();
    let mut rest = input;
    while !rest.is_empty() {
        let (m, used) = gzip_decompress_member(rest)?;
        members.push(m);
        rest = &rest[used..];
    }
    Ok(members)
}

/// Decompresses a GZIP stream (including concatenated members) into a single
/// byte vector.
pub fn gzip_decompress(input: &[u8]) -> Result<Vec<u8>, Error> {
    let members = gzip_decompress_members(input)?;
    let total: usize = members.iter().map(|m| m.data.len()).sum();
    let mut out = Vec::with_capacity(total);
    for m in members {
        out.extend_from_slice(&m.data);
    }
    Ok(out)
}

/// Compresses `data` into an RFC 1950 ZLIB stream.
#[must_use]
pub fn zlib_compress(data: &[u8], level: u8) -> Vec<u8> {
    let cmf: u8 = 0x78; // deflate, 32 KiB window
    let flevel: u8 = match level {
        0..=1 => 0,
        2..=5 => 1,
        6..=7 => 2,
        _ => 3,
    };
    let mut flg: u8 = flevel << 6;
    let rem = (u16::from(cmf) * 256 + u16::from(flg)) % 31;
    if rem != 0 {
        #[allow(clippy::cast_possible_truncation)]
        {
            flg += (31 - rem) as u8;
        }
    }
    let mut out = Vec::new();
    out.push(cmf);
    out.push(flg);
    out.extend_from_slice(&deflate(data, level));
    out.extend_from_slice(&adler32(1, data).to_be_bytes());
    out
}

/// Decompresses an RFC 1950 ZLIB stream.
pub fn zlib_decompress(input: &[u8]) -> Result<Vec<u8>, Error> {
    if input.len() < 6 {
        return Err(Error::UnexpectedEof);
    }
    let cmf = input[0];
    let flg = input[1];
    if (cmf & 0x0f) != 8 || (cmf >> 4) > 7 {
        return Err(Error::BadHeader);
    }
    if (u16::from(cmf) * 256 + u16::from(flg)) % 31 != 0 {
        return Err(Error::BadHeader);
    }
    if flg & 0x20 != 0 {
        // Preset dictionary unsupported.
        return Err(Error::UnsupportedMethod);
    }
    let (data, used) = inflate_with_consumed(&input[2..])?;
    let tail = 2 + used;
    if tail + 4 > input.len() {
        return Err(Error::UnexpectedEof);
    }
    let want = u32::from_be_bytes([input[tail], input[tail + 1], input[tail + 2], input[tail + 3]]);
    if adler32(1, &data) != want {
        return Err(Error::CrcMismatch);
    }
    Ok(data)
}

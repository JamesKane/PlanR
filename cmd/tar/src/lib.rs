//! POSIX USTAR / PAX / GNU-longname tar archive encoding and decoding.

#![cfg_attr(not(test), no_std)]

extern crate alloc;

use alloc::format;
use alloc::string::String;
use alloc::vec::Vec;
use core::fmt;

/// Tar block size in bytes.
pub const TBLOCK: usize = 512;

/// Entry type flag.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EntryKind {
    File,
    Directory,
    HardLink,
    SymLink,
    Other(u8),
}

/// Decoded tar header metadata.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EntryHeader {
    pub name: String,
    pub mode: u32,
    pub uid: u64,
    pub gid: u64,
    pub size: u64,
    pub mtime: u64,
    pub kind: EntryKind,
    pub linkname: String,
    pub uname: String,
    pub gname: String,
}

/// One decoded archive member (header + file payload).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Entry {
    pub header: EntryHeader,
    pub data: Vec<u8>,
}

/// Tar archive decoding errors.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Error {
    UnexpectedEof,
    BadChecksum,
    BadNumber,
}

impl Error {
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Error::UnexpectedEof => "unexpected eof in tar archive",
            Error::BadChecksum => "tar header checksum mismatch",
            Error::BadNumber => "invalid numeric field in tar header",
        }
    }
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Rounds `size` up to a multiple of [`TBLOCK`].
#[must_use]
pub fn padded_size(size: usize) -> usize {
    let rem = size % TBLOCK;
    if rem == 0 { size } else { size + (TBLOCK - rem) }
}

fn is_zero_block(blk: &[u8]) -> bool {
    blk.iter().all(|&b| b == 0)
}

fn parse_cstr(field: &[u8]) -> String {
    let end = field.iter().position(|&b| b == 0).unwrap_or(field.len());
    String::from_utf8_lossy(&field[..end]).into_owned()
}

fn parse_number(field: &[u8]) -> Result<u64, Error> {
    if field.is_empty() {
        return Ok(0);
    }
    // GNU base-256 positive binary extension.
    if field[0] & 0x80 != 0 {
        let mut val = u64::from(field[0] & 0x7f);
        for &b in &field[1..] {
            val = val.checked_shl(8).ok_or(Error::BadNumber)? | u64::from(b);
        }
        return Ok(val);
    }
    let mut s = field;
    while let Some(&first) = s.first() {
        if first == b' ' || first == 0 {
            s = &s[1..];
        } else {
            break;
        }
    }
    let mut val = 0u64;
    for &b in s {
        if b == 0 || b == b' ' {
            break;
        }
        if !(b'0'..=b'7').contains(&b) {
            return Err(Error::BadNumber);
        }
        val = val.checked_mul(8).ok_or(Error::BadNumber)? + u64::from(b - b'0');
    }
    Ok(val)
}

fn verify_checksum(blk: &[u8; TBLOCK]) -> bool {
    let Ok(stored) = parse_number(&blk[148..156]) else {
        return false;
    };
    let mut unsigned_sum = 0u64;
    let mut signed_sum = 0i64;
    for (i, &b) in blk.iter().enumerate() {
        let v = if (148..156).contains(&i) { b' ' } else { b };
        unsigned_sum += u64::from(v);
        #[allow(clippy::cast_possible_wrap)]
        {
            signed_sum += i64::from(v as i8);
        }
    }
    stored == unsigned_sum || (signed_sum >= 0 && stored == signed_sum.cast_unsigned())
}

fn write_octal(dst: &mut [u8], val: u64) {
    let width = dst.len() - 1;
    let mut v = val;
    for i in (0..width).rev() {
        #[allow(clippy::cast_possible_truncation)]
        {
            dst[i] = b'0' + (v & 7) as u8;
        }
        v >>= 3;
    }
    dst[width] = 0;
}

fn write_str(dst: &mut [u8], s: &str) {
    let bytes = s.as_bytes();
    let n = bytes.len().min(dst.len());
    dst[..n].copy_from_slice(&bytes[..n]);
}

fn split_ustar_name(name: &str) -> Option<(&str, &str)> {
    if name.len() <= 100 {
        return Some(("", name));
    }
    if name.len() > 256 {
        return None;
    }
    // Find a '/' split point where prefix <= 155 and suffix <= 100.
    let bytes = name.as_bytes();
    let max_prefix = 155.min(bytes.len().saturating_sub(1));
    for i in (1..=max_prefix).rev() {
        if bytes[i] == b'/' && bytes.len() - i - 1 <= 100 && bytes.len() - i - 1 > 0 {
            return Some((&name[..i], &name[i + 1..]));
        }
    }
    None
}

fn encode_raw_block(hdr: &EntryHeader, prefix: &str, short_name: &str, typeflag: u8, posix: bool) -> [u8; TBLOCK] {
    let mut blk = [0u8; TBLOCK];
    write_str(&mut blk[0..100], short_name);
    write_octal(&mut blk[100..108], u64::from(hdr.mode & 0o7777));
    write_octal(&mut blk[108..116], hdr.uid);
    write_octal(&mut blk[116..124], hdr.gid);
    write_octal(&mut blk[124..136], hdr.size);
    write_octal(&mut blk[136..148], hdr.mtime);
    blk[148..156].fill(b' ');
    blk[156] = typeflag;
    write_str(&mut blk[157..257], &hdr.linkname);

    if posix {
        blk[257..263].copy_from_slice(b"ustar\0");
        blk[263..265].copy_from_slice(b"00");
        write_str(&mut blk[265..297], &hdr.uname);
        write_str(&mut blk[297..329], &hdr.gname);
        write_octal(&mut blk[329..337], 0);
        write_octal(&mut blk[337..345], 0);
        write_str(&mut blk[345..500], prefix);
    }

    let sum: u64 = blk.iter().map(|&b| u64::from(b)).sum();
    write_octal(&mut blk[148..155], sum);
    blk[155] = b' ';
    blk
}

fn encode_pax_record(key: &str, value: &str) -> Vec<u8> {
    // Format: "<len> <key>=<value>\n" where <len> includes itself.
    let body_len = 1 + key.len() + 1 + value.len() + 1;
    let mut total = body_len + 1;
    loop {
        let digits = format!("{total}").len();
        if digits + body_len == total {
            break;
        }
        total = digits + body_len;
    }
    format!("{total} {key}={value}\n").into_bytes()
}

/// Appends one tar entry (with an automatic PAX `'x'` header when the path
/// cannot fit in USTAR's 155+100 bytes or size >= 8 GiB) to `out`.
pub fn append_entry(out: &mut Vec<u8>, hdr: &EntryHeader, data: &[u8], posix: bool) {
    let typeflag = match hdr.kind {
        EntryKind::File => b'0',
        EntryKind::Directory => b'5',
        EntryKind::HardLink => b'1',
        EntryKind::SymLink => b'2',
        EntryKind::Other(b) => b,
    };

    let needs_pax = posix && (split_ustar_name(&hdr.name).is_none() || hdr.size >= (1u64 << 33));
    if needs_pax {
        let mut pax = Vec::new();
        if split_ustar_name(&hdr.name).is_none() {
            pax.extend_from_slice(&encode_pax_record("path", &hdr.name));
        }
        if hdr.size >= (1u64 << 33) {
            pax.extend_from_slice(&encode_pax_record("size", &format!("{}", hdr.size)));
        }
        let pax_hdr = EntryHeader {
            name: String::from("PaxHeaders/entry"),
            mode: 0o644,
            uid: 0,
            gid: 0,
            size: pax.len() as u64,
            mtime: hdr.mtime,
            kind: EntryKind::Other(b'x'),
            linkname: String::new(),
            uname: String::new(),
            gname: String::new(),
        };
        let blk = encode_raw_block(&pax_hdr, "", &pax_hdr.name, b'x', true);
        out.extend_from_slice(&blk);
        out.extend_from_slice(&pax);
        let pad = padded_size(pax.len()) - pax.len();
        out.resize(out.len() + pad, 0);
    }

    let (prefix, short_name) = if posix {
        split_ustar_name(&hdr.name).unwrap_or(("", &hdr.name[..hdr.name.len().min(100)]))
    } else {
        ("", &hdr.name[..hdr.name.len().min(100)])
    };

    let mut capped = hdr.clone();
    if capped.size >= (1u64 << 33) {
        capped.size = 0;
    }
    let blk = encode_raw_block(&capped, prefix, short_name, typeflag, posix);
    out.extend_from_slice(&blk);

    if matches!(hdr.kind, EntryKind::File | EntryKind::Other(_)) && !data.is_empty() {
        out.extend_from_slice(data);
        let pad = padded_size(data.len()) - data.len();
        out.resize(out.len() + pad, 0);
    }
}

/// Appends the two 512-byte zero EOF blocks to `out`.
pub fn append_eof(out: &mut Vec<u8>) {
    out.resize(out.len() + TBLOCK * 2, 0);
}

#[derive(Default)]
struct PaxOverrides {
    path: Option<String>,
    linkpath: Option<String>,
    size: Option<u64>,
    uname: Option<String>,
    gname: Option<String>,
}

fn parse_pax(data: &[u8], dst: &mut PaxOverrides) {
    let mut pos = 0;
    while pos < data.len() {
        let Some(sp) = data[pos..].iter().position(|&b| b == b' ') else {
            break;
        };
        let len_str = core::str::from_utf8(&data[pos..pos + sp]).unwrap_or("");
        let Ok(rec_len) = len_str.parse::<usize>() else {
            break;
        };
        if rec_len == 0 || pos + rec_len > data.len() {
            break;
        }
        let rec = &data[pos + sp + 1..pos + rec_len];
        let rec = rec.strip_suffix(b"\n").unwrap_or(rec);
        if let Some(eq) = rec.iter().position(|&b| b == b'=') {
            let key = core::str::from_utf8(&rec[..eq]).unwrap_or("");
            let val = String::from_utf8_lossy(&rec[eq + 1..]).into_owned();
            match key {
                "path" => dst.path = Some(val),
                "linkpath" => dst.linkpath = Some(val),
                "size" => {
                    if let Ok(sz) = val.parse::<u64>() {
                        dst.size = Some(sz);
                    }
                }
                "uname" => dst.uname = Some(val),
                "gname" => dst.gname = Some(val),
                _ => {}
            }
        }
        pos += rec_len;
    }
}

/// Decodes all entries in a tar archive slice.
#[allow(clippy::too_many_lines)]
pub fn parse_archive(input: &[u8]) -> Result<Vec<Entry>, Error> {
    let mut entries = Vec::new();
    let mut pos = 0usize;
    let mut global_pax = PaxOverrides::default();
    let mut next_pax = PaxOverrides::default();
    let mut gnu_longname: Option<String> = None;
    let mut gnu_longlink: Option<String> = None;

    while pos + TBLOCK <= input.len() {
        let blk: &[u8; TBLOCK] = input[pos..pos + TBLOCK].try_into().expect("512 bytes");
        pos += TBLOCK;
        if is_zero_block(blk) {
            break;
        }
        if !verify_checksum(blk) {
            return Err(Error::BadChecksum);
        }

        let typeflag = blk[156];
        let raw_size = parse_number(&blk[124..136])?;
        let size = next_pax.size.or(global_pax.size).unwrap_or(raw_size);
        let size_usize = usize::try_from(size).map_err(|_| Error::BadNumber)?;
        let padded = padded_size(size_usize);
        if pos + padded > input.len() {
            return Err(Error::UnexpectedEof);
        }
        let payload = &input[pos..pos + size_usize];
        pos += padded;

        match typeflag {
            b'x' => {
                parse_pax(payload, &mut next_pax);
                continue;
            }
            b'g' => {
                parse_pax(payload, &mut global_pax);
                continue;
            }
            b'L' => {
                gnu_longname = Some(parse_cstr(payload));
                continue;
            }
            b'K' => {
                gnu_longlink = Some(parse_cstr(payload));
                continue;
            }
            _ => {}
        }

        let is_ustar = &blk[257..262] == b"ustar";
        let base_name = parse_cstr(&blk[0..100]);
        let prefix = if is_ustar {
            parse_cstr(&blk[345..500])
        } else {
            String::new()
        };
        let default_name = if prefix.is_empty() {
            base_name
        } else {
            format!("{prefix}/{base_name}")
        };
        let name = next_pax
            .path
            .take()
            .or_else(|| gnu_longname.take())
            .or_else(|| global_pax.path.clone())
            .unwrap_or(default_name);

        let linkname = next_pax
            .linkpath
            .take()
            .or_else(|| gnu_longlink.take())
            .or_else(|| global_pax.linkpath.clone())
            .unwrap_or_else(|| parse_cstr(&blk[157..257]));

        let uname = next_pax
            .uname
            .take()
            .or_else(|| global_pax.uname.clone())
            .unwrap_or_else(|| {
                if is_ustar {
                    parse_cstr(&blk[265..297])
                } else {
                    String::new()
                }
            });
        let gname = next_pax
            .gname
            .take()
            .or_else(|| global_pax.gname.clone())
            .unwrap_or_else(|| {
                if is_ustar {
                    parse_cstr(&blk[297..329])
                } else {
                    String::new()
                }
            });
        next_pax = PaxOverrides::default();

        #[allow(clippy::cast_possible_truncation)]
        let mode = parse_number(&blk[100..108])? as u32;
        let uid = parse_number(&blk[108..116])?;
        let gid = parse_number(&blk[116..124])?;
        let mtime = parse_number(&blk[136..148])?;

        let kind = match typeflag {
            0 | b'0' => {
                if name.ends_with('/') {
                    EntryKind::Directory
                } else {
                    EntryKind::File
                }
            }
            b'5' => EntryKind::Directory,
            b'1' => EntryKind::HardLink,
            b'2' | b's' => EntryKind::SymLink,
            other => EntryKind::Other(other),
        };

        let data = if matches!(kind, EntryKind::File) {
            payload.to_vec()
        } else {
            Vec::new()
        };

        entries.push(Entry {
            header: EntryHeader {
                name,
                mode,
                uid,
                gid,
                size,
                mtime,
                kind,
                linkname,
                uname,
                gname,
            },
            data,
        });
    }

    Ok(entries)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ustar_and_pax_roundtrip() {
        let mut ar = Vec::new();
        let long_name = format!("{}/{}/deep.txt", "a".repeat(120), "b".repeat(150));
        let e1 = EntryHeader {
            name: String::from("dir/"),
            mode: 0o755,
            uid: 0,
            gid: 0,
            size: 0,
            mtime: 1_700_000_000,
            kind: EntryKind::Directory,
            linkname: String::new(),
            uname: String::from("glenda"),
            gname: String::from("glenda"),
        };
        let e2 = EntryHeader {
            name: String::from("dir/hello.txt"),
            mode: 0o644,
            uid: 0,
            gid: 0,
            size: 12,
            mtime: 1_700_000_001,
            kind: EntryKind::File,
            linkname: String::new(),
            uname: String::from("glenda"),
            gname: String::from("glenda"),
        };
        let e3 = EntryHeader {
            name: long_name.clone(),
            mode: 0o600,
            uid: 0,
            gid: 0,
            size: 5,
            mtime: 1_700_000_002,
            kind: EntryKind::File,
            linkname: String::new(),
            uname: String::from("glenda"),
            gname: String::from("glenda"),
        };
        append_entry(&mut ar, &e1, &[], true);
        append_entry(&mut ar, &e2, b"hello world\n", true);
        append_entry(&mut ar, &e3, b"12345", true);
        append_eof(&mut ar);

        let parsed = parse_archive(&ar).expect("parse");
        assert_eq!(parsed.len(), 3);
        assert_eq!(parsed[0].header.name, "dir/");
        assert_eq!(parsed[0].header.kind, EntryKind::Directory);
        assert_eq!(parsed[1].header.name, "dir/hello.txt");
        assert_eq!(parsed[1].data, b"hello world\n");
        assert_eq!(parsed[2].header.name, long_name);
        assert_eq!(parsed[2].data, b"12345");
    }

    #[test]
    fn corrupt_checksum_rejected() {
        let mut ar = Vec::new();
        let e = EntryHeader {
            name: String::from("x"),
            mode: 0o644,
            uid: 0,
            gid: 0,
            size: 3,
            mtime: 0,
            kind: EntryKind::File,
            linkname: String::new(),
            uname: String::new(),
            gname: String::new(),
        };
        append_entry(&mut ar, &e, b"abc", true);
        append_eof(&mut ar);
        ar[10] ^= 0xff;
        assert_eq!(parse_archive(&ar), Err(Error::BadChecksum));
    }

    #[test]
    fn interop_with_system_tar() {
        use std::io::Write;
        use std::process::{Command, Stdio};

        let mut ar = Vec::new();
        let e = EntryHeader {
            name: String::from("greeting.txt"),
            mode: 0o644,
            uid: 0,
            gid: 0,
            size: 14,
            mtime: 1_700_000_000,
            kind: EntryKind::File,
            linkname: String::new(),
            uname: String::from("glenda"),
            gname: String::from("glenda"),
        };
        append_entry(&mut ar, &e, b"hello from r!\n", true);
        append_eof(&mut ar);

        let Ok(mut child) = Command::new("tar")
            .args(["-t"])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
        else {
            return;
        };
        child.stdin.take().unwrap().write_all(&ar).unwrap();
        let out = child.wait_with_output().unwrap();
        assert!(out.status.success(), "system tar -t failed: {:?}", out.stderr);
        assert_eq!(String::from_utf8_lossy(&out.stdout), "greeting.txt\n");
    }
}

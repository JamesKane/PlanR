//! `disk/gpt [-p] [-w [-f] spec ...] <disk_data>`: inspects or writes GPT partition
//! tables on a `#S` disk (`data` file) or image file.

#![no_std]
#![no_main]
#![allow(clippy::result_large_err)]

extern crate alloc;

use alloc::format;
use alloc::string::String;
use alloc::vec;
use alloc::vec::Vec;

use gpt::{Guid, Partition, SECTOR};
use r::{Access, OpenFlags, OpenMode};

r::main!(run);

const fn rdonly() -> OpenMode {
    OpenMode {
        access: Access::Read,
        flags: OpenFlags::empty(),
    }
}

const fn rdwr() -> OpenMode {
    OpenMode {
        access: Access::ReadWrite,
        flags: OpenFlags::empty(),
    }
}

fn pread_exact(fd: r::Fd, mut off: u64, buf: &mut [u8]) -> Result<(), String> {
    let mut done = 0usize;
    while done < buf.len() {
        let n = r::pread(fd, &mut buf[done..], off).map_err(|e| format!("read: {e}"))?;
        if n == 0 {
            return Err(String::from("unexpected EOF"));
        }
        done += n;
        off += n as u64;
    }
    Ok(())
}

fn pwrite_exact(fd: r::Fd, mut off: u64, buf: &[u8]) -> Result<(), String> {
    let mut done = 0usize;
    while done < buf.len() {
        let n = r::pwrite(fd, &buf[done..], off).map_err(|e| format!("write: {e}"))?;
        if n == 0 {
            return Err(String::from("short write"));
        }
        done += n;
        off += n as u64;
    }
    Ok(())
}

fn parse_size_sectors(s: &str) -> Result<u64, String> {
    let bytes = if let Some(n) = s.strip_suffix('G').or_else(|| s.strip_suffix('g')) {
        n.parse::<u64>().map_err(|_| format!("bad size: {s}"))? << 30
    } else if let Some(n) = s.strip_suffix('M').or_else(|| s.strip_suffix('m')) {
        n.parse::<u64>().map_err(|_| format!("bad size: {s}"))? << 20
    } else if let Some(n) = s.strip_suffix('K').or_else(|| s.strip_suffix('k')) {
        n.parse::<u64>().map_err(|_| format!("bad size: {s}"))? << 10
    } else {
        return s.parse::<u64>().map_err(|_| format!("bad size: {s}"));
    };
    Ok(bytes.div_ceil(SECTOR))
}

fn print_gpt(path: &str) -> Result<(), String> {
    let c = r::cstr(path.as_bytes()).map_err(|_| String::from("bad path"))?;
    let fd = r::open(&c, rdonly()).map_err(|e| format!("{path}: {e}"))?;
    let mut hdr_sec = [0u8; 512];
    pread_exact(fd, 512, &mut hdr_sec)?;
    let hdr = gpt::parse_header(&hdr_sec).map_err(|e| format!("{path}: {e}"))?;
    let elen = (hdr.num_entries as usize).saturating_mul(hdr.entry_size as usize);
    let mut entries = vec![0u8; elen];
    pread_exact(fd, hdr.entries_lba * SECTOR, &mut entries)?;
    let _ = r::close(fd);
    let tbl = gpt::parse(&hdr_sec, &entries).map_err(|e| format!("{path}: {e}"))?;

    r::println!("disk {}", tbl.header.disk_guid);
    r::println!(
        "usable {}..={}",
        tbl.header.first_usable_lba,
        tbl.header.last_usable_lba
    );
    for (i, p) in tbl.partitions.iter().enumerate() {
        let secs = p.last_lba.saturating_sub(p.first_lba) + 1;
        r::println!(
            "{} {:<8} {:<6} {}..={} ({} MiB) {}",
            i + 1,
            p.sd_name(i),
            p.type_guid.type_name(),
            p.first_lba,
            p.last_lba,
            (secs * SECTOR) >> 20,
            p.name
        );
    }
    Ok(())
}

/// Refuses a device whose logical sector is not 512 bytes: the tables built
/// here are laid out for 512, and on a 4Kn disk they would land in the wrong
/// places. A path that is not `<unit>/data` (an image file) has no `ctl` and is
/// taken as 512.
fn require_512(path: &str) -> Result<(), String> {
    let Some(unit) = path.strip_suffix("/data") else {
        return Ok(());
    };
    let ctl = format!("{unit}/ctl");
    let c = r::cstr(ctl.as_bytes()).map_err(|_| String::from("bad ctl path"))?;
    let fd = r::open(&c, rdonly()).map_err(|e| format!("{ctl}: {e}"))?;
    let mut buf = [0u8; 512];
    let n = r::read(fd, &mut buf).map_err(|e| format!("{ctl}: {e}"));
    let _ = r::close(fd);
    let text = core::str::from_utf8(&buf[..n?]).unwrap_or("");
    let ss = text.lines().find_map(|l| {
        let mut w = l.split_whitespace();
        (w.next() == Some("geometry")).then(|| w.nth(1).and_then(|v| v.parse::<u64>().ok()))?
    });
    match ss {
        Some(512) => Ok(()),
        Some(n) => Err(format!(
            "{path}: sectors are {n} bytes; disk/gpt only writes 512-byte layouts"
        )),
        None => Err(format!("{ctl}: no geometry line; refusing to guess the sector size")),
    }
}

fn write_gpt(path: &str, specs: &[String], force: bool) -> Result<(), String> {
    require_512(path)?;
    let c = r::cstr(path.as_bytes()).map_err(|_| String::from("bad path"))?;
    let fd = r::open(&c, rdwr()).map_err(|e| format!("{path}: {e}"))?;
    let dir = r::dirfstat(fd).map_err(|e| format!("{path}: stat: {e}"))?;
    let sectors = dir.length / SECTOR;
    // Do not replace a partition table someone else made unless told to.
    let mut hdr_sec = [0u8; 512];
    if pread_exact(fd, SECTOR, &mut hdr_sec).is_ok()
        && let Ok(hdr) = gpt::parse_header(&hdr_sec)
    {
        let ours = hdr.disk_guid == Guid::derived(path)
            || hdr.disk_guid == Guid::derived("planr-amd64-disk")
            || hdr.disk_guid == Guid::derived("planr-arm64-disk");
        if !ours && !force {
            let _ = r::close(fd);
            return Err(format!(
                "{path} already has a partition table (disk {}) that Plan R did not make; \
                 `disk/gpt -w -f` replaces it",
                hdr.disk_guid
            ));
        }
    }
    let (first_usable, last_usable) = gpt::usable(sectors);
    let mut cur = first_usable.max(2048);
    let mut parts = Vec::new();
    for (idx, spec) in specs.iter().enumerate() {
        let (kind, size_s) = spec
            .split_once(':')
            .ok_or_else(|| format!("spec must be type:size (got {spec})"))?;
        let (type_guid, label) = match kind {
            "esp" => (Guid::ESP, "Plan R ESP"),
            "fs" | "plan9" | "gefs" => (Guid::PLAN9, "Plan R gefs"),
            other => (Guid::PLAN9, other),
        };
        let end = if size_s == "*" {
            last_usable
        } else {
            let nsec = parse_size_sectors(size_s)?;
            cur.saturating_add(nsec).saturating_sub(1).min(last_usable)
        };
        if cur > end {
            let _ = r::close(fd);
            return Err(format!("no space left for partition {spec}"));
        }
        parts.push(Partition {
            type_guid,
            guid: Guid::derived(&format!("{path}-{kind}-{idx}")),
            first_lba: cur,
            last_lba: end,
            attrs: 0,
            name: String::from(label),
        });
        // Align next partition start to 1 MiB (2048 sectors).
        cur = (end + 1).div_ceil(2048) * 2048;
    }

    let enc = gpt::encode_tables(sectors, Guid::derived(path), &parts).map_err(|e| format!("{e}"))?;
    pwrite_exact(fd, 0, &enc.mbr)?;
    pwrite_exact(fd, SECTOR, &enc.primary_header)?;
    pwrite_exact(fd, 2 * SECTOR, &enc.entries)?;
    pwrite_exact(fd, enc.backup_entries_lba * SECTOR, &enc.entries)?;
    pwrite_exact(fd, enc.backup_lba * SECTOR, &enc.backup_header)?;
    let _ = r::close(fd);
    Ok(())
}

fn run(args: r::Args) -> Result<(), &'static str> {
    let mut write_mode = false;
    let mut force = false;
    let mut rest = Vec::new();
    for arg in args.iter().skip(1) {
        let Ok(s) = core::str::from_utf8(arg) else {
            return Err("bad utf8 arg");
        };
        match s {
            "-p" => write_mode = false,
            "-w" => write_mode = true,
            "-f" => force = true,
            _ if s.starts_with('-') => {
                r::eprintln!("usage: disk/gpt [-p] [-w [-f] spec ...] <disk_data>");
                r::exits(Some(b"usage"));
            }
            _ => rest.push(String::from(s)),
        }
    }
    if rest.is_empty() {
        r::eprintln!("usage: disk/gpt [-p] [-w [-f] spec ...] <disk_data>");
        r::exits(Some(b"usage"));
    }
    let res = if write_mode {
        if rest.len() < 2 {
            Err(String::from("disk/gpt -w requires <disk_data> and at least one spec"))
        } else {
            write_gpt(&rest[0], &rest[1..], force)
        }
    } else {
        print_gpt(&rest[0])
    };
    if let Err(e) = res {
        r::eprintln!("disk/gpt: {e}");
        return Err("failed");
    }
    Ok(())
}

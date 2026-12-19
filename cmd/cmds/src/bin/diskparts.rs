//! `disk/parts [-p] [unit ...]`: reads GPT partition tables from `#S` disks
//! and publishes their partitions to `<unit>/ctl` (or prints them with `-p`).

#![no_std]
#![no_main]
#![allow(clippy::result_large_err)]

extern crate alloc;

use alloc::format;
use alloc::string::String;
use alloc::vec;
use alloc::vec::Vec;

use abi::DMDIR;
use r::{Access, OpenFlags, OpenMode};

r::main!(run);

const fn rdonly() -> OpenMode {
    OpenMode {
        access: Access::Read,
        flags: OpenFlags::empty(),
    }
}

const fn wronly() -> OpenMode {
    OpenMode {
        access: Access::Write,
        flags: OpenFlags::empty(),
    }
}

/// The unit's logical sector size, from the `geometry <sectors> <size>` line
/// of its `ctl`. A disk whose `ctl` will not say is an error, not a guess.
fn sector_size(unit: &str) -> Result<u64, String> {
    let path = format!("{unit}/ctl");
    let c = r::cstr(path.as_bytes()).map_err(|_| String::from("bad ctl path"))?;
    let fd = r::open(&c, rdonly()).map_err(|e| format!("{path}: {e}"))?;
    let mut buf = [0u8; 512];
    let n = r::read(fd, &mut buf).map_err(|e| format!("{path}: {e}"));
    let _ = r::close(fd);
    let text = core::str::from_utf8(&buf[..n?]).map_err(|_| format!("{path}: not text"))?;
    for line in text.lines() {
        let mut w = line.split_whitespace();
        if w.next() == Some("geometry") {
            if let (Some(_), Some(Ok(ss))) = (w.next(), w.next().map(str::parse::<u64>))
                && (512..=65_536).contains(&ss)
                && ss.is_power_of_two()
            {
                return Ok(ss);
            }
            break;
        }
    }
    Err(format!("{path}: no usable geometry line"))
}

fn pread_exact(fd: r::Fd, mut off: u64, buf: &mut [u8]) -> Result<(), String> {
    let mut done = 0usize;
    while done < buf.len() {
        let n = r::pread(fd, &mut buf[done..], off).map_err(|e| format!("{e}"))?;
        if n == 0 {
            return Err(String::from("unexpected EOF"));
        }
        done += n;
        off += n as u64;
    }
    Ok(())
}

/// Reads `unit`'s GPT and (unless `print_only`) hands each partition to the
/// driver. An unreadable unit is an error. A unit with no valid GPT is an error
/// when the caller named it (`explicit`), and a note otherwise, since a
/// discovered disk may legitimately be unpartitioned.
fn process_unit(unit: &str, print_only: bool, explicit: bool) -> Result<(), String> {
    let no_gpt = |why: &str| -> Result<(), String> {
        if explicit {
            Err(format!("{unit}: no GPT ({why})"))
        } else {
            r::eprintln!("disk/parts: {unit}: no GPT ({why}), skipped");
            Ok(())
        }
    };
    let data_path = format!("{unit}/data");
    let data_c = r::cstr(data_path.as_bytes()).map_err(|_| String::from("bad path"))?;
    let fd = r::open(&data_c, rdonly()).map_err(|e| format!("{data_path}: {e}"))?;

    let ss = match sector_size(unit) {
        Ok(ss) => ss,
        Err(e) => {
            let _ = r::close(fd);
            return Err(e);
        }
    };
    let mut hdr_sec = [0u8; 512];
    if pread_exact(fd, ss, &mut hdr_sec).is_err() {
        let _ = r::close(fd);
        return Err(format!("{data_path}: cannot read the GPT header"));
    }
    let Ok(hdr) = gpt::parse_header(&hdr_sec) else {
        let _ = r::close(fd);
        return no_gpt("bad header");
    };
    let elen = (hdr.num_entries as usize).saturating_mul(hdr.entry_size as usize);
    if elen == 0 || elen > 128 * 1024 {
        let _ = r::close(fd);
        return no_gpt("implausible entry table");
    }
    let mut entries = vec![0u8; elen];
    let read_res = pread_exact(fd, hdr.entries_lba * ss, &mut entries);
    let _ = r::close(fd);
    if read_res.is_err() {
        return Err(format!("{data_path}: cannot read the GPT entries"));
    }
    let Ok(tbl) = gpt::parse(&hdr_sec, &entries) else {
        return no_gpt("bad table");
    };

    let names = gpt::assign_sd_names(&tbl.partitions);
    if print_only {
        for (p, name) in tbl.partitions.iter().zip(names.iter()) {
            r::println!("part {name} {} {}", p.first_lba, p.last_lba + 1);
        }
        return Ok(());
    }

    let ctl_path = format!("{unit}/ctl");
    let ctl_c = r::cstr(ctl_path.as_bytes()).map_err(|_| String::from("bad ctl path"))?;
    let cfd = r::open(&ctl_c, wronly()).map_err(|e| format!("{ctl_path}: {e}"))?;
    for (p, name) in tbl.partitions.iter().zip(names.iter()) {
        let cmd = format!("part {name} {} {}\n", p.first_lba, p.last_lba + 1);
        if r::write(cfd, cmd.as_bytes()).is_err() {
            let _ = r::close(cfd);
            return Err(format!("{ctl_path}: refused `part {name}`"));
        }
    }
    let _ = r::close(cfd);
    Ok(())
}

fn discover_units() -> Vec<String> {
    let Ok(c) = r::cstr(b"#S") else {
        return Vec::new();
    };
    let Ok(fd) = r::open(&c, rdonly()) else {
        return Vec::new();
    };
    let dirs = r::dirreadall(fd).unwrap_or_default();
    let _ = r::close(fd);
    let mut out = Vec::new();
    for d in dirs {
        if d.mode & DMDIR != 0 && d.name.starts_with("sd") {
            out.push(format!("#S/{}", d.name));
        }
    }
    out
}

fn run(args: r::Args) -> Result<(), &'static str> {
    let mut print_only = false;
    let mut units = Vec::new();
    for arg in args.iter().skip(1) {
        let Ok(s) = core::str::from_utf8(arg) else {
            return Err("bad utf8 arg");
        };
        if s == "-p" {
            print_only = true;
        } else if s.starts_with('-') {
            r::eprintln!("usage: disk/parts [-p] [unit ...]");
            r::exits(Some(b"usage"));
        } else {
            units.push(String::from(s));
        }
    }
    let explicit = !units.is_empty();
    if !explicit {
        units = discover_units();
    }
    let mut failed = false;
    for u in &units {
        if let Err(e) = process_unit(u, print_only, explicit) {
            r::eprintln!("disk/parts: {e}");
            failed = true;
        }
    }
    if failed { Err("disk/parts failed") } else { Ok(()) }
}

//! `gzip [-vcnD] [-1-9] [file ...]`: compresses files using DEFLATE/GZIP
//! (RFC 1951 / RFC 1952), matching 9front's `/sys/src/cmd/gzip/gzip.c`.

#![no_std]
#![no_main]
#![allow(clippy::result_large_err)]

extern crate alloc;

use alloc::format;
use alloc::string::String;
use alloc::vec::Vec;

use r::{Access, OpenFlags, OpenMode, Text, Write};

r::main!(run);

fn usage() -> ! {
    r::eprintln!("usage: gzip [-vcnD] [-1-9] [file ...]");
    r::exits(Some(b"usage"))
}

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

fn read_fd(fd: r::Fd) -> Result<Vec<u8>, r::Error> {
    let mut out = Vec::new();
    let mut buf = [0u8; 8192];
    loop {
        let n = r::read(fd, &mut buf)?;
        if n == 0 {
            return Ok(out);
        }
        out.extend_from_slice(&buf[..n]);
    }
}

fn write_fd(fd: r::Fd, data: &[u8]) -> Result<(), r::Error> {
    let mut f = r::File(fd);
    f.write_all(data)
}

fn gzip_file(file: &[u8], nomtime: bool, to_stdout: bool, verbose: bool, level: u8) -> bool {
    let Ok(cpath) = r::cstr(file) else {
        r::eprintln!("gzip: bad file name {}", Text(file));
        return false;
    };
    let ifd = match r::open(&cpath, rdonly()) {
        Ok(fd) => fd,
        Err(e) => {
            r::eprintln!("gzip: can't open {}: {e}", Text(file));
            return false;
        }
    };
    let dir = match r::dirfstat(ifd) {
        Ok(d) => d,
        Err(e) => {
            r::eprintln!("gzip: can't stat {}: {e}", Text(file));
            let _ = r::close(ifd);
            return false;
        }
    };
    if dir.is_dir() {
        r::eprintln!("gzip: can't compress a directory");
        let _ = r::close(ifd);
        return false;
    }

    let data = match read_fd(ifd) {
        Ok(d) => d,
        Err(e) => {
            r::eprintln!("gzip: error reading {}: {e}", Text(file));
            let _ = r::close(ifd);
            return false;
        }
    };
    let _ = r::close(ifd);

    let file_str = String::from_utf8_lossy(file);
    let (ofd, ofile) = if to_stdout {
        (r::STDOUT.0, String::from("<stdout>"))
    } else {
        let base = file_str.rsplit('/').next().unwrap_or(&file_str);
        let out_name = if let Some(stem) = base.strip_suffix(".tar") {
            if stem.is_empty() {
                format!("{base}.gz")
            } else {
                format!("{stem}.tgz")
            }
        } else {
            format!("{base}.gz")
        };
        let Ok(cout) = r::cstr(out_name.as_bytes()) else {
            r::eprintln!("gzip: bad output name {out_name}");
            return false;
        };
        match r::create(&cout, wronly(), 0o666) {
            Ok(fd) => (fd, out_name),
            Err(e) => {
                r::eprintln!("gzip: can't open {out_name}: {e}");
                return false;
            }
        }
    };

    if verbose {
        r::eprintln!("compressing {file_str} to {ofile}");
    }

    let mtime = if nomtime { 0 } else { dir.mtime };
    let out = flate::gzip_compress(&data, Some(&file_str), mtime, level);
    let ok = match write_fd(ofd, &out) {
        Ok(()) => true,
        Err(e) => {
            r::eprintln!("gzip: error writing {ofile}: {e}");
            if !to_stdout && let Ok(cout) = r::cstr(ofile.as_bytes()) {
                let _ = r::remove(&cout);
            }
            false
        }
    };
    if !to_stdout {
        let _ = r::close(ofd);
    }
    ok
}

fn run(args: r::Args) -> Result<(), &'static str> {
    let mut o = r::Opts::new(args.iter());
    let mut level: u8 = 6;
    let mut to_stdout = false;
    let mut verbose = false;
    let mut nomtime = false;

    while let Some(c) = o.next() {
        match c {
            'D' => {}
            'v' => verbose = true,
            'c' => to_stdout = true,
            'n' => nomtime = true,
            '1'..='9' => {
                #[allow(clippy::cast_possible_truncation)]
                {
                    level = (c as u32 - '0' as u32) as u8;
                }
            }
            _ => usage(),
        }
    }

    let rest = o.rest();
    if rest.is_empty() {
        let data = match read_fd(r::STDIN.0) {
            Ok(d) => d,
            Err(e) => {
                r::eprintln!("gzip: error reading <stdin>: {e}");
                return Err("errors");
            }
        };
        #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
        let mtime = if nomtime { 0 } else { r::time::time() as u32 };
        let out = flate::gzip_compress(&data, None, mtime, level);
        if let Err(e) = write_fd(r::STDOUT.0, &out) {
            r::eprintln!("gzip: error writing <stdout>: {e}");
            return Err("errors");
        }
        return Ok(());
    }

    let mut ok = true;
    for f in rest {
        ok &= gzip_file(f, nomtime, to_stdout, verbose, level);
    }
    if ok { Ok(()) } else { Err("errors") }
}

//! `gunzip [-ctvTD] [file ...]`: decompresses GZIP streams (RFC 1952),
//! matching 9front's `/sys/src/cmd/gzip/gunzip.c`.

#![no_std]
#![no_main]
#![allow(clippy::result_large_err)]

extern crate alloc;

use alloc::format;
use alloc::string::String;
use alloc::vec::Vec;

use r::{Access, DirBuf, OpenFlags, OpenMode, Text, Write};

r::main!(run);

fn usage() -> ! {
    r::eprintln!("usage: gunzip [-ctvTD] [file ....]");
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

#[allow(clippy::struct_excessive_bools)]
struct Opts {
    to_stdout: bool,
    table: bool,
    settimes: bool,
    verbose: bool,
}

fn decompress_stream(input: &[u8], infile: &str, ofd: Option<r::Fd>, ofile: &str, opts: &Opts) -> bool {
    let members = match flate::gzip_decompress_members(input) {
        Ok(m) => m,
        Err(e) => {
            r::eprintln!("gunzip: {infile}: {e}");
            return false;
        }
    };
    for m in &members {
        let name = m.header.filename.as_deref().unwrap_or("<unnamed file>");
        if opts.table {
            if opts.verbose {
                let ct = r::time::ctime(i64::from(m.header.mtime));
                r::print!("{name:<32} {:>10} {ct}", m.data.len());
            } else {
                r::println!("{name}");
            }
            continue;
        }
        if opts.verbose {
            r::eprintln!("extracting {name} to {ofile}");
        }
        if let Some(fd) = ofd {
            let mut f = r::File(fd);
            if let Err(e) = f.write_all(&m.data) {
                r::eprintln!("gunzip: can't write {ofile}: {e}");
                return false;
            }
            if opts.settimes && m.header.mtime != 0 {
                let mut d = DirBuf::null();
                d.mtime = m.header.mtime;
                let _ = r::dirfwstat(fd, &d);
            }
        }
    }
    true
}

fn gunzip_file(file: &[u8], opts: &Opts) -> bool {
    let Ok(cpath) = r::cstr(file) else {
        r::eprintln!("gunzip: bad file name {}", Text(file));
        return false;
    };
    let ifd = match r::open(&cpath, rdonly()) {
        Ok(fd) => fd,
        Err(e) => {
            r::eprintln!("gunzip: can't open {}: {e}", Text(file));
            return false;
        }
    };
    let input: Vec<u8> = match read_fd(ifd) {
        Ok(d) => d,
        Err(e) => {
            r::eprintln!("gunzip: can't read {}: {e}", Text(file));
            let _ = r::close(ifd);
            return false;
        }
    };
    let _ = r::close(ifd);

    let file_str = String::from_utf8_lossy(file);
    if input.len() < 3 || input[0] != flate::GZ_MAGIC1 || input[1] != flate::GZ_MAGIC2 || input[2] != flate::GZ_DEFLATE
    {
        r::eprintln!("gunzip: {file_str} is not a gzip deflate file");
        return false;
    }

    let (ofd, ofile, created) = if opts.table {
        (None, String::new(), false)
    } else if opts.to_stdout {
        (Some(r::STDOUT.0), String::from("<stdout>"), false)
    } else {
        let base = file_str.rsplit('/').next().unwrap_or(&file_str);
        let out_name = if let Some(stem) = base.strip_suffix(".gz") {
            if stem.is_empty() {
                String::from(base)
            } else {
                String::from(stem)
            }
        } else if let Some(stem) = base.strip_suffix(".tgz") {
            format!("{stem}.tar")
        } else {
            String::from(base)
        };
        if out_name == file_str {
            r::eprintln!("gunzip: can't overwrite {file_str}");
            return false;
        }
        let Ok(cout) = r::cstr(out_name.as_bytes()) else {
            r::eprintln!("gunzip: bad output name {out_name}");
            return false;
        };
        match r::create(&cout, wronly(), 0o666) {
            Ok(fd) => (Some(fd), out_name, true),
            Err(e) => {
                r::eprintln!("gunzip: can't create {out_name}: {e}");
                return false;
            }
        }
    };

    let ok = decompress_stream(&input, &file_str, ofd, &ofile, opts);
    if created {
        if let Some(fd) = ofd {
            let _ = r::close(fd);
        }
        if !ok {
            r::eprintln!("gunzip: removing output file {ofile}");
            if let Ok(cout) = r::cstr(ofile.as_bytes()) {
                let _ = r::remove(&cout);
            }
        }
    }
    ok
}

fn run(args: r::Args) -> Result<(), &'static str> {
    let mut o = r::Opts::new(args.iter());
    let mut opts = Opts {
        to_stdout: false,
        table: false,
        settimes: false,
        verbose: false,
    };

    while let Some(c) = o.next() {
        match c {
            'D' => {}
            'c' => opts.to_stdout = true,
            't' => opts.table = true,
            'T' => opts.settimes = true,
            'v' => opts.verbose = true,
            _ => usage(),
        }
    }

    let rest = o.rest();
    if rest.is_empty() {
        opts.settimes = false;
        let input = match read_fd(r::STDIN.0) {
            Ok(d) => d,
            Err(e) => {
                r::eprintln!("gunzip: can't read <stdin>: {e}");
                return Err("errors");
            }
        };
        let ofd = if opts.table { None } else { Some(r::STDOUT.0) };
        if decompress_stream(&input, "<stdin>", ofd, "<stdout>", &opts) {
            return Ok(());
        }
        return Err("errors");
    }

    if opts.to_stdout {
        opts.settimes = false;
    }
    let mut ok = true;
    for f in rest {
        ok &= gunzip_file(f, &opts);
    }
    if ok { Ok(()) } else { Err("errors") }
}

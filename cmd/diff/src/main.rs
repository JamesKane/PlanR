//! `diff [-abcefmnruw] file1 ... file2`: differential file and directory
//! comparator, ported from 9front's `/sys/src/cmd/diff`.

#![no_std]
#![no_main]
#![allow(clippy::result_large_err)]

extern crate alloc;

use alloc::format;
use alloc::string::String;
use alloc::vec::Vec;

use diff::{BlankMode, Mode, Options, diff_bytes};
use r::{Access, Bout, DirBuf, File, OpenFlags, OpenMode, Rerr, Text, Write};

r::main!(run);

const READ: OpenMode = OpenMode {
    access: Access::Read,
    flags: OpenFlags::empty(),
};

fn usage(argv0: &[u8]) -> ! {
    r::eprintln!("usage: {} [-abcefmnrw] file1 ... file2", Text(argv0));
    r::exits(Some(b"usage"))
}

fn fatal(msg: core::fmt::Arguments<'_>) -> ! {
    r::eprintln!("diff: {msg}");
    r::exits(Some(b"error"))
}

fn run(cmdline: r::Args) -> Result<(), &'static str> {
    let mut o = r::Opts::new(cmdline.iter());
    let argv0 = o.argv0();
    let mut opts = Options::default();
    while let Some(c) = o.next() {
        match c {
            'e' => opts.mode = Mode::Ed,
            'f' => opts.mode = Mode::ForwardEd,
            'n' => opts.mode = Mode::Named,
            'c' => opts.mode = Mode::Context,
            'a' => opts.mode = Mode::All,
            'u' => opts.mode = Mode::Unified,
            'w' => opts.blank = BlankMode::IgnoreAll,
            'b' => opts.blank = BlankMode::Coalesce,
            'r' => opts.recursive = true,
            'm' => opts.multi = true,
            _ => usage(argv0),
        }
    }
    let files = o.rest();
    if files.len() < 2 {
        usage(argv0);
    }
    let last = files[files.len() - 1];
    let tsb = stat_path(last).unwrap_or_else(|| fatal(format_args!("can't stat {}", Text(last))));
    if files.len() > 2 {
        if !tsb.is_dir() {
            fatal(format_args!("not directory: {}", Text(last)));
        }
        opts.multi = true;
    } else {
        let fsb = stat_path(files[0]).unwrap_or_else(|| fatal(format_args!("can't stat {}", Text(files[0]))));
        if fsb.is_dir() && tsb.is_dir() {
            opts.multi = true;
        }
    }

    let mut out = Bout::new(r::STDOUT);
    let mut anychange = false;
    let last_str = String::from_utf8_lossy(last).into_owned();
    for &f in &files[..files.len() - 1] {
        let f_str = String::from_utf8_lossy(f).into_owned();
        if diff_paths(opts, &f_str, &last_str, 0, argv0, &mut out) {
            anychange = true;
        }
    }
    let _ = out.flush();
    if anychange { Err("some") } else { Ok(()) }
}

fn stat_path(path: &[u8]) -> Option<DirBuf> {
    if path == b"-" {
        return r::dirfstat(r::STDIN.0).ok();
    }
    let c = r::cstr(path).ok()?;
    r::dirstat(&c).ok()
}

fn read_file(path: &str) -> Vec<u8> {
    if path == "-" {
        let mut data = Vec::new();
        let mut buf = [0u8; 8192];
        while let Ok(n @ 1..) = r::read(r::STDIN.0, &mut buf) {
            data.extend_from_slice(&buf[..n]);
        }
        return data;
    }
    let c = r::cstr(path.as_bytes()).unwrap_or_else(|_| fatal(format_args!("cannot open {path}: bad name")));
    r::read_all(&c).unwrap_or_else(|_| fatal(format_args!("cannot open {path}: {Rerr}")))
}

fn join_path(dir: &str, name: &str) -> String {
    if dir == "/" {
        format!("/{name}")
    } else if dir.ends_with('/') {
        format!("{dir}{name}")
    } else {
        format!("{dir}/{name}")
    }
}

fn basename(path: &str) -> &str {
    path.rsplit('/').next().unwrap_or(path)
}

fn scandir(dir: &str, argv0: &[u8]) -> Vec<String> {
    let Ok(c) = r::cstr(dir.as_bytes()) else {
        return Vec::new();
    };
    let Ok(fd) = r::open(&c, READ) else {
        r::eprintln!("{}: can't open {dir}: {Rerr}", Text(argv0));
        return Vec::new();
    };
    let mut names: Vec<String> = match r::dirreadall(fd) {
        Ok(entries) => entries
            .into_iter()
            .filter(|e| e.name != "." && e.name != "..")
            .map(|e| e.name)
            .collect(),
        Err(_) => Vec::new(),
    };
    let _ = r::close(fd);
    names.sort();
    names
}

struct Out<'a>(&'a mut Bout<File>);

impl Write for Out<'_> {
    fn write(&mut self, buf: &[u8]) -> Result<usize, r::Error> {
        self.0.write(buf)?;
        Ok(buf.len())
    }
}

fn diff_dir(opts: Options, from: &str, to: &str, level: usize, argv0: &[u8], out: &mut Bout<File>) -> bool {
    let df = scandir(from, argv0);
    let dt = scandir(to, argv0);
    let mut fi = 0;
    let mut ti = 0;
    let mut anychange = false;
    while fi < df.len() || ti < dt.len() {
        let ord = match (df.get(fi), dt.get(ti)) {
            (Some(left), Some(right)) => left.cmp(right),
            (Some(_), None) => core::cmp::Ordering::Less,
            (None, Some(_)) => core::cmp::Ordering::Greater,
            (None, None) => break,
        };
        match ord {
            core::cmp::Ordering::Less => {
                if matches!(opts.mode, Mode::Normal | Mode::Named) {
                    let _ = out.print(format_args!("Only in {from}: {}\n", df[fi]));
                }
                fi += 1;
            }
            core::cmp::Ordering::Greater => {
                if matches!(opts.mode, Mode::Normal | Mode::Named) {
                    let _ = out.print(format_args!("Only in {to}: {}\n", dt[ti]));
                }
                ti += 1;
            }
            core::cmp::Ordering::Equal => {
                let fb = join_path(from, &df[fi]);
                let tb = join_path(to, &dt[ti]);
                if diff_paths(opts, &fb, &tb, level + 1, argv0, out) {
                    anychange = true;
                }
                fi += 1;
                ti += 1;
            }
        }
    }
    anychange
}

fn diff_paths(opts: Options, f: &str, t: &str, level: usize, argv0: &[u8], out: &mut Bout<File>) -> bool {
    let Some(fsb) = stat_path(f.as_bytes()) else {
        r::eprintln!("{}: can't stat {f}: {Rerr}", Text(argv0));
        return false;
    };
    let Some(tsb) = stat_path(t.as_bytes()) else {
        r::eprintln!("{}: can't stat {t}: {Rerr}", Text(argv0));
        return false;
    };
    if fsb.is_dir() && tsb.is_dir() {
        if opts.recursive || level == 0 {
            diff_dir(opts, f, t, level, argv0, out)
        } else {
            let _ = out.print(format_args!("Common subdirectories: {f} and {t}\n"));
            false
        }
    } else if !fsb.is_dir() && !tsb.is_dir() {
        let d1 = read_file(f);
        let d2 = read_file(t);
        diff_bytes(opts, f, &d1, t, &d2, &mut Out(out))
    } else if !fsb.is_dir() {
        let tb = join_path(t, basename(f));
        let d1 = read_file(f);
        let d2 = read_file(&tb);
        diff_bytes(opts, f, &d1, &tb, &d2, &mut Out(out))
    } else {
        let fb = join_path(f, basename(t));
        let d1 = read_file(&fb);
        let d2 = read_file(t);
        diff_bytes(opts, &fb, &d1, t, &d2, &mut Out(out))
    }
}

//! `tar {crtx}[PRTfgikmpsuvz] [archive] [file ...]`: tape archiver,
//! matching 9front's `/sys/src/cmd/tar.c`.

#![no_std]
#![no_main]
#![allow(clippy::result_large_err)]

extern crate alloc;

use alloc::format;
use alloc::string::String;
use alloc::vec::Vec;

use abi::DMDIR;
use r::{Access, DirBuf, OpenFlags, OpenMode, Write};
use tar::{EntryHeader, EntryKind, append_entry, append_eof, parse_archive};

r::main!(run);

#[derive(Clone, Copy, PartialEq, Eq)]
enum Verb {
    None,
    Toc,
    Xtract,
    Create,
    Replace,
}

#[allow(clippy::struct_excessive_bools)]
struct Config {
    verb: Verb,
    posix: bool,
    relative: bool,
    settime: bool,
    verbose: bool,
    compress: bool,
    keep_existing: bool,
    uid: u64,
    gid: u64,
    archive: Option<String>,
}

fn usage() -> ! {
    r::eprintln!("usage: tar {{crtx}}[PRTfgikmpsuvz] [archive] [file1 file2...]");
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

#[allow(clippy::case_sensitive_file_extension_comparisons)]
fn is_gzip_name(name: Option<&str>) -> bool {
    name.is_some_and(|s| s.ends_with(".tar.gz") || s.ends_with(".tgz"))
}

fn format_mode(mode: u32, is_dir: bool) -> String {
    let mut s = String::with_capacity(10);
    s.push(if is_dir { 'd' } else { '-' });
    for shift in [6, 3, 0] {
        let bits = (mode >> shift) & 7;
        s.push(if bits & 4 != 0 { 'r' } else { '-' });
        s.push(if bits & 2 != 0 { 'w' } else { '-' });
        s.push(if bits & 1 != 0 { 'x' } else { '-' });
    }
    s
}

fn matches_filter(name: &str, filters: &[String]) -> bool {
    if filters.is_empty() {
        return true;
    }
    let clean = name.trim_end_matches('/');
    for f in filters {
        let f = f.trim_end_matches('/');
        if clean == f {
            return true;
        }
        if let Some(rest) = clean.strip_prefix(f)
            && rest.starts_with('/')
        {
            return true;
        }
    }
    false
}

fn ensure_parent_dirs(path: &str) {
    let mut cur = String::new();
    let mut parts = path.split('/').peekable();
    while let Some(part) = parts.next() {
        if parts.peek().is_none() {
            break;
        }
        if !cur.is_empty() {
            cur.push('/');
        } else if path.starts_with('/') && part.is_empty() {
            cur.push('/');
            continue;
        }
        if part.is_empty() || part == "." {
            continue;
        }
        cur.push_str(part);
        if let Ok(c) = r::cstr(cur.as_bytes())
            && r::dirstat(&c).is_err()
        {
            let _ = r::create(&c, rdonly(), DMDIR | 0o775).map(r::close);
        }
    }
}

fn clean_extract_path(name: &str, relative: bool) -> String {
    let mut path = if relative && name.starts_with('/') {
        format!(".{name}")
    } else if relative && name.starts_with('#') {
        format!("./{name}")
    } else {
        String::from(name)
    };
    while path.len() > 1 && path.ends_with('/') {
        path.pop();
    }
    path
}

fn do_extract(cfg: &Config, filters: &[String]) -> Result<(), &'static str> {
    let raw = if let Some(ref path) = cfg.archive {
        let cpath = r::cstr(path.as_bytes()).map_err(|_| "bad archive path")?;
        let fd = r::open(&cpath, rdonly()).map_err(|e| {
            r::eprintln!("tar: can't open {path}: {e}");
            "open"
        })?;
        let bytes = read_fd(fd).map_err(|e| {
            r::eprintln!("tar: error reading {path}: {e}");
            let _ = r::close(fd);
            "read"
        })?;
        let _ = r::close(fd);
        bytes
    } else {
        read_fd(r::STDIN.0).map_err(|e| {
            r::eprintln!("tar: error reading archive: {e}");
            "read"
        })?
    };

    let auto_gz = raw.len() >= 2 && raw[0] == flate::GZ_MAGIC1 && raw[1] == flate::GZ_MAGIC2;
    let tar_bytes = if cfg.compress || is_gzip_name(cfg.archive.as_deref()) || auto_gz {
        flate::gzip_decompress(&raw).map_err(|e| {
            r::eprintln!("tar: gunzip failed: {e}");
            "gunzip"
        })?
    } else {
        raw
    };

    let entries = parse_archive(&tar_bytes).map_err(|e| {
        r::eprintln!("tar: {e}");
        "corrupt"
    })?;

    for entry in &entries {
        if !matches_filter(&entry.header.name, filters) {
            continue;
        }
        let path = clean_extract_path(&entry.header.name, cfg.relative);

        if cfg.verb == Verb::Toc {
            if cfg.verbose {
                let is_dir = entry.header.kind == EntryKind::Directory;
                let mode = format_mode(entry.header.mode, is_dir);
                #[allow(clippy::cast_possible_wrap)]
                let ct = r::time::ctime(entry.header.mtime as i64);
                let md = ct.get(4..16).unwrap_or("");
                let yr = ct.get(20..24).unwrap_or("");
                r::println!("{mode} {:>8}  {md} {yr} {}", entry.header.size, entry.header.name);
            } else {
                r::println!("{}", entry.header.name);
            }
            continue;
        }

        if cfg.verbose {
            r::eprintln!("{path}");
        }

        match entry.header.kind {
            EntryKind::Directory => {
                ensure_parent_dirs(&path);
                if let Ok(c) = r::cstr(path.as_bytes())
                    && r::dirstat(&c).is_err()
                {
                    let perm = DMDIR | (entry.header.mode & 0o777);
                    if let Ok(fd) = r::create(&c, rdonly(), perm) {
                        let _ = r::close(fd);
                    }
                }
            }
            EntryKind::File => {
                ensure_parent_dirs(&path);
                let c = r::cstr(path.as_bytes()).map_err(|_| "bad path")?;
                if cfg.keep_existing && r::dirstat(&c).is_ok() {
                    continue;
                }
                let perm = entry.header.mode & 0o777;
                let perm = if perm == 0 { 0o664 } else { perm };
                let fd = r::create(&c, wronly(), perm).map_err(|e| {
                    r::eprintln!("tar: can't create {path}: {e}");
                    "create"
                })?;
                let mut f = r::File(fd);
                if let Err(e) = f.write_all(&entry.data) {
                    r::eprintln!("tar: error writing {path}: {e}");
                    let _ = r::close(fd);
                    return Err("write");
                }
                if cfg.settime && entry.header.mtime != 0 {
                    let mut d = DirBuf::null();
                    #[allow(clippy::cast_possible_truncation)]
                    {
                        d.mtime = entry.header.mtime as u32;
                    }
                    d.mode = perm;
                    let _ = r::dirfwstat(fd, &d);
                }
                let _ = r::close(fd);
            }
            EntryKind::HardLink | EntryKind::SymLink | EntryKind::Other(_) => {}
        }
    }
    Ok(())
}

fn add_path(out: &mut Vec<u8>, path: &str, cfg: &Config) -> Result<(), &'static str> {
    let cpath = r::cstr(path.as_bytes()).map_err(|_| "bad path")?;
    let st = r::dirstat(&cpath).map_err(|e| {
        r::eprintln!("tar: can't stat {path}: {e}");
        "stat"
    })?;

    if st.is_dir() {
        let dir_name = if path.ends_with('/') {
            String::from(path)
        } else {
            format!("{path}/")
        };
        if cfg.verbose {
            r::eprintln!("{dir_name}");
        }
        let hdr = EntryHeader {
            name: dir_name,
            mode: st.mode & 0o777,
            uid: cfg.uid,
            gid: cfg.gid,
            size: 0,
            mtime: u64::from(st.mtime),
            kind: EntryKind::Directory,
            linkname: String::new(),
            uname: st.uid.clone(),
            gname: st.gid.clone(),
        };
        append_entry(out, &hdr, &[], cfg.posix);

        let fd = r::open(&cpath, rdonly()).map_err(|e| {
            r::eprintln!("tar: can't open {path}: {e}");
            "open"
        })?;
        let mut kids = r::dirreadall(fd).map_err(|e| {
            r::eprintln!("tar: can't read dir {path}: {e}");
            let _ = r::close(fd);
            "readdir"
        })?;
        let _ = r::close(fd);
        kids.sort_by(|a, b| a.name.cmp(&b.name));
        let prefix = path.trim_end_matches('/');
        for kid in kids {
            let child = if prefix.is_empty() || prefix == "." {
                kid.name
            } else {
                format!("{prefix}/{}", kid.name)
            };
            add_path(out, &child, cfg)?;
        }
        return Ok(());
    }

    if cfg.verbose {
        r::eprintln!("{path}");
    }
    let fd = r::open(&cpath, rdonly()).map_err(|e| {
        r::eprintln!("tar: can't open {path}: {e}");
        "open"
    })?;
    let data = read_fd(fd).map_err(|e| {
        r::eprintln!("tar: error reading {path}: {e}");
        let _ = r::close(fd);
        "read"
    })?;
    let _ = r::close(fd);

    let hdr = EntryHeader {
        name: String::from(path),
        mode: st.mode & 0o777,
        uid: cfg.uid,
        gid: cfg.gid,
        size: data.len() as u64,
        mtime: u64::from(st.mtime),
        kind: EntryKind::File,
        linkname: String::new(),
        uname: st.uid,
        gname: st.gid,
    };
    append_entry(out, &hdr, &data, cfg.posix);
    Ok(())
}

fn do_create(cfg: &Config, files: &[String]) -> Result<(), &'static str> {
    let mut out = Vec::new();
    // For `r` (replace/append) on an existing uncompressed archive file, keep
    // existing entries first.
    if cfg.verb == Verb::Replace
        && !cfg.compress
        && !is_gzip_name(cfg.archive.as_deref())
        && let Some(ref path) = cfg.archive
        && let Ok(cpath) = r::cstr(path.as_bytes())
        && let Ok(fd) = r::open(&cpath, rdonly())
    {
        if let Ok(existing) = read_fd(fd)
            && let Ok(entries) = parse_archive(&existing)
        {
            for e in &entries {
                append_entry(&mut out, &e.header, &e.data, cfg.posix);
            }
        }
        let _ = r::close(fd);
    }

    for f in files {
        add_path(&mut out, f, cfg)?;
    }
    append_eof(&mut out);

    let final_bytes = if cfg.compress || is_gzip_name(cfg.archive.as_deref()) {
        #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
        let mtime = r::time::time() as u32;
        flate::gzip_compress(&out, None, mtime, 6)
    } else {
        out
    };

    if let Some(ref path) = cfg.archive {
        let cpath = r::cstr(path.as_bytes()).map_err(|_| "bad archive path")?;
        let fd = r::create(&cpath, wronly(), 0o666).map_err(|e| {
            r::eprintln!("tar: can't create {path}: {e}");
            "create"
        })?;
        let mut f = r::File(fd);
        let res = f.write_all(&final_bytes);
        let _ = r::close(fd);
        res.map_err(|e| {
            r::eprintln!("tar: error writing {path}: {e}");
            "write"
        })?;
    } else {
        let mut f = r::STDOUT;
        f.write_all(&final_bytes).map_err(|e| {
            r::eprintln!("tar: error writing archive: {e}");
            "write"
        })?;
    }
    Ok(())
}

fn run(args: r::Args) -> Result<(), &'static str> {
    let raw_args: Vec<&[u8]> = args.iter().collect();
    if raw_args.len() < 2 {
        usage();
    }

    let mut cfg = Config {
        verb: Verb::None,
        posix: true,
        relative: true,
        settime: false,
        verbose: false,
        compress: false,
        keep_existing: false,
        uid: 0,
        gid: 0,
        archive: None,
    };

    let flags = core::str::from_utf8(raw_args[1]).unwrap_or_else(|_| usage());
    let mut pos = 2usize;
    let take_arg = |i: &mut usize| -> String {
        if *i >= raw_args.len() {
            usage();
        }
        let s = String::from_utf8_lossy(raw_args[*i]).into_owned();
        *i += 1;
        s
    };

    for ch in flags.chars() {
        match ch {
            'c' => cfg.verb = Verb::Create,
            'r' => cfg.verb = Verb::Replace,
            't' => cfg.verb = Verb::Toc,
            'x' => cfg.verb = Verb::Xtract,
            'f' => cfg.archive = Some(take_arg(&mut pos)),
            'g' => {
                let s = take_arg(&mut pos);
                cfg.gid = r::num::strtol(s.as_bytes(), 0).0.cast_unsigned();
            }
            'u' => {
                let s = take_arg(&mut pos);
                cfg.uid = r::num::strtol(s.as_bytes(), 0).0.cast_unsigned();
            }
            'i' | 's' | '-' => {}
            'k' => cfg.keep_existing = true,
            'm' => cfg.settime = false,
            'p' => cfg.posix = true,
            'P' => cfg.posix = false,
            'R' => cfg.relative = false,
            'T' => cfg.settime = true,
            'v' => cfg.verbose = true,
            'z' => cfg.compress = true,
            _ => {
                r::eprintln!("tar: unknown letter {ch}");
                usage();
            }
        }
    }

    let files: Vec<String> = raw_args[pos..]
        .iter()
        .map(|b| String::from_utf8_lossy(b).into_owned())
        .collect();

    match cfg.verb {
        Verb::Toc | Verb::Xtract => do_extract(&cfg, &files),
        Verb::Create | Verb::Replace => do_create(&cfg, &files),
        Verb::None => usage(),
    }
}

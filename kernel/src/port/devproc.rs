//! `#p`, the processes, as Plan 9's `devproc`: a directory per process,
//! named by its pid, of files that show it and control it.
//!
//! | file | |
//! |---|---|
//! | `args` | its arguments |
//! | `ctl` | `kill` ends it; `pri n` sets its priority |
//! | `fd` | its current directory, then a line per open descriptor |
//! | `mem` | its memory, read at the address as offset |
//! | `note` | a note written here is posted to it |
//! | `noteid` | its note group; writing another process's joins that |
//! | `notepg` | a note written here goes to its note group |
//! | `ns` | its name space, as `bind` and `mount` commands, one a read |
//! | `segment` | its segments |
//! | `status` | its name, user, state, times and memory, as Plan 9 lays them out |
//! | `wait` | a read waits for a child of it to exit, as `await` does |
//!
//! Every operation finds the process by pid again, and fails with
//! "process exited" once it has.

use alloc::string::String;
use alloc::sync::Arc;
use alloc::vec::Vec;
use core::fmt::Write as _;
use core::sync::atomic::{AtomicBool, AtomicU64, Ordering};

use abi::{Access, BindFlags, DMDIR, ERRMAX, OpenFlags, OpenMode, QTDIR, QTFILE, Qid};

use crate::port::chan::{self, Chan, Walkqid};
use crate::port::clock;
use crate::port::dev::{self, Dev, EVE, Entry};
use crate::port::devmnt;
use crate::port::devsrv;
use crate::port::error::{
    EBADARG, EBADCTL, EBADSPEC, EINTR, EISDIR, ENOCHILD, ENOMEM, ENONEXIST, EPERM, EPROCDIED, ETOOBIG, ETOOSMALL,
    Error, Result,
};
use crate::port::note;
use crate::port::proc::{self, Proc, State};

/// The low bits of a qid's path say which file; the rest are the pid.
const QSHIFT: u32 = 5;
/// The length of `#p/n/status` (9front `STATSIZE`: `2*28 + 12 + 9*12`).
const STATSIZE: u64 = 2 * 28 + 12 + 9 * 12;

/// A process's files, by their number less one: name, length, permissions
/// (with default `procmode = 0o640` folded in, as 9front `procgen` does).
const FILES: &[(&str, u64, u32)] = &[
    ("args", 0, 0o660),
    ("ctl", 0, 0o640),
    ("fd", 0, 0o444),
    ("mem", 0, 0o640),
    ("note", 0, 0o640),
    ("noteid", 0, 0o664),
    ("notepg", 0, 0o640),
    ("ns", 0, 0o444),
    ("ppid", 0, 0o444),
    ("segment", 0, 0o444),
    ("status", STATSIZE, 0o444),
    ("wait", 0, 0o400),
];

/// The file numbers, in `FILES`' order, plus one.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum File {
    Args = 1,
    Ctl,
    Fd,
    Mem,
    Note,
    Noteid,
    Notepg,
    Ns,
    Ppid,
    Segment,
    Status,
    Wait,
}

impl File {
    fn from_path(path: u64) -> Option<File> {
        const ALL: [File; 12] = [
            File::Args,
            File::Ctl,
            File::Fd,
            File::Mem,
            File::Note,
            File::Noteid,
            File::Notepg,
            File::Ns,
            File::Ppid,
            File::Segment,
            File::Status,
            File::Wait,
        ];
        if path < (1 << QSHIFT) {
            return None;
        }
        let i = usize::try_from(path & ((1 << QSHIFT) - 1)).ok()?;
        ALL.get(i.checked_sub(1)?).copied()
    }
}

const ROOT: Qid = Qid {
    path: 0,
    vers: 0,
    ty: QTDIR,
};

/// `#p/trace`: in the root directory, distinct from every `pid << QSHIFT`
/// (since `pid >= 1`).
const TRACE: Qid = Qid {
    path: 1,
    vers: u32::MAX,
    ty: QTFILE,
};

static TRACE_OPEN: AtomicBool = AtomicBool::new(false);

/// Remembered note group for an open `#p/n/notepg` chan (9front `procopen`).
#[derive(Debug)]
struct Notepg(u64);

fn pid_of(c: &Chan) -> u64 {
    c.qid.path >> QSHIFT
}

fn dir_qid(pid: u64) -> Qid {
    Qid {
        path: pid << QSHIFT,
        vers: 0,
        ty: QTDIR,
    }
}

fn file_qid(pid: u64, i: usize) -> Qid {
    Qid {
        path: pid << QSHIFT | (i as u64 + 1),
        vers: 0,
        ty: QTFILE,
    }
}

/// The process `c` belongs to.
fn proc_of(c: &Chan) -> Result<Arc<Proc>> {
    proc::find(pid_of(c)).ok_or_else(|| EPROCDIED.into())
}

fn root_gen(pids: &[u64], i: usize) -> Option<Entry> {
    if i == 0 {
        return Some(Entry::new("trace", TRACE, 0, 0o400));
    }
    let pid = *pids.get(i - 1)?;
    Some(Entry::new(&alloc::format!("{pid}"), dir_qid(pid), 0, DMDIR | 0o555))
}

fn file_entry(p: &Proc, pid: u64, i: usize) -> Entry {
    let (name, mut len, perm) = FILES[i];
    if i + 1 == File::Wait as usize {
        len = p.nwait() as u64;
    }
    Entry::new(name, file_qid(pid, i), len, perm)
}

fn proc_gen(c: &Chan, p: &Proc, i: usize) -> Option<Entry> {
    if i >= FILES.len() {
        return None;
    }
    Some(file_entry(p, pid_of(c), i))
}

pub(crate) struct ProcDev;

pub(crate) static PROC: ProcDev = ProcDev;

impl Dev for ProcDev {
    fn dc(&self) -> char {
        'p'
    }

    fn name(&self) -> &'static str {
        "proc"
    }

    fn attach(&self, spec: &str) -> Result<Chan> {
        if !spec.is_empty() {
            return Err(EBADSPEC.into());
        }
        Ok(Chan::new(&PROC, 0, ROOT, String::from("#p")))
    }

    fn walk(&self, c: &Chan, names: &[&str]) -> Result<Walkqid> {
        dev::devwalk(c, names, |c, name| {
            if name == ".." {
                return Ok(Some(c.child(ROOT, name)));
            }
            if c.qid.path == ROOT.path {
                if name == "trace" {
                    return Ok(Some(c.child(TRACE, name)));
                }
                // Only the pid as it is listed.
                let Ok(pid) = name.parse::<u64>() else {
                    return Ok(None);
                };
                if name != alloc::format!("{pid}") || proc::find(pid).is_none() {
                    return Ok(None);
                }
                return Ok(Some(c.child(dir_qid(pid), name)));
            }
            let p = proc_of(c)?;
            Ok((0..)
                .map_while(|i| proc_gen(c, &p, i))
                .find(|e| e.name == name)
                .map(|e| c.child(e.qid, name)))
        })
    }

    fn stat(&self, c: &Chan) -> Result<Vec<u8>> {
        let e = if c.qid.path == ROOT.path {
            Entry::new(chan::last_elem(c.name()), ROOT, 0, DMDIR | 0o555)
        } else if c.qid.path == TRACE.path {
            Entry::new("trace", TRACE, 0, 0o400)
        } else if c.qid.is_dir() {
            proc_of(c)?;
            Entry::new(&alloc::format!("{}", pid_of(c)), c.qid, 0, DMDIR | 0o555)
        } else {
            let p = proc_of(c)?;
            let i = File::from_path(c.qid.path).ok_or(ENONEXIST)? as usize - 1;
            file_entry(&p, pid_of(c), i)
        };
        Ok(e.encode_chan(c))
    }

    fn open(&self, c: Chan, mode: OpenMode) -> Result<Arc<Chan>> {
        if c.qid.is_dir() {
            if c.qid.path != ROOT.path {
                proc_of(&c)?;
            }
            return dev::open_checked(c, mode, DMDIR | 0o555);
        }
        if c.qid.path == TRACE.path {
            if mode.access != Access::Read || !mode.flags.is_empty() {
                return Err(EPERM.into());
            }
            if TRACE_OPEN.swap(true, Ordering::AcqRel) {
                return Err("already open".into());
            }
            return Ok(c.opened(mode));
        }
        let p = proc_of(&c)?;
        let file = File::from_path(c.qid.path).ok_or(ENONEXIST)?;
        let perm = FILES[file as usize - 1].2;
        let norm_access = if mode.access == Access::Exec {
            Access::Read
        } else {
            mode.access
        };
        match file {
            File::Status | File::Ppid | File::Segment | File::Ns | File::Fd => {
                if norm_access != Access::Read {
                    return Err(EPERM.into());
                }
            }
            File::Ctl | File::Args | File::Wait | File::Noteid => {
                if norm_access != Access::Read && !p.is_user() {
                    return Err(EPERM.into());
                }
            }
            File::Note | File::Mem => {
                if !p.is_user() {
                    return Err(EPERM.into());
                }
            }
            File::Notepg => {
                if !p.is_user() || norm_access != Access::Write {
                    return Err(EPERM.into());
                }
            }
        }
        let norm_mode = OpenMode {
            access: norm_access,
            flags: OpenFlags::empty(),
        };
        dev::check_open(&c, norm_mode, perm)?;
        let c = match file {
            File::Ns => c.with_aux(Arc::new(NsWalk::default())),
            File::Notepg => c.with_aux(Arc::new(Notepg(p.noteid()))),
            _ => c,
        };
        Ok(c.opened(mode))
    }

    fn close(&self, c: &Chan) {
        if c.qid.path == TRACE.path {
            TRACE_OPEN.store(false, Ordering::Release);
        }
    }

    fn read(&self, c: &Chan, buf: &mut [u8], offset: u64) -> Result<usize> {
        if c.qid.path == ROOT.path {
            let pids: Vec<u64> = proc::all().iter().map(|p| p.pid()).collect();
            return dev::dirread_gen(c, buf, offset, &|_, i| root_gen(&pids, i));
        }
        if c.qid.path == TRACE.path {
            return Ok(0);
        }
        if c.qid.is_dir() {
            let p = proc_of(c)?;
            return dev::dirread_gen(c, buf, offset, &|c, i| proc_gen(c, &p, i));
        }
        let p = proc_of(c)?;
        let text = match File::from_path(c.qid.path).ok_or(ENONEXIST)? {
            File::Args => p.args(),
            File::Ctl => alloc::format!("{:>11} ", p.pid()).into_bytes(),
            File::Fd => fds(&p)?,
            File::Mem => return mem(&p, buf, offset),
            File::Note => {
                if buf.is_empty() {
                    return Err(ETOOSMALL.into());
                }
                let Some(n) = note::take(&p) else {
                    return Ok(0);
                };
                let msg = n.text();
                let copy = msg.len().min(buf.len() - 1);
                buf[..copy].copy_from_slice(&msg[..copy]);
                buf[copy] = 0;
                return Ok(copy + 1);
            }
            File::Noteid => alloc::format!("{:>11} ", p.noteid()).into_bytes(),
            File::Ns => {
                let mut text = ns(&p, c)?;
                text.truncate(buf.len());
                buf[..text.len()].copy_from_slice(&text);
                return Ok(text.len());
            }
            File::Ppid => alloc::format!("{:>11} ", p.ppid()).into_bytes(),
            File::Segment => segments(&p),
            File::Status => status(&p).into_bytes(),
            File::Wait => return wait(&p, buf),
            File::Notepg => return Err(EPERM.into()),
        };
        Ok(dev::read_bytes(&text, buf, offset))
    }

    fn write(&self, c: &Chan, buf: &[u8], offset: u64) -> Result<usize> {
        if c.qid.is_dir() {
            return Err(EISDIR.into());
        }
        if c.qid.path == TRACE.path {
            return Err(EPERM.into());
        }
        let file = File::from_path(c.qid.path).ok_or(ENONEXIST)?;
        // `notepg` uses the noteid remembered at open (9front `procwrite`).
        if file == File::Notepg {
            if buf.len() >= ERRMAX {
                return Err(ETOOBIG.into());
            }
            let id = c.aux::<Notepg>().ok_or(EPROCDIED)?.0;
            note::post_group(id, buf);
            return Ok(buf.len());
        }
        let p = proc_of(c)?;
        let text = buf.strip_suffix(b"\n").unwrap_or(buf);
        match file {
            File::Args => {
                if offset != 0 || buf.len() >= ERRMAX {
                    return Err(ETOOBIG.into());
                }
                p.set_raw_args(buf);
            }
            File::Ctl => {
                let words: Vec<&[u8]> = text
                    .split(|&b| b == b' ' || b == b'\t')
                    .filter(|w| !w.is_empty())
                    .collect();
                match words.as_slice() {
                    [b"kill"] => {
                        if !note::kill(&p) {
                            return Err(EPERM.into());
                        }
                    }
                    // Every process is eve's, who may set any priority.
                    [b"pri", n] => p.set_pri(usize::try_from(atoi(n).max(0)).unwrap_or(0)),
                    _ => return Err(EBADCTL.into()),
                }
            }
            File::Note => {
                if buf.len() >= ERRMAX {
                    return Err(ETOOBIG.into());
                }
                if !note::post(&p, buf, note::From::User) {
                    return Err("note not posted".into());
                }
            }
            File::Noteid => {
                if offset != 0 || buf.len() >= ERRMAX {
                    return Err(ETOOBIG.into());
                }
                let id = atoi(text.trim_ascii_start());
                if id <= 0 {
                    return Err(EBADARG.into());
                }
                #[allow(clippy::cast_sign_loss)] // checked > 0
                let id = id as u64;
                if id != p.noteid() {
                    if id == p.pid() || proc::all().iter().any(|q| q.noteid() == id && q.is_user()) {
                        p.set_noteid(id);
                    } else {
                        return Err(EPERM.into());
                    }
                }
            }
            _ => return Err(EPERM.into()),
        }
        Ok(buf.len())
    }
}

/// Plan 9's `atoi`: an optional sign and the digits that follow, else 0.
fn atoi(t: &[u8]) -> i64 {
    let (neg, digits) = match t.split_first() {
        Some((b'-', rest)) => (true, rest),
        Some((b'+', rest)) => (false, rest),
        _ => (false, t),
    };
    let n = digits
        .iter()
        .take_while(|b| b.is_ascii_digit())
        .fold(0i64, |n, &b| n.saturating_mul(10).saturating_add(i64::from(b - b'0')));
    if neg { -n } else { n }
}

/// `status`: Plan 9's layout, fixed-width fields.
fn status(p: &Proc) -> String {
    let state = match p.state() {
        State::Ready => "Ready",
        State::Running => "Running",
        State::Sleeping => "Wakeme",
        State::Dead => "Moribund",
    };
    let real = (clock::now_ns() - p.started_ns()) / 1_000_000;
    let kb = p.memory().map_or(0, |m| {
        m.info()
            .iter()
            .filter(|s| s.kind != crate::port::segment::Kind::Stack)
            .map(|s| s.top - s.base)
            .sum::<u64>()
            >> 10
    });
    let mut name = p.name();
    name.truncate(27);
    let mut s = alloc::format!("{name:<28}{EVE:<28}{state:<12}");
    for n in [0, 0, real, 0, 0, 0, kb, p.pri() as u64, p.pri() as u64] {
        let _ = write!(s, "{n:>11} ");
    }
    s
}

/// `fd`: the current directory, then a line per descriptor.
fn fds(p: &Proc) -> Result<Vec<u8>> {
    let (dot, fgrp) = {
        let f = p.files().lock();
        let f = f.as_ref().ok_or(EPROCDIED)?;
        (String::from(f.dot.name()), f.fgrp.clone())
    };
    let mut s = alloc::format!("{dot}\n");
    for (fd, c) in fgrp.list() {
        let mode = match c.mode.map(|m| m.access) {
            Some(Access::Write) => "w ",
            Some(Access::ReadWrite) => "rw",
            _ => "r ",
        };
        let _ = writeln!(
            s,
            "{fd:3} {mode} {} {:4} ({:016x} {} {:02x}) {:5} {:8} {}",
            c.dev.dc(),
            c.devno,
            c.qid.path,
            c.qid.vers,
            c.qid.ty,
            0,
            c.offset.load(core::sync::atomic::Ordering::Relaxed),
            c.name()
        );
    }
    Ok(s.into_bytes())
}

/// Where a reader of `ns` has got to (Plan 9's `Mntwalk`): the id of
/// the last mount it was given, and whether it has had the `cd` line.
#[derive(Debug, Default)]
struct NsWalk {
    last: AtomicU64,
    cd_done: AtomicBool,
}

/// Plan 9's `int2flag`: a mount's flags as `bind` takes them.
fn flag_text(f: BindFlags) -> String {
    if f.bits() == 0 {
        return String::new();
    }
    let mut s = String::from("-");
    for (bit, c) in [
        (BindFlags::AFTER, 'a'),
        (BindFlags::BEFORE, 'b'),
        (BindFlags::CREATE, 'c'),
        (BindFlags::CACHE, 'C'),
    ] {
        if f.contains(bit) {
            s.push(c);
        }
    }
    s
}

/// `ns`: each read gives the next mount in the order they were made, as
/// a `bind` or `mount` command, then `cd` and the current directory,
/// then nothing; as Plan 9's.
fn ns(p: &Proc, c: &Chan) -> Result<Vec<u8>> {
    let walk = c.aux::<NsWalk>().ok_or(ENOMEM)?;
    if walk.cd_done.load(Ordering::Relaxed) {
        return Ok(Vec::new());
    }
    let (pgrp, dot) = {
        let f = p.files().lock();
        let f = f.as_ref().ok_or(EPROCDIED)?;
        (f.pgrp.clone(), String::from(f.dot.name()))
    };
    let Some(entry) = pgrp.next_entry(walk.last.load(Ordering::Relaxed)) else {
        walk.cd_done.store(true, Ordering::Relaxed);
        return Ok(alloc::format!("cd {}\n", chan::quote(&dot, false)).into_bytes());
    };
    let mount = &entry.mount;
    walk.last.store(mount.id, Ordering::Relaxed);
    let flag = flag_text(mount.flags);
    let from = chan::quote(&entry.from, false);
    let line = match devmnt::transport(&mount.to).filter(|_| mount.to.name() == "#M") {
        Some(t) => {
            let src = devsrv::name_of(t).unwrap_or_else(|| String::from(t.name()));
            let src = chan::quote(&src, false);
            match mount.spec.as_deref().filter(|s| !s.is_empty()) {
                Some(spec) => alloc::format!("mount {flag} {src} {from} {}\n", chan::quote(spec, false)),
                None => alloc::format!("mount {flag} {src} {from}\n"),
            }
        }
        None => alloc::format!("bind {flag} {} {from}\n", chan::quote(mount.to.name(), false)),
    };
    Ok(line.into_bytes())
}

/// `segment`: a line per segment.
fn segments(p: &Proc) -> Vec<u8> {
    let mut s = String::new();
    for g in p.memory().map(|m| m.info()).unwrap_or_default() {
        let _ = writeln!(
            s,
            "{:<6} {}{} {:016x} {:016x} {:4}",
            g.kind.name(),
            if g.ronly { 'R' } else { ' ' },
            if g.cexec { 'C' } else { ' ' },
            g.base,
            g.top,
            g.refs
        );
    }
    s.into_bytes()
}

/// `mem`: the bytes at address `offset`.
fn mem(p: &Proc, buf: &mut [u8], offset: u64) -> Result<usize> {
    let m = p.memory().ok_or(EPROCDIED)?;
    m.read(offset, buf).map_err(Error::from)?;
    Ok(buf.len())
}

/// `wait`: the next wait message of a child of `p`.
fn wait(p: &Proc, buf: &mut [u8]) -> Result<usize> {
    let s = proc::sleepable().ok_or(EINTR)?;
    let w = proc::await_of(p, &s)?.ok_or(ENOCHILD)?;
    Ok(abi::format_waitmsg(w.pid, w.times, &w.msg, buf))
}

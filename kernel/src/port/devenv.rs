//! `#e`, the environment: one directory of variables, each a file whose
//! contents are its value. Each process's environment is its [`Egrp`];
//! the device serves the caller's.

use alloc::string::String;
use alloc::sync::Arc;
use alloc::vec::Vec;
use core::sync::atomic::{AtomicU32, AtomicU64, Ordering};

use abi::{Access, DMDIR, OpenFlags, OpenMode, QTDIR, QTFILE, Qid};

use crate::port::chan::{self, Chan, Walkqid};
use crate::port::dev::{self, Dev, Entry};
use crate::port::error::{EBADARG, EBADCHAR, EEXIST, ENONEXIST, EPERM, ETOOBIG, ETOOLONG, Result};
use crate::port::lock::SpinLock;
use crate::port::pgrp;

/// The largest value.
const VALUE_MAX: u64 = 16 << 20;
/// The longest name (9front: `sizeof(up->genbuf) - 1`).
const NAME_MAX: usize = 127;
/// The most variables.
const VARS_MAX: usize = 1024;

#[derive(Debug, Clone)]
struct Var {
    name: String,
    value: Vec<u8>,
    qid: Qid,
}

/// An environment.
#[derive(Debug)]
pub(crate) struct Egrp {
    vars: SpinLock<Vec<Var>>,
    /// The next variable's qid path; 0 is the directory.
    next: AtomicU64,
    /// Directory version, incremented on create/remove (9front `eg->vers`).
    vers: AtomicU32,
}

/// Global kernel-configuration environment (`#ec`, 9front `confegrp`).
static CONF_EGRP: SpinLock<Option<Arc<Egrp>>> = SpinLock::new(None);

fn conf_egrp() -> Arc<Egrp> {
    CONF_EGRP.lock().get_or_insert_with(Egrp::new).clone()
}

/// Sets a variable in `#ec` (9front `ksetenv(..., 1)` into `confegrp`).
pub(crate) fn set_conf(name: &str, value: &[u8]) {
    conf_egrp().set(name, value);
}

fn is_conf(eg: &Arc<Egrp>) -> bool {
    CONF_EGRP.lock().as_ref().is_some_and(|c| Arc::ptr_eq(eg, c))
}

impl Egrp {
    pub(crate) fn new() -> Arc<Egrp> {
        Arc::new(Egrp {
            vars: SpinLock::new(Vec::new()),
            next: AtomicU64::new(1),
            vers: AtomicU32::new(0),
        })
    }

    fn vers(&self) -> u32 {
        self.vers.load(Ordering::Relaxed)
    }

    /// Sets `name` to `value`, making it if need be, as Plan 9's
    /// `ksetenv`: for the kernel, which sets the boot process's.
    pub(crate) fn set(&self, name: &str, value: &[u8]) {
        let mut vars = self.vars.lock();
        if let Some(v) = vars.iter_mut().find(|v| v.name == name) {
            v.value = value.to_vec();
            v.qid.vers += 1;
            return;
        }
        let qid = Qid {
            path: self.next.fetch_add(1, Ordering::Relaxed),
            vers: 0,
            ty: QTFILE,
        };
        vars.push(Var {
            name: String::from(name),
            value: value.to_vec(),
            qid,
        });
        self.vers.fetch_add(1, Ordering::Relaxed);
    }

    /// A copy, for `rfork(RFENVG)`.
    pub(crate) fn copy(&self) -> Arc<Egrp> {
        Arc::new(Egrp {
            vars: SpinLock::new(self.vars.lock().clone()),
            next: AtomicU64::new(self.next.load(Ordering::Relaxed)),
            vers: AtomicU32::new(self.vers.load(Ordering::Relaxed)),
        })
    }
}

pub(crate) struct Env;

pub(crate) static ENV: Env = Env;

const DIR: Qid = Qid {
    path: 0,
    vers: 0,
    ty: QTDIR,
};

fn egrp_of(c: &Chan) -> Result<Arc<Egrp>> {
    if let Some(eg) = c.aux_arc::<Egrp>() {
        return Ok(eg);
    }
    pgrp::egrp()
}

fn var_perm(eg: &Arc<Egrp>) -> u32 {
    if is_conf(eg) { 0o664 } else { 0o666 }
}

fn entry(v: &Var, perm: u32) -> Entry {
    Entry::new(&v.name, v.qid, v.value.len() as u64, perm)
}

fn dirgen(c: &Chan, i: usize) -> Option<Entry> {
    let eg = egrp_of(c).ok()?;
    let perm = var_perm(&eg);
    eg.vars.lock().get(i).map(|v| entry(v, perm))
}

/// Runs `f` on the variable `c` names.
fn with_var<T>(c: &Chan, f: impl FnOnce(&Arc<Egrp>, &mut Var) -> Result<T>) -> Result<T> {
    let e = egrp_of(c)?;
    let mut vars = e.vars.lock();
    let v = vars.iter_mut().find(|v| v.qid.path == c.qid.path).ok_or(ENONEXIST)?;
    f(&e, v)
}

impl Dev for Env {
    fn dc(&self) -> char {
        'e'
    }

    fn name(&self) -> &'static str {
        "env"
    }

    fn attach(&self, spec: &str) -> Result<Chan> {
        match spec {
            "" => Ok(Chan::new(&ENV, 0, DIR, String::from("#e"))),
            "c" => Ok(Chan::new(&ENV, 0, DIR, String::from("#ec")).with_aux(conf_egrp())),
            _ => Err(EBADARG.into()),
        }
    }

    fn walk(&self, c: &Chan, names: &[&str]) -> Result<Walkqid> {
        dev::walk_gen(c, names, &dirgen, &dev::flat(DIR))
    }

    fn stat(&self, c: &Chan) -> Result<Vec<u8>> {
        if c.qid.is_dir() {
            let eg = egrp_of(c)?;
            let qid = Qid { vers: eg.vers(), ..DIR };
            return Ok(Entry::new(chan::last_elem(c.name()), qid, 0, DMDIR | 0o775).encode_chan(c));
        }
        with_var(c, |eg, v| Ok(entry(v, var_perm(eg)).encode_chan(c)))
    }

    fn open(&self, mut c: Chan, mode: OpenMode) -> Result<Arc<Chan>> {
        let eg = egrp_of(&c)?;
        if c.qid.is_dir() {
            if mode.access != Access::Read || !mode.flags.is_empty() {
                return Err(EPERM.into());
            }
        } else {
            let trunc = mode.flags.contains(OpenFlags::TRUNC);
            let mut vars = eg.vars.lock();
            let v = vars.iter_mut().find(|v| v.qid.path == c.qid.path).ok_or(ENONEXIST)?;
            if trunc && !v.value.is_empty() {
                v.value.clear();
                v.qid.vers += 1;
            }
            c.qid.vers = v.qid.vers;
        }
        Ok(c.with_aux(eg).opened(mode))
    }

    fn create(&self, dir: Chan, name: &str, mode: OpenMode, perm: u32) -> Result<Arc<Chan>> {
        if !dir.qid.is_dir() || perm & DMDIR != 0 {
            return Err(EPERM.into());
        }
        if name.len() > NAME_MAX {
            return Err(ETOOLONG.into());
        }
        if name.contains('/') {
            return Err(EBADCHAR.into());
        }
        let e = egrp_of(&dir)?;
        let qid = {
            let mut vars = e.vars.lock();
            if vars.iter().any(|v| v.name == name) {
                return Err(EEXIST.into());
            }
            if vars.len() >= VARS_MAX {
                return Err("too many environment variables".into());
            }
            let qid = Qid {
                path: e.next.fetch_add(1, Ordering::Relaxed),
                vers: 0,
                ty: QTFILE,
            };
            vars.push(Var {
                name: String::from(name),
                value: Vec::new(),
                qid,
            });
            e.vers.fetch_add(1, Ordering::Relaxed);
            qid
        };
        Ok(dir.child(qid, name).with_aux(e).opened(mode))
    }

    fn read(&self, c: &Chan, buf: &mut [u8], offset: u64) -> Result<usize> {
        if c.qid.is_dir() {
            return dev::dirread_gen(c, buf, offset, &dirgen);
        }
        with_var(c, |_, v| Ok(dev::read_bytes(&v.value, buf, offset)))
    }

    fn write(&self, c: &Chan, buf: &[u8], offset: u64) -> Result<usize> {
        if c.qid.is_dir() {
            return Err(EPERM.into());
        }
        let end = offset
            .checked_add(buf.len() as u64)
            .filter(|&e| e <= VALUE_MAX)
            .ok_or(ETOOBIG)?;
        with_var(c, |_, v| {
            #[allow(clippy::cast_possible_truncation)] // at most VALUE_MAX
            let (start, end) = (offset as usize, end as usize);
            if v.value.len() < end {
                v.value.resize(end, 0);
            }
            v.value[start..end].copy_from_slice(buf);
            v.qid.vers += 1;
            Ok(buf.len())
        })
    }

    fn remove(&self, c: &Chan) -> Result<()> {
        if c.qid.is_dir() {
            return Err(EPERM.into());
        }
        let e = egrp_of(c)?;
        let gone = {
            let mut vars = e.vars.lock();
            let i = vars.iter().position(|v| v.qid.path == c.qid.path).ok_or(ENONEXIST)?;
            e.vers.fetch_add(1, Ordering::Relaxed);
            vars.remove(i)
        };
        drop(gone);
        Ok(())
    }
}

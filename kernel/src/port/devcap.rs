//! `#¤` (`devcap`): Plan R's capability device (`cap(3)`), modernized to
//! `HMAC-SHA256` per ADR 0012.
//!
//! Exposes:
//! - `#¤/caphash` (hostowner-only write): registers a 32-byte `HMAC-SHA256`
//!   capability hash valid for 60 seconds (single-use).
//! - `#¤/capuse` (world-writable): accepts `"from@to@secret"` UTF-8 text;
//!   verifies that the caller's `/dev/user` equals `from` (or `from == "*"`
//!   if caller is hostowner), verifies `HMAC-SHA256(secret, "from@to")` in
//!   constant time against a registered `caphash`, consumes the hash, and
//!   switches the calling process's `/dev/user` to `to`.

use alloc::format;
use alloc::string::String;
use alloc::vec::Vec;

use abi::{DMDIR, OpenMode, QTDIR, QTFILE, Qid};
use sec::ct::{ct_eq, zeroize};
use sec::hmac::hmac_sha256;

use crate::port::chan::{self, Chan, Walkqid};
use crate::port::clock;
use crate::port::dev::{self, Dev, EVE, Entry};
use crate::port::error::{EBADARG, EBADSPEC, ENONEXIST, EPERM, Result};
use crate::port::lock::SpinLock;
use crate::port::proc;

const QDIR: u64 = 0;
const QCAPHASH: u64 = 1;
const QCAPUSE: u64 = 2;

const MAX_CAPS: usize = 64;
const CAP_TTL_NS: u64 = 60_000_000_000;

struct CapHash {
    hash: [u8; 32],
    expires_ns: u64,
}

impl Drop for CapHash {
    fn drop(&mut self) {
        zeroize(&mut self.hash);
    }
}

static CAPS: SpinLock<Vec<CapHash>> = SpinLock::new(Vec::new());

const DIR_QID: Qid = Qid {
    path: QDIR,
    vers: 0,
    ty: QTDIR,
};

fn cap_entry(i: usize) -> Option<Entry> {
    match i {
        0 => Some(Entry::new(
            "caphash",
            Qid {
                path: QCAPHASH,
                vers: 0,
                ty: QTFILE,
            },
            0,
            0o200,
        )),
        1 => Some(Entry::new(
            "capuse",
            Qid {
                path: QCAPUSE,
                vers: 0,
                ty: QTFILE,
            },
            0,
            0o222,
        )),
        _ => None,
    }
}

fn dirgen(_: &Chan, i: usize) -> Option<Entry> {
    cap_entry(i)
}

fn is_hostowner() -> bool {
    proc::current().is_some_and(|p| p.username() == EVE)
}

pub(crate) struct CapDev;

pub(crate) static CAP: CapDev = CapDev;

impl Dev for CapDev {
    fn dc(&self) -> char {
        '¤'
    }

    fn name(&self) -> &'static str {
        "cap"
    }

    fn attach(&self, spec: &str) -> Result<Chan> {
        if !spec.is_empty() {
            return Err(EBADSPEC.into());
        }
        Ok(Chan::new(&CAP, 0, DIR_QID, String::from("#¤")))
    }

    fn walk(&self, c: &Chan, names: &[&str]) -> Result<Walkqid> {
        dev::walk_gen(c, names, &dirgen, &dev::flat(DIR_QID))
    }

    fn stat(&self, c: &Chan) -> Result<Vec<u8>> {
        if c.qid.path == QDIR {
            return Ok(Entry::new(chan::last_elem(c.name()), DIR_QID, 0, DMDIR | 0o555).encode_chan(c));
        }
        let e = match c.qid.path {
            QCAPHASH => cap_entry(0).ok_or(ENONEXIST)?,
            QCAPUSE => cap_entry(1).ok_or(ENONEXIST)?,
            _ => return Err(ENONEXIST.into()),
        };
        Ok(e.encode_chan(c))
    }

    fn open(&self, c: Chan, mode: OpenMode) -> Result<alloc::sync::Arc<Chan>> {
        let perm = match c.qid.path {
            QDIR => DMDIR | 0o555,
            QCAPHASH => {
                if !is_hostowner() {
                    return Err(EPERM.into());
                }
                0o200
            }
            QCAPUSE => 0o222,
            _ => return Err(ENONEXIST.into()),
        };
        dev::open_checked(c, mode, perm)
    }

    fn read(&self, c: &Chan, buf: &mut [u8], offset: u64) -> Result<usize> {
        if c.qid.path == QDIR {
            dev::dirread_gen(c, buf, offset, &dirgen)
        } else {
            Err(EPERM.into())
        }
    }

    fn write(&self, c: &Chan, buf: &[u8], _offset: u64) -> Result<usize> {
        let now = clock::now_ns();
        match c.qid.path {
            QCAPHASH => {
                if !is_hostowner() {
                    return Err(EPERM.into());
                }
                let hash: [u8; 32] = buf.try_into().map_err(|_| EBADARG)?;
                let mut g = CAPS.lock();
                g.retain(|c| c.expires_ns > now);
                if g.len() >= MAX_CAPS {
                    g.remove(0);
                }
                g.push(CapHash {
                    hash,
                    expires_ns: now.saturating_add(CAP_TTL_NS),
                });
                Ok(buf.len())
            }
            QCAPUSE => {
                let text = core::str::from_utf8(buf).map_err(|_| EBADARG)?.trim_end_matches('\0');
                let mut parts = text.splitn(3, '@');
                let from = parts.next().ok_or(EBADARG)?;
                let to = parts.next().ok_or(EBADARG)?;
                let key = parts.next().ok_or(EBADARG)?;
                if from.is_empty() || to.is_empty() || key.is_empty() || to.len() > 64 {
                    return Err(EBADARG.into());
                }
                let me = proc::current().ok_or(EPERM)?;
                let cur_user = me.username();
                if from != cur_user && !(from == "*" && cur_user == EVE) {
                    return Err(EPERM.into());
                }
                let pair = format!("{from}@{to}");
                let want = hmac_sha256(key.as_bytes(), pair.as_bytes());

                let mut g = CAPS.lock();
                g.retain(|c| c.expires_ns > now);
                let mut matched = None;
                for (i, entry) in g.iter().enumerate() {
                    if ct_eq(&entry.hash, &want) {
                        matched = Some(i);
                    }
                }
                let Some(idx) = matched else {
                    return Err("invalid capability".into());
                };
                g.swap_remove(idx);
                drop(g);

                me.set_username(to);
                Ok(buf.len())
            }
            _ => Err(EPERM.into()),
        }
    }
}

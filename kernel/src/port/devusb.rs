//! `#u`, the Plan 9 USB host controller interface (`#u/usb/ctl`,
//! `#u/usb/epN.M/{ctl,data}`).

use alloc::collections::BTreeMap;
use alloc::format;
use alloc::string::String;
use alloc::sync::Arc;
use alloc::vec;
use alloc::vec::Vec;
use core::fmt::Write as _;

use abi::{DMDIR, OpenMode, QTDIR, QTFILE, Qid};

use crate::port::chan::{self, Chan, Walkqid};
use crate::port::dev::{self, Dev, Entry};
use crate::port::devmgr::Gate;
use crate::port::error::{EBADARG, EBADCTL, EBADSPEC, ENONEXIST, EPERM, Result};
use crate::port::lock::SpinLock;

pub(crate) struct Usb;
pub(crate) static USB: Usb = Usb;

/// Transfer type of a USB endpoint.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum EpKind {
    Control,
    InterruptIn,
}

impl EpKind {
    const fn as_str(self) -> &'static str {
        match self {
            Self::Control => "control",
            Self::InterruptIn => "interrupt",
        }
    }
}

/// Host controller callbacks for one USB device slot / endpoint.
pub(crate) trait UsbEndpointOps: Send + Sync {
    fn speed(&self) -> &'static str;
    fn max_packet(&self) -> u16;
    fn control_xfer(&self, setup: [u8; 8], data: &mut [u8]) -> Result<usize>;
    fn intr_read(&self, buf: &mut [u8]) -> Result<usize>;
    fn open_intr_in(&self, ep_num: u8, max_pkt: u16, interval: u8) -> Result<String>;
}

/// One published USB endpoint (`ep<slot>.<ep>`).
pub(crate) struct UsbEndpoint {
    pub(crate) kind: EpKind,
    pub(crate) ops: Arc<dyn UsbEndpointOps>,
    /// Buffered IN data from the most recent control SETUP write on ep0.
    ctrl_in: SpinLock<Vec<u8>>,
}

impl UsbEndpoint {
    fn format_ctl(&self) -> String {
        let dir = match self.kind {
            EpKind::Control => "rw",
            EpKind::InterruptIn => "r",
        };
        format!(
            "enabled {} {} speed {} maxpkt {}\n",
            self.kind.as_str(),
            dir,
            self.ops.speed(),
            self.ops.max_packet()
        )
    }

    pub(crate) fn write_data(&self, buf: &[u8]) -> Result<usize> {
        if self.kind != EpKind::Control {
            return Err(EPERM.into());
        }
        if buf.len() < 8 {
            return Err(EBADARG.into());
        }
        let setup: [u8; 8] = buf[..8].try_into().map_err(|_| EBADARG)?;
        let req_type = setup[0];
        let wlen = usize::from(u16::from_le_bytes([setup[6], setup[7]]));
        if req_type & 0x80 != 0 {
            // Device-to-host IN control transfer: perform now and stash payload for subsequent read.
            let mut resp = vec![0u8; wlen];
            let got = self.ops.control_xfer(setup, &mut resp)?;
            resp.truncate(got);
            *self.ctrl_in.lock() = resp;
            Ok(buf.len())
        } else {
            // Host-to-device OUT control transfer.
            let mut out = buf[8..].to_vec();
            out.resize(wlen, 0);
            let _ = self.ops.control_xfer(setup, &mut out)?;
            self.ctrl_in.lock().clear();
            Ok(buf.len())
        }
    }

    pub(crate) fn read_data(&self, buf: &mut [u8]) -> Result<usize> {
        match self.kind {
            EpKind::Control => {
                let mut st = self.ctrl_in.lock();
                if st.is_empty() {
                    return Ok(0);
                }
                let take = st.len().min(buf.len());
                buf[..take].copy_from_slice(&st[..take]);
                st.drain(..take);
                Ok(take)
            }
            EpKind::InterruptIn => self.ops.intr_read(buf),
        }
    }

    pub(crate) fn write_ctl(&self, cmd: &str) -> Result<()> {
        let words: Vec<&str> = cmd.split_ascii_whitespace().collect();
        match words.as_slice() {
            ["open_ep", ep_s, maxpkt_s, interval_s] => {
                let ep_num: u8 = ep_s.parse().map_err(|_| EBADCTL)?;
                let max_pkt: u16 = maxpkt_s.parse().map_err(|_| EBADCTL)?;
                let interval: u8 = interval_s.parse().map_err(|_| EBADCTL)?;
                let _ = self.ops.open_intr_in(ep_num, max_pkt, interval)?;
                Ok(())
            }
            _ => Err(EBADCTL.into()),
        }
    }
}

static ENDPOINTS: SpinLock<BTreeMap<String, Arc<Gate<UsbEndpoint>>>> = SpinLock::new(BTreeMap::new());

/// Registers a USB endpoint (`ep1.0`, `ep1.1`, …) under `#u/usb/`.
pub(crate) fn register_ep(name: &str, kind: EpKind, ops: Arc<dyn UsbEndpointOps>) -> Arc<Gate<UsbEndpoint>> {
    let ep = UsbEndpoint {
        kind,
        ops,
        ctrl_in: SpinLock::new(Vec::new()),
    };
    let gate = Arc::new(Gate::new(ep));
    ENDPOINTS.lock().insert(String::from(name), Arc::clone(&gate));
    gate
}

/// Removes an endpoint from `#u/usb/` and returns its gate so callers can
/// revoke it outside their own locks (preventing lock-order deadlocks).
pub(crate) fn take_ep(name: &str) -> Option<Arc<Gate<UsbEndpoint>>> {
    ENDPOINTS.lock().remove(name)
}

/// Removes and closes a USB endpoint on detach.
#[allow(dead_code)]
pub(crate) fn unregister_ep(name: &str) {
    if let Some(gate) = take_ep(name) {
        gate.close();
    }
}

/// Looks up a published USB endpoint gate (used by in-kernel tests).
pub(crate) fn get_ep(name: &str) -> Option<Arc<Gate<UsbEndpoint>>> {
    ENDPOINTS.lock().get(name).cloned()
}

/// Lists all registered endpoint names.
pub(crate) fn ep_names() -> Vec<String> {
    ENDPOINTS.lock().keys().cloned().collect()
}

const Q_ROOT: u64 = 0;
const Q_USB_DIR: u64 = 1;
const Q_USB_CTL: u64 = 2;
const Q_EP_DIR: u64 = 3;
const Q_EP_CTL: u64 = 4;
const Q_EP_DATA: u64 = 5;

fn hash_name(name: &str) -> u64 {
    let mut h = 0xcbf2_9ce4_8422_2325u64;
    for b in name.bytes() {
        h ^= u64::from(b);
        h = h.wrapping_mul(0x0000_0100_0000_01b3);
    }
    h << 16
}

fn mk_qid(ep: &str, kind: u64, dir: bool) -> Qid {
    Qid {
        path: (if ep.is_empty() { 0 } else { hash_name(ep) }) | (kind & 0xffff),
        vers: 0,
        ty: if dir { QTDIR } else { QTFILE },
    }
}

const ROOT_QID: Qid = Qid {
    path: Q_ROOT,
    vers: 0,
    ty: QTDIR,
};

const USB_DIR_QID: Qid = Qid {
    path: Q_USB_DIR,
    vers: 0,
    ty: QTDIR,
};

fn ep_from_chan(c: &Chan) -> Option<String> {
    c.aux::<String>().map(|s| String::from(s.as_str()))
}

fn dirgen(c: &Chan, i: usize) -> Option<Entry> {
    match c.qid.path & 0xffff {
        Q_ROOT => {
            if i == 0 {
                Some(Entry::new("usb", USB_DIR_QID, 0, DMDIR | 0o555))
            } else {
                None
            }
        }
        Q_USB_DIR => {
            if i == 0 {
                return Some(Entry::new("ctl", mk_qid("", Q_USB_CTL, false), 0, 0o444));
            }
            let eps = ENDPOINTS.lock();
            let name = eps.keys().nth(i - 1)?;
            Some(Entry::new(name, mk_qid(name, Q_EP_DIR, true), 0, DMDIR | 0o555))
        }
        Q_EP_DIR => {
            let name = ep_from_chan(c)?;
            match i {
                0 => Some(Entry::new("ctl", mk_qid(&name, Q_EP_CTL, false), 0, 0o664)),
                1 => Some(Entry::new("data", mk_qid(&name, Q_EP_DATA, false), 0, 0o660)),
                _ => None,
            }
        }
        _ => None,
    }
}

impl Dev for Usb {
    fn dc(&self) -> char {
        'u'
    }

    fn name(&self) -> &'static str {
        "usb"
    }

    fn attach(&self, spec: &str) -> Result<Chan> {
        if !spec.is_empty() {
            return Err(EBADSPEC.into());
        }
        Ok(Chan::new(&USB, 0, ROOT_QID, String::from("#u")))
    }

    fn walk(&self, c: &Chan, names: &[&str]) -> Result<Walkqid> {
        dev::devwalk(c, names, |cur, name| {
            if name == ".." {
                let next_qid = match cur.qid.path & 0xffff {
                    Q_EP_DIR | Q_EP_CTL | Q_EP_DATA => USB_DIR_QID,
                    _ => ROOT_QID,
                };
                return Ok(Some(cur.child(next_qid, name).with_aux(Arc::new(String::new()))));
            }
            let mut idx = 0;
            while let Some(e) = dirgen(cur, idx) {
                if e.name == name {
                    let mut next = cur.child(e.qid, name);
                    if (cur.qid.path & 0xffff) == Q_USB_DIR && e.qid.is_dir() {
                        next = next.with_aux(Arc::new(e.name));
                    }
                    return Ok(Some(next));
                }
                idx += 1;
            }
            Ok(None)
        })
    }

    fn stat(&self, c: &Chan) -> Result<Vec<u8>> {
        let e = match c.qid.path & 0xffff {
            Q_ROOT => Entry::new(chan::last_elem(c.name()), ROOT_QID, 0, DMDIR | 0o555),
            Q_USB_DIR => Entry::new("usb", USB_DIR_QID, 0, DMDIR | 0o555),
            Q_USB_CTL => Entry::new("ctl", c.qid, 0, 0o444),
            Q_EP_DIR => {
                let name = ep_from_chan(c).ok_or(ENONEXIST)?;
                Entry::new(&name, c.qid, 0, DMDIR | 0o555)
            }
            Q_EP_CTL => Entry::new("ctl", c.qid, 0, 0o664),
            Q_EP_DATA => Entry::new("data", c.qid, 0, 0o660),
            _ => return Err(ENONEXIST.into()),
        };
        Ok(e.encode_chan(c))
    }

    fn open(&self, c: Chan, mode: OpenMode) -> Result<Arc<Chan>> {
        let perm = match c.qid.path & 0xffff {
            Q_ROOT | Q_USB_DIR | Q_EP_DIR => DMDIR | 0o555,
            Q_USB_CTL => 0o444,
            Q_EP_CTL => 0o664,
            Q_EP_DATA => 0o660,
            _ => return Err(ENONEXIST.into()),
        };
        dev::open_checked(c, mode, perm)
    }

    fn read(&self, c: &Chan, buf: &mut [u8], offset: u64) -> Result<usize> {
        if c.qid.is_dir() {
            return dev::dirread_gen(c, buf, offset, &dirgen);
        }
        match c.qid.path & 0xffff {
            Q_USB_CTL => {
                let eps = ENDPOINTS.lock();
                let mut out = String::new();
                for (name, gate) in eps.iter() {
                    if let Ok(ep) = gate.enter() {
                        let _ = write!(out, "{name}: {}", ep.format_ctl());
                    }
                }
                Ok(dev::read_bytes(out.as_bytes(), buf, offset))
            }
            Q_EP_CTL => {
                let name = ep_from_chan(c).ok_or(ENONEXIST)?;
                let gate = get_ep(&name).ok_or(ENONEXIST)?;
                let ep = gate.enter()?;
                let text = ep.format_ctl();
                Ok(dev::read_bytes(text.as_bytes(), buf, offset))
            }
            Q_EP_DATA => {
                let name = ep_from_chan(c).ok_or(ENONEXIST)?;
                let gate = get_ep(&name).ok_or(ENONEXIST)?;
                let ep = gate.enter()?;
                ep.read_data(buf)
            }
            _ => Err(ENONEXIST.into()),
        }
    }

    fn write(&self, c: &Chan, buf: &[u8], _offset: u64) -> Result<usize> {
        match c.qid.path & 0xffff {
            Q_EP_CTL => {
                let name = ep_from_chan(c).ok_or(ENONEXIST)?;
                let gate = get_ep(&name).ok_or(ENONEXIST)?;
                let ep = gate.enter()?;
                let cmd = core::str::from_utf8(buf).map_err(|_| EBADCTL)?;
                ep.write_ctl(cmd)?;
                Ok(buf.len())
            }
            Q_EP_DATA => {
                let name = ep_from_chan(c).ok_or(ENONEXIST)?;
                let gate = get_ep(&name).ok_or(ENONEXIST)?;
                let ep = gate.enter()?;
                ep.write_data(buf)
            }
            _ => Err(EPERM.into()),
        }
    }
}

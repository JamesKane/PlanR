//! `#l` (`devether`): kernel Ethernet device class.
//!
//! Exposes each registered NIC as `#l/etherN/{clone,addr,stats,ifstats,0..M/{ctl,data,stats,ifstats,type}}`
//! matching Plan 9 / 9front's `#l` interface. Hardware drivers implement
//! [`NetDevice`] and register behind a revocable [`Gate<NetUnit>`].

use alloc::collections::VecDeque;
use alloc::format;
use alloc::string::String;
use alloc::sync::Arc;
use alloc::vec::Vec;

use abi::{DMDIR, OpenMode, QTDIR, QTFILE, Qid};

use crate::port::chan::{self, Chan, Walkqid};
use crate::port::dev::{self, Dev, Entry};
use crate::port::devmgr::Gate;
use crate::port::error::{EBADARG, EBADCTL, EBADSPEC, EHUNGUP, ENONEXIST, EPERM, Result};
use crate::port::lock::SpinLock;
use crate::port::proc::{self, Rendez};

const MAX_RX_FRAMES: usize = 64;

/// Hardware Ethernet driver backend registered with `#l`.
pub(crate) trait NetDevice: Send + Sync {
    /// 6-byte hardware MAC address.
    fn mac(&self) -> [u8; 6];
    /// Human-readable driver/controller name.
    fn model(&self) -> &'static str;
    /// Transmits one raw Ethernet II frame (`14..=1518` bytes).
    fn transmit(&self, frame: &[u8]) -> Result<()>;
    /// Polls one received Ethernet II frame from the hardware RX ring, if any.
    fn poll_rx(&self) -> Option<Vec<u8>>;
}

struct EtherConv {
    ethertype: Option<i32>,
    promiscuous: bool,
    nonblocking: bool,
    rx: VecDeque<Vec<u8>>,
    in_packets: u64,
    out_packets: u64,
}

impl EtherConv {
    fn new() -> Self {
        Self {
            ethertype: None,
            promiscuous: false,
            nonblocking: false,
            rx: VecDeque::new(),
            in_packets: 0,
            out_packets: 0,
        }
    }

    fn matches(&self, frame: &[u8]) -> bool {
        if frame.len() < 14 {
            return false;
        }
        let Some(want) = self.ethertype else {
            return false;
        };
        if want < 0 || self.promiscuous {
            return true;
        }
        let etype = i32::from(u16::from_be_bytes([frame[12], frame[13]]));
        etype == want
    }
}

struct UnitStats {
    in_packets: u64,
    out_packets: u64,
    in_bytes: u64,
    out_bytes: u64,
}

/// Live Ethernet interface protected by a [`Gate`].
pub(crate) struct NetUnit {
    pub(crate) name: String,
    pub(crate) mac: [u8; 6],
    dev: Arc<dyn NetDevice>,
    convs: SpinLock<Vec<EtherConv>>,
    stats: SpinLock<UnitStats>,
    rx_wait: Rendez,
}

impl NetUnit {
    /// Driver/controller model string (e.g. `"virtio-net"`, `"rge"`).
    pub(crate) fn model(&self) -> &'static str {
        self.dev.model()
    }

    /// Transmits a frame, filling in this interface's source MAC when zeroed.
    pub(crate) fn transmit(&self, frame: &[u8]) -> Result<()> {
        if frame.len() < 14 || frame.len() > 1518 {
            return Err(EBADARG.into());
        }
        let mut owned = frame.to_vec();
        if owned[6..12] == [0u8; 6] {
            owned[6..12].copy_from_slice(&self.mac);
        }
        self.dev.transmit(&owned)?;
        {
            let mut st = self.stats.lock();
            st.out_packets += 1;
            st.out_bytes += owned.len() as u64;
        }
        Ok(())
    }

    /// Drains pending frames from the hardware RX ring, returning them to a
    /// direct kernel consumer (e.g. `#I`) OR dispatching them into `#l` conversations.
    pub(crate) fn poll_rx_raw(&self) -> Option<Vec<u8>> {
        let frame = self.dev.poll_rx()?;
        {
            let mut st = self.stats.lock();
            st.in_packets += 1;
            st.in_bytes += frame.len() as u64;
        }
        self.dispatch_to_convs(&frame);
        Some(frame)
    }

    /// Drains hardware RX ring into matching `#l` conversations.
    pub(crate) fn pump_rx(&self) {
        while self.poll_rx_raw().is_some() {}
    }

    fn dispatch_to_convs(&self, frame: &[u8]) {
        let mut delivered = false;
        {
            let mut convs = self.convs.lock();
            for conv in convs.iter_mut() {
                if conv.matches(frame) {
                    if conv.rx.len() < MAX_RX_FRAMES {
                        conv.rx.push_back(frame.to_vec());
                        conv.in_packets += 1;
                    }
                    delivered = true;
                }
            }
        }
        if delivered {
            self.rx_wait.wakeup_all();
        }
    }

    fn alloc_conv(&self) -> usize {
        let mut convs = self.convs.lock();
        let idx = convs.len();
        convs.push(EtherConv::new());
        idx
    }

    fn read_conv(&self, idx: usize, buf: &mut [u8]) -> Result<usize> {
        loop {
            self.pump_rx();
            let (frame, nonblocking) = {
                let mut convs = self.convs.lock();
                let conv = convs.get_mut(idx).ok_or(ENONEXIST)?;
                (conv.rx.pop_front(), conv.nonblocking)
            };
            if let Some(frame) = frame {
                let n = frame.len().min(buf.len());
                buf[..n].copy_from_slice(&frame[..n]);
                return Ok(n);
            }
            if nonblocking {
                return Ok(0);
            }
            proc::yield_now();
        }
    }

    fn write_conv(&self, idx: usize, frame: &[u8]) -> Result<usize> {
        self.transmit(frame)?;
        if let Some(conv) = self.convs.lock().get_mut(idx) {
            conv.out_packets += 1;
        }
        Ok(frame.len())
    }

    fn ctl_conv(&self, idx: usize, text: &str) -> Result<()> {
        let words: Vec<&str> = text.split_ascii_whitespace().collect();
        let mut convs = self.convs.lock();
        let conv = convs.get_mut(idx).ok_or(ENONEXIST)?;
        match words.as_slice() {
            ["connect", ty_str] => {
                let etype = if let Some(hex) = ty_str.strip_prefix("0x").or_else(|| ty_str.strip_prefix("0X")) {
                    i32::from_str_radix(hex, 16).map_err(|_| EBADCTL)?
                } else {
                    ty_str.parse::<i32>().map_err(|_| EBADCTL)?
                };
                conv.ethertype = Some(etype);
                Ok(())
            }
            ["promiscuous"] => {
                conv.promiscuous = true;
                Ok(())
            }
            ["nonblocking"] => {
                conv.nonblocking = true;
                Ok(())
            }
            _ => Err(EBADCTL.into()),
        }
    }

    fn addr_string(&self) -> String {
        format!(
            "{:02x}{:02x}{:02x}{:02x}{:02x}{:02x}",
            self.mac[0], self.mac[1], self.mac[2], self.mac[3], self.mac[4], self.mac[5]
        )
    }

    fn stats_string(&self) -> String {
        let st = self.stats.lock();
        format!(
            "unit: {}\nin: {}\nout: {}\ninbytes: {}\noutbytes: {}\nmodel: {}\naddr: {}\n",
            self.name,
            st.in_packets,
            st.out_packets,
            st.in_bytes,
            st.out_bytes,
            self.dev.model(),
            self.addr_string(),
        )
    }
}

struct RegisteredUnit {
    name: String,
    gate: Arc<Gate<NetUnit>>,
}

static UNITS: SpinLock<Vec<RegisteredUnit>> = SpinLock::new(Vec::new());

/// Registers an Ethernet NIC as `#l/<name>` (e.g. `"ether0"`).
pub(crate) fn register_unit(name: &str, dev: Arc<dyn NetDevice>) -> Arc<Gate<NetUnit>> {
    let mac = dev.mac();
    let unit = NetUnit {
        name: String::from(name),
        mac,
        dev,
        convs: SpinLock::new(Vec::new()),
        stats: SpinLock::new(UnitStats {
            in_packets: 0,
            out_packets: 0,
            in_bytes: 0,
            out_bytes: 0,
        }),
        rx_wait: Rendez::new(),
    };
    let gate = Arc::new(Gate::new(unit));
    let mut table = UNITS.lock();
    table.retain(|u| u.name != name);
    table.push(RegisteredUnit {
        name: String::from(name),
        gate: gate.clone(),
    });
    gate
}

/// Closes the gate and removes `#l/<name>` during driver stop/detach.
pub(crate) fn unregister_unit(name: &str) {
    let removed: Vec<Arc<Gate<NetUnit>>> = {
        let mut table = UNITS.lock();
        let mut out = Vec::new();
        table.retain(|u| {
            if u.name == name {
                out.push(u.gate.clone());
                false
            } else {
                true
            }
        });
        out
    };
    for g in removed {
        g.close();
    }
}

/// Looks up `#l/<name>` by interface name (e.g. `"ether0"`).
pub(crate) fn get_unit(name: &str) -> Option<Arc<Gate<NetUnit>>> {
    UNITS.lock().iter().find(|u| u.name == name).map(|u| u.gate.clone())
}

// Qid path encoding:
//   0                                    -> #l root
//   unit_idx = (path >> 20) & 0xfff (1-based)
//   conv_idx = (path >> 8) & 0xfff  (0 = unit level; 1+ = conv idx + 1)
//   kind     = path & 0xff
const K_ROOT: u64 = 0;
const K_UNIT_DIR: u64 = 1;
const K_CLONE: u64 = 2;
const K_ADDR: u64 = 3;
const K_STATS: u64 = 4;
const K_IFSTATS: u64 = 5;
const K_CONV_DIR: u64 = 6;
const K_CTL: u64 = 7;
const K_DATA: u64 = 8;
const K_TYPE: u64 = 9;
const K_CONV_STATS: u64 = 10;

fn mk_qid(unit1: usize, conv1: usize, kind: u64) -> Qid {
    let path = ((unit1 as u64) << 20) | ((conv1 as u64) << 8) | kind;
    let is_dir = matches!(kind, K_ROOT | K_UNIT_DIR | K_CONV_DIR);
    Qid {
        path,
        vers: 0,
        ty: if is_dir { QTDIR } else { QTFILE },
    }
}

fn decode_qid(path: u64) -> (usize, usize, u64) {
    let unit1 = usize::try_from((path >> 20) & 0xfff).unwrap_or(0);
    let conv1 = usize::try_from((path >> 8) & 0xfff).unwrap_or(0);
    let kind = path & 0xff;
    (unit1, conv1, kind)
}

fn unit_by_index(unit1: usize) -> Result<Arc<Gate<NetUnit>>> {
    if unit1 == 0 {
        return Err(ENONEXIST.into());
    }
    UNITS
        .lock()
        .get(unit1 - 1)
        .map(|u| u.gate.clone())
        .ok_or_else(|| ENONEXIST.into())
}

fn list_dir(c: &Chan) -> Result<Vec<Entry>> {
    let (unit1, conv1, kind) = decode_qid(c.qid.path);
    match kind {
        K_ROOT => {
            let table = UNITS.lock();
            Ok(table
                .iter()
                .enumerate()
                .map(|(i, u)| Entry::new(&u.name, mk_qid(i + 1, 0, K_UNIT_DIR), 0, DMDIR | 0o555))
                .collect())
        }
        K_UNIT_DIR => {
            let gate = unit_by_index(unit1)?;
            let unit = gate.enter().map_err(|_| EHUNGUP)?;
            let nconvs = unit.convs.lock().len();
            let mut out = Vec::with_capacity(4 + nconvs);
            out.push(Entry::new("clone", mk_qid(unit1, 0, K_CLONE), 0, 0o666));
            out.push(Entry::new("addr", mk_qid(unit1, 0, K_ADDR), 12, 0o444));
            out.push(Entry::new("stats", mk_qid(unit1, 0, K_STATS), 0, 0o444));
            out.push(Entry::new("ifstats", mk_qid(unit1, 0, K_IFSTATS), 0, 0o444));
            for i in 0..nconvs {
                out.push(Entry::new(
                    &format!("{i}"),
                    mk_qid(unit1, i + 1, K_CONV_DIR),
                    0,
                    DMDIR | 0o555,
                ));
            }
            Ok(out)
        }
        K_CONV_DIR => Ok(alloc::vec![
            Entry::new("ctl", mk_qid(unit1, conv1, K_CTL), 0, 0o666),
            Entry::new("data", mk_qid(unit1, conv1, K_DATA), 0, 0o666),
            Entry::new("stats", mk_qid(unit1, conv1, K_CONV_STATS), 0, 0o444),
            Entry::new("ifstats", mk_qid(unit1, conv1, K_CONV_STATS), 0, 0o444),
            Entry::new("type", mk_qid(unit1, conv1, K_TYPE), 0, 0o444),
        ]),
        _ => Err(ENONEXIST.into()),
    }
}

pub(crate) struct Ether;

pub(crate) static ETHER: Ether = Ether;

impl Dev for Ether {
    fn dc(&self) -> char {
        'l'
    }

    fn name(&self) -> &'static str {
        "ether"
    }

    fn attach(&self, spec: &str) -> Result<Chan> {
        if !spec.is_empty() {
            return Err(EBADSPEC.into());
        }
        Ok(Chan::new(&ETHER, 0, mk_qid(0, 0, K_ROOT), String::from("#l")))
    }

    fn walk(&self, c: &Chan, names: &[&str]) -> Result<Walkqid> {
        dev::devwalk(c, names, |cur, elem| {
            if elem == ".." {
                let (unit1, _, kind) = decode_qid(cur.qid.path);
                let parent = match kind {
                    K_CONV_DIR => mk_qid(unit1, 0, K_UNIT_DIR),
                    _ => mk_qid(0, 0, K_ROOT),
                };
                return Ok(Some(cur.child(parent, elem)));
            }
            let entries = list_dir(cur)?;
            Ok(entries
                .into_iter()
                .find(|e| e.name == elem)
                .map(|e| cur.child(e.qid, elem)))
        })
    }

    fn stat(&self, c: &Chan) -> Result<Vec<u8>> {
        let (_, _, kind) = decode_qid(c.qid.path);
        let perm = match kind {
            K_ROOT | K_UNIT_DIR | K_CONV_DIR => DMDIR | 0o555,
            K_CLONE | K_CTL | K_DATA => 0o666,
            _ => 0o444,
        };
        let len = if kind == K_ADDR { 12 } else { 0 };
        Ok(Entry::new(chan::last_elem(c.name()), c.qid, len, perm).encode_chan(c))
    }

    fn open(&self, mut c: Chan, mode: OpenMode) -> Result<Arc<Chan>> {
        let (unit1, _, kind) = decode_qid(c.qid.path);
        let perm = match kind {
            K_ROOT | K_UNIT_DIR | K_CONV_DIR => DMDIR | 0o555,
            K_CLONE | K_CTL | K_DATA => 0o666,
            _ => 0o444,
        };
        if kind == K_CLONE {
            let gate = unit_by_index(unit1)?;
            let unit = gate.enter().map_err(|_| EHUNGUP)?;
            let idx = unit.alloc_conv();
            c.qid = mk_qid(unit1, idx + 1, K_CTL);
        }
        dev::open_checked(c, mode, perm)
    }

    fn read(&self, c: &Chan, buf: &mut [u8], offset: u64) -> Result<usize> {
        let (unit1, conv1, kind) = decode_qid(c.qid.path);
        match kind {
            K_ROOT | K_UNIT_DIR | K_CONV_DIR => {
                let entries = list_dir(c)?;
                dev::dirread_gen(c, buf, offset, &|_, i| entries.get(i).cloned())
            }
            K_ADDR => {
                let gate = unit_by_index(unit1)?;
                let unit = gate.enter().map_err(|_| EHUNGUP)?;
                Ok(dev::read_bytes(unit.addr_string().as_bytes(), buf, offset))
            }
            K_STATS | K_IFSTATS => {
                let gate = unit_by_index(unit1)?;
                let unit = gate.enter().map_err(|_| EHUNGUP)?;
                Ok(dev::read_bytes(unit.stats_string().as_bytes(), buf, offset))
            }
            K_CTL => {
                let txt = format!("{}\n", conv1.saturating_sub(1));
                Ok(dev::read_bytes(txt.as_bytes(), buf, offset))
            }
            K_TYPE => {
                let gate = unit_by_index(unit1)?;
                let unit = gate.enter().map_err(|_| EHUNGUP)?;
                let et = unit
                    .convs
                    .lock()
                    .get(conv1.saturating_sub(1))
                    .and_then(|cv| cv.ethertype)
                    .unwrap_or(0);
                let txt = format!("{et:>11} ");
                Ok(dev::read_bytes(txt.as_bytes(), buf, offset))
            }
            K_CONV_STATS => {
                let gate = unit_by_index(unit1)?;
                let unit = gate.enter().map_err(|_| EHUNGUP)?;
                let (in_p, out_p) = unit
                    .convs
                    .lock()
                    .get(conv1.saturating_sub(1))
                    .map_or((0, 0), |cv| (cv.in_packets, cv.out_packets));
                let txt = format!("in: {in_p}\nout: {out_p}\n");
                Ok(dev::read_bytes(txt.as_bytes(), buf, offset))
            }
            K_DATA => {
                let gate = unit_by_index(unit1)?;
                let unit = gate.enter().map_err(|_| EHUNGUP)?;
                unit.read_conv(conv1.saturating_sub(1), buf)
            }
            _ => Err(ENONEXIST.into()),
        }
    }

    fn write(&self, c: &Chan, buf: &[u8], _offset: u64) -> Result<usize> {
        let (unit1, conv1, kind) = decode_qid(c.qid.path);
        let gate = unit_by_index(unit1)?;
        let unit = gate.enter().map_err(|_| EHUNGUP)?;
        match kind {
            K_CTL => {
                let text = core::str::from_utf8(buf).map_err(|_| EBADCTL)?;
                unit.ctl_conv(conv1.saturating_sub(1), text)?;
                Ok(buf.len())
            }
            K_DATA => unit.write_conv(conv1.saturating_sub(1), buf),
            _ => Err(EPERM.into()),
        }
    }
}

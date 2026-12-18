//! `#S`, the storage class device (`devsd`), following Plan 9 / 9front's
//! file tree (`#S/sdctl`, `#S/sdF0/{ctl,data,<part>}`, `sdN0`, `sdE0`).
//!
//! Enforces Plan R's storage safety rule ([HARDWARE.md §5]):
//! - Whole-disk writes are enabled only on disks carrying a Plan R GPT disk GUID.
//! - On shared foreign disks (such as a second `NVMe` shared with `AbyssBSD`),
//!   whole-disk `data` and all foreign partitions remain unconditionally
//!   read-only; only partitions carrying Plan R's GPT type GUID (`Guid::PLAN9`)
//!   or Plan R's designated ESP GUID/label are writable.
//! - `ctl "rw"` refuses to unlock foreign physical disks (permitted only on
//!   Plan R media or QEMU virtual scratch disks).

use alloc::collections::BTreeMap;
use alloc::string::String;
use alloc::sync::Arc;
use alloc::vec;
use alloc::vec::Vec;
use core::fmt::Write as _;

use abi::{DMDIR, OpenMode, QTDIR, QTFILE, Qid};
use gpt::Guid;

use crate::port::chan::{self, Chan, Walkqid};
use crate::port::dev::{self, Dev, Entry};
use crate::port::devmgr::Gate;
use crate::port::error::{EBADARG, EBADCTL, EBADSPEC, ENONEXIST, EPERM, Result};
use crate::port::lock::SpinLock;

pub(crate) struct Sd;
pub(crate) static SD: Sd = Sd;

/// Leaf storage driver trait (implemented by `virtio-blk`, `nvme`, `ahci`).
pub(crate) trait SdDevice: Send + Sync {
    fn sectors(&self) -> u64;
    fn sector_size(&self) -> u32 {
        512
    }
    fn model(&self) -> &str;
    /// Hardware serial number (used by `xtask deploy` preflight checks).
    #[allow(clippy::unnecessary_literal_bound)]
    fn serial(&self) -> &str {
        ""
    }
    fn read_blocks(&self, lba: u64, buf: &mut [u8]) -> Result<()>;
    fn write_blocks(&self, lba: u64, buf: &[u8]) -> Result<()>;
    fn flush(&self) -> Result<()> {
        Ok(())
    }
}

#[derive(Debug, Clone)]
pub(crate) struct SdPart {
    pub(crate) name: String,
    pub(crate) start: u64,
    pub(crate) end: u64,
}

pub(crate) struct SdUnit {
    pub(crate) dev: Arc<dyn SdDevice>,
    pub(crate) sectors: u64,
    pub(crate) secsize: u32,
    state: SpinLock<UnitState>,
}

struct UnitState {
    /// Whole-disk writes allowed (Plan R disk GUID, or unlocked QEMU virtual disk).
    disk_writable: bool,
    /// True if the whole disk carries a Plan R GPT disk GUID.
    planr_disk: bool,
    /// Explicitly writable LBA ranges `[start, end)` from Plan R GPT partitions
    /// on a shared disk (foreign partitions and whole-disk `data` stay RO).
    writable_ranges: Vec<(u64, u64)>,
    parts: Vec<SdPart>,
}

static UNITS: SpinLock<BTreeMap<String, Arc<Gate<SdUnit>>>> = SpinLock::new(BTreeMap::new());

fn is_planr_disk_guid(g: Guid) -> bool {
    g == Guid::derived("planr-amd64-disk")
        || g == Guid::derived("planr-arm64-disk")
        || g == Guid::derived("planr-amd64-gefs")
        || g == Guid::derived("planr-arm64-gefs")
}

/// Inspects the disk's GPT (if present) to determine whether the whole disk is
/// Plan R media and which individual partitions belong to Plan R.
fn probe_planr_safety(dev: &dyn SdDevice) -> (bool, Vec<(u64, u64)>) {
    let ss = dev.sector_size() as usize;
    if ss < 512 || dev.sectors() < 34 {
        return (false, Vec::new());
    }
    let mut hdr_sec = vec![0u8; ss];
    if dev.read_blocks(1, &mut hdr_sec).is_err() {
        return (false, Vec::new());
    }
    let Ok(hdr) = gpt::parse_header(&hdr_sec[..512]) else {
        return (false, Vec::new());
    };
    let planr_disk = is_planr_disk_guid(hdr.disk_guid);
    let elen = (hdr.num_entries as usize).saturating_mul(hdr.entry_size as usize);
    if elen == 0 || elen > 128 * 1024 {
        return (planr_disk, Vec::new());
    }
    let esecs = elen.div_ceil(ss);
    let mut entries_buf = vec![0u8; esecs * ss];
    if dev.read_blocks(hdr.entries_lba, &mut entries_buf).is_err() {
        return (planr_disk, Vec::new());
    }
    let Ok(tbl) = gpt::parse(&hdr_sec[..512], &entries_buf[..elen]) else {
        return (planr_disk, Vec::new());
    };
    let mut ranges = Vec::new();
    for p in &tbl.partitions {
        if p.is_planr_fs() || p.is_planr_esp() {
            ranges.push((p.first_lba, p.last_lba.saturating_add(1)));
        }
    }
    (planr_disk, ranges)
}

/// Publishes a storage unit (e.g. `sdF0`, `sdN0`, `sdE0`) under `#S`.
pub(crate) fn register_unit(name: &str, dev: Arc<dyn SdDevice>) -> Arc<Gate<SdUnit>> {
    let sectors = dev.sectors();
    let secsize = dev.sector_size();
    let (planr_disk, writable_ranges) = probe_planr_safety(dev.as_ref());
    let mode_str = if planr_disk {
        "rw"
    } else if !writable_ranges.is_empty() {
        "part-rw"
    } else {
        "ro"
    };
    let serial = String::from(dev.serial());
    let unit = SdUnit {
        dev,
        sectors,
        secsize,
        state: SpinLock::new(UnitState {
            disk_writable: planr_disk,
            planr_disk,
            writable_ranges,
            parts: Vec::new(),
        }),
    };
    let gate = Arc::new(Gate::new(unit));
    UNITS.lock().insert(String::from(name), Arc::clone(&gate));
    if serial.is_empty() {
        crate::println!(
            "sd: {name}: {} sectors ({} MiB, {mode_str})",
            sectors,
            (sectors * u64::from(secsize)) >> 20,
        );
    } else {
        crate::println!(
            "sd: {name}: {} sectors ({} MiB, {mode_str}, serial {serial})",
            sectors,
            (sectors * u64::from(secsize)) >> 20,
        );
    }
    gate
}

/// Revokes the gate for `name` and removes it from `#S` on detach.
pub(crate) fn unregister_unit(name: &str) {
    if let Some(gate) = UNITS.lock().remove(name) {
        gate.close();
    }
}

/// Looks up an active storage unit gate by name (e.g. `"sdF0"`).
pub(crate) fn get_unit(name: &str) -> Option<Arc<Gate<SdUnit>>> {
    UNITS.lock().get(name).cloned()
}

/// Lists names of all currently registered `#S` units.
#[allow(dead_code)]
pub(crate) fn unit_names() -> Vec<String> {
    UNITS.lock().keys().cloned().collect()
}

impl SdUnit {
    /// Reads `buf` at byte offset `offset` within partition bounds `[start_lba,
    /// end_lba)`, handling arbitrary unaligned offsets and lengths cleanly.
    pub(crate) fn read_range(&self, start_lba: u64, end_lba: u64, offset: u64, buf: &mut [u8]) -> Result<usize> {
        let ss = u64::from(self.secsize);
        let ss_usize = self.secsize as usize;
        let part_bytes = end_lba.saturating_sub(start_lba).saturating_mul(ss);
        if offset >= part_bytes || buf.is_empty() {
            return Ok(0);
        }
        #[allow(clippy::cast_possible_truncation)]
        let max_len = (part_bytes - offset).min(buf.len() as u64) as usize;
        let mut done = 0usize;
        let mut scratch = vec![0u8; ss_usize];

        while done < max_len {
            let cur = offset + done as u64;
            let lba = start_lba + cur / ss;
            #[allow(clippy::cast_possible_truncation)]
            let off_in_sec = (cur % ss) as usize;
            let take = (max_len - done).min(ss_usize - off_in_sec);

            if off_in_sec == 0 && take == ss_usize {
                // Fast path: full aligned sector(s), up to 64 KiB at once.
                let full_secs = ((max_len - done) / ss_usize).min(65536 / ss_usize).max(1);
                let chunk = full_secs * ss_usize;
                self.dev.read_blocks(lba, &mut buf[done..done + chunk])?;
                done += chunk;
            } else {
                self.dev.read_blocks(lba, &mut scratch)?;
                buf[done..done + take].copy_from_slice(&scratch[off_in_sec..off_in_sec + take]);
                done += take;
            }
        }
        Ok(done)
    }

    /// Returns `true` if whole-disk writes or writes inside `[start_lba, end_lba)`
    /// are permitted by Plan R's storage safety rule.
    pub(crate) fn is_range_writable(&self, start_lba: u64, end_lba: u64) -> bool {
        let st = self.state.lock();
        if st.disk_writable {
            return true;
        }
        start_lba < end_lba && st.writable_ranges.iter().any(|&(s, e)| start_lba >= s && end_lba <= e)
    }

    /// True if this device is a QEMU virtual scratch disk (used by CI ktests).
    pub(crate) fn is_qemu_virtual(&self) -> bool {
        let m = self.dev.model();
        m.starts_with("QEMU") || m == "virtio-blk"
    }

    /// Writes `buf` at byte offset `offset` within `[start_lba, end_lba)`.
    pub(crate) fn write_range(&self, start_lba: u64, end_lba: u64, offset: u64, buf: &[u8]) -> Result<usize> {
        if !self.is_range_writable(start_lba, end_lba) {
            return Err(EPERM.into());
        }
        let ss = u64::from(self.secsize);
        let ss_usize = self.secsize as usize;
        let part_bytes = end_lba.saturating_sub(start_lba).saturating_mul(ss);
        if offset >= part_bytes || buf.is_empty() {
            return Ok(0);
        }
        #[allow(clippy::cast_possible_truncation)]
        let max_len = (part_bytes - offset).min(buf.len() as u64) as usize;
        let mut done = 0usize;
        let mut scratch = vec![0u8; ss_usize];

        while done < max_len {
            let cur = offset + done as u64;
            let lba = start_lba + cur / ss;
            #[allow(clippy::cast_possible_truncation)]
            let off_in_sec = (cur % ss) as usize;
            let take = (max_len - done).min(ss_usize - off_in_sec);

            if off_in_sec == 0 && take == ss_usize {
                let full_secs = ((max_len - done) / ss_usize).min(65536 / ss_usize).max(1);
                let chunk = full_secs * ss_usize;
                self.dev.write_blocks(lba, &buf[done..done + chunk])?;
                done += chunk;
            } else {
                self.dev.read_blocks(lba, &mut scratch)?;
                scratch[off_in_sec..off_in_sec + take].copy_from_slice(&buf[done..done + take]);
                self.dev.write_blocks(lba, &scratch)?;
                done += take;
            }
        }
        Ok(done)
    }

    fn format_ctl(&self) -> String {
        let st = self.state.lock();
        let mode = if st.disk_writable {
            "rw"
        } else if !st.writable_ranges.is_empty() {
            "part-rw"
        } else {
            "ro"
        };
        let mut out = String::new();
        let _ = writeln!(out, "inquiry {}", self.dev.model());
        if !self.dev.serial().is_empty() {
            let _ = writeln!(out, "serial {}", self.dev.serial());
        }
        let _ = writeln!(out, "geometry {} {}", self.sectors, self.secsize);
        let _ = writeln!(out, "mode {mode}");
        let _ = writeln!(out, "part data 0 {}", self.sectors);
        for p in &st.parts {
            let _ = writeln!(out, "part {} {} {}", p.name, p.start, p.end);
        }
        out
    }

    pub(crate) fn write_ctl(&self, cmd: &str) -> Result<()> {
        let words: Vec<&str> = cmd.split_ascii_whitespace().collect();
        match words.as_slice() {
            ["rw"] => {
                let mut st = self.state.lock();
                if st.planr_disk || self.is_qemu_virtual() {
                    st.disk_writable = true;
                    Ok(())
                } else {
                    Err(EPERM.into())
                }
            }
            ["ro"] => {
                self.state.lock().disk_writable = false;
                Ok(())
            }
            ["flush"] => self.dev.flush(),
            ["part", name, start_s, end_s] => {
                if *name == "ctl" || *name == "data" || name.contains('/') {
                    return Err(EBADARG.into());
                }
                let start: u64 = start_s.parse().map_err(|_| EBADCTL)?;
                let end: u64 = end_s.parse().map_err(|_| EBADCTL)?;
                if start >= end || end > self.sectors {
                    return Err(EBADARG.into());
                }
                let mut st = self.state.lock();
                if let Some(p) = st.parts.iter_mut().find(|p| p.name == *name) {
                    p.start = start;
                    p.end = end;
                } else {
                    st.parts.push(SdPart {
                        name: String::from(*name),
                        start,
                        end,
                    });
                }
                Ok(())
            }
            ["delpart", name] => {
                let mut st = self.state.lock();
                let before = st.parts.len();
                st.parts.retain(|p| p.name != *name);
                if st.parts.len() == before {
                    return Err(ENONEXIST.into());
                }
                Ok(())
            }
            _ => Err(EBADCTL.into()),
        }
    }

    fn part_bounds(&self, idx: usize) -> Option<(String, u64, u64)> {
        if idx == 0 {
            return Some((String::from("data"), 0, self.sectors));
        }
        let st = self.state.lock();
        let p = st.parts.get(idx - 1)?;
        Some((p.name.clone(), p.start, p.end))
    }
}

// Qid layout:
//   high 32 bits: unit index in sorted UNITS snapshot? Instead store unit name
//   in Chan::aux for unit dirs/files so unit renumbering never confuses fids!
//   qid.path low 16 bits: kind (0=root, 1=sdctl, 2=unit_dir, 3=unit_ctl, 4+i=part i)
const Q_ROOT: u64 = 0;
const Q_SDCTL: u64 = 1;
const Q_UNIT_DIR: u64 = 2;
const Q_UNIT_CTL: u64 = 3;
const Q_PART_BASE: u64 = 4;

fn hash_name(name: &str) -> u64 {
    let mut h = 0xcbf2_9ce4_8422_2325u64;
    for b in name.bytes() {
        h ^= u64::from(b);
        h = h.wrapping_mul(0x0000_0100_0000_01b3);
    }
    h << 16
}

fn mk_qid(unit: &str, kind: u64, dir: bool) -> Qid {
    Qid {
        path: (if unit.is_empty() { 0 } else { hash_name(unit) }) | (kind & 0xffff),
        vers: 0,
        ty: if dir { QTDIR } else { QTFILE },
    }
}

const ROOT_QID: Qid = Qid {
    path: Q_ROOT,
    vers: 0,
    ty: QTDIR,
};

fn unit_from_chan(c: &Chan) -> Option<String> {
    c.aux::<String>().map(|s| String::from(s.as_str()))
}

fn dirgen(c: &Chan, i: usize) -> Option<Entry> {
    let kind = c.qid.path & 0xffff;
    match kind {
        Q_ROOT => {
            if i == 0 {
                return Some(Entry::new("sdctl", mk_qid("", Q_SDCTL, false), 0, 0o664));
            }
            let units = UNITS.lock();
            let name = units.keys().nth(i - 1)?;
            Some(Entry::new(name, mk_qid(name, Q_UNIT_DIR, true), 0, DMDIR | 0o555))
        }
        Q_UNIT_DIR => {
            let uname = unit_from_chan(c)?;
            let gate = get_unit(&uname)?;
            let unit = gate.enter().ok()?;
            if i == 0 {
                return Some(Entry::new("ctl", mk_qid(&uname, Q_UNIT_CTL, false), 0, 0o664));
            }
            let (pname, start, end) = unit.part_bounds(i - 1)?;
            let len = end.saturating_sub(start).saturating_mul(u64::from(unit.secsize));
            Some(Entry::new(
                &pname,
                mk_qid(&uname, Q_PART_BASE + (i - 1) as u64, false),
                len,
                0o660,
            ))
        }
        _ => None,
    }
}

impl Dev for Sd {
    fn dc(&self) -> char {
        'S'
    }

    fn name(&self) -> &'static str {
        "sd"
    }

    fn attach(&self, spec: &str) -> Result<Chan> {
        if !spec.is_empty() {
            return Err(EBADSPEC.into());
        }
        Ok(Chan::new(&SD, 0, ROOT_QID, String::from("#S")))
    }

    fn walk(&self, c: &Chan, names: &[&str]) -> Result<Walkqid> {
        dev::devwalk(c, names, |cur, name| {
            if name == ".." {
                return Ok(Some(cur.child(ROOT_QID, name).with_aux(Arc::new(String::new()))));
            }
            let mut idx = 0;
            while let Some(e) = dirgen(cur, idx) {
                if e.name == name {
                    let mut next = cur.child(e.qid, name);
                    if (cur.qid.path & 0xffff) == Q_ROOT && e.qid.is_dir() {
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
        let kind = c.qid.path & 0xffff;
        let entry = match kind {
            Q_ROOT => Entry::new(chan::last_elem(c.name()), ROOT_QID, 0, DMDIR | 0o555),
            Q_SDCTL => Entry::new("sdctl", c.qid, 0, 0o664),
            Q_UNIT_DIR => {
                let uname = unit_from_chan(c).ok_or(ENONEXIST)?;
                Entry::new(&uname, c.qid, 0, DMDIR | 0o555)
            }
            Q_UNIT_CTL => Entry::new("ctl", c.qid, 0, 0o664),
            k if k >= Q_PART_BASE => {
                let uname = unit_from_chan(c).ok_or(ENONEXIST)?;
                let gate = get_unit(&uname).ok_or(ENONEXIST)?;
                let unit = gate.enter()?;
                #[allow(clippy::cast_possible_truncation)]
                let pidx = (k - Q_PART_BASE) as usize;
                let (pname, start, end) = unit.part_bounds(pidx).ok_or(ENONEXIST)?;
                let len = end.saturating_sub(start).saturating_mul(u64::from(unit.secsize));
                Entry::new(&pname, c.qid, len, 0o660)
            }
            _ => return Err(ENONEXIST.into()),
        };
        Ok(entry.encode_chan(c))
    }

    fn open(&self, c: Chan, mode: OpenMode) -> Result<Arc<Chan>> {
        let kind = c.qid.path & 0xffff;
        let perm = match kind {
            Q_ROOT | Q_UNIT_DIR => DMDIR | 0o555,
            Q_SDCTL | Q_UNIT_CTL => 0o664,
            _ => 0o660,
        };
        dev::open_checked(c, mode, perm)
    }

    fn read(&self, c: &Chan, buf: &mut [u8], offset: u64) -> Result<usize> {
        if c.qid.is_dir() {
            return dev::dirread_gen(c, buf, offset, &dirgen);
        }
        let kind = c.qid.path & 0xffff;
        match kind {
            Q_SDCTL => {
                let units = UNITS.lock();
                let mut out = String::new();
                for name in units.keys() {
                    let _ = writeln!(out, "{name}");
                }
                Ok(dev::read_bytes(out.as_bytes(), buf, offset))
            }
            Q_UNIT_CTL => {
                let uname = unit_from_chan(c).ok_or(ENONEXIST)?;
                let gate = get_unit(&uname).ok_or(ENONEXIST)?;
                let unit = gate.enter()?;
                let text = unit.format_ctl();
                Ok(dev::read_bytes(text.as_bytes(), buf, offset))
            }
            k if k >= Q_PART_BASE => {
                let uname = unit_from_chan(c).ok_or(ENONEXIST)?;
                let gate = get_unit(&uname).ok_or(ENONEXIST)?;
                let unit = gate.enter()?;
                #[allow(clippy::cast_possible_truncation)]
                let pidx = (k - Q_PART_BASE) as usize;
                let (_, start, end) = unit.part_bounds(pidx).ok_or(ENONEXIST)?;
                unit.read_range(start, end, offset, buf)
            }
            _ => Err(ENONEXIST.into()),
        }
    }

    fn write(&self, c: &Chan, buf: &[u8], offset: u64) -> Result<usize> {
        let kind = c.qid.path & 0xffff;
        match kind {
            Q_UNIT_CTL => {
                let uname = unit_from_chan(c).ok_or(ENONEXIST)?;
                let gate = get_unit(&uname).ok_or(ENONEXIST)?;
                let unit = gate.enter()?;
                let cmd = core::str::from_utf8(buf).map_err(|_| EBADCTL)?;
                unit.write_ctl(cmd)?;
                Ok(buf.len())
            }
            k if k >= Q_PART_BASE => {
                let uname = unit_from_chan(c).ok_or(ENONEXIST)?;
                let gate = get_unit(&uname).ok_or(ENONEXIST)?;
                let unit = gate.enter()?;
                #[allow(clippy::cast_possible_truncation)]
                let pidx = (k - Q_PART_BASE) as usize;
                let (_, start, end) = unit.part_bounds(pidx).ok_or(ENONEXIST)?;
                unit.write_range(start, end, offset, buf)
            }
            _ => Err(EPERM.into()),
        }
    }
}

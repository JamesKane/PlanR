//! Modern Virtio 1.x `PCIe` transport and split virtqueue (`#![forbid(unsafe_code)]`).

#![forbid(unsafe_code)]

use core::sync::atomic::{Ordering, fence};

use devtree::DeviceId;
use regs::MmioSpace as _;

use crate::port::dma::{DmaBuf, KernelMmio};
use crate::port::error::Result;
use crate::port::pci::{self, PciDevice};

// Virtio PCI capability types (Virtio 1.2 §4.1.4).
const VIRTIO_PCI_CAP_COMMON_CFG: u8 = 1;
const VIRTIO_PCI_CAP_NOTIFY_CFG: u8 = 2;
const VIRTIO_PCI_CAP_ISR_CFG: u8 = 3;
const VIRTIO_PCI_CAP_DEVICE_CFG: u8 = 4;

// Common configuration register offsets.
const COMMON_DFSELECT: usize = 0x00;
const COMMON_DF: usize = 0x04;
const COMMON_GFSELECT: usize = 0x08;
const COMMON_GF: usize = 0x0c;
const COMMON_STATUS: usize = 0x14;
const COMMON_Q_SELECT: usize = 0x16;
const COMMON_Q_SIZE: usize = 0x18;
const COMMON_Q_MSIX_VECTOR: usize = 0x1a;
const COMMON_Q_ENABLE: usize = 0x1c;
const COMMON_Q_NOTIFY_OFF: usize = 0x1e;
const COMMON_Q_DESC_LO: usize = 0x20;
const COMMON_Q_DESC_HI: usize = 0x24;
const COMMON_Q_AVAIL_LO: usize = 0x28;
const COMMON_Q_AVAIL_HI: usize = 0x2c;
const COMMON_Q_USED_LO: usize = 0x30;
const COMMON_Q_USED_HI: usize = 0x34;

const STATUS_ACKNOWLEDGE: u8 = 1;
const STATUS_DRIVER: u8 = 2;
const STATUS_DRIVER_OK: u8 = 4;
const STATUS_FEATURES_OK: u8 = 8;

const VIRTIO_F_VERSION_1_HI: u32 = 1 << 0; // bit 32

pub(crate) const VRING_DESC_F_NEXT: u16 = 1;
pub(crate) const VRING_DESC_F_WRITE: u16 = 2;

/// One split virtqueue backed by a single contiguous 8 KiB [`DmaBuf`].
///
/// Layout inside `mem`:
/// - `0x0000`: descriptor table (`size * 16` bytes, max `size = 64` -> 1024 B)
/// - `0x0800`: available ring (`6 + 2 * size` bytes)
/// - `0x1000`: used ring (`6 + 8 * size` bytes, 4 KiB aligned)
pub(crate) struct Virtqueue {
    mem: DmaBuf,
    qidx: u16,
    size: u16,
    avail_idx: u16,
    last_used: u16,
    /// A request timed out: the device may still complete it and write
    /// through its buffers, so nothing new is queued until it has.
    stale: bool,
    notify_off: usize,
}

const AVAIL_OFF: usize = 0x0800;
const USED_OFF: usize = 0x1000;
const VRING_AVAIL_F_NO_INTERRUPT: u16 = 1;

impl Virtqueue {
    fn alloc(owner: DeviceId, qidx: u16, size: u16, notify_off: usize) -> Result<Self> {
        let mut mem = DmaBuf::alloc(Some(owner), 8192)?;
        // Suppress legacy INTx while polling so shared PCI INTx lines stay idle.
        mem.as_mut_slice()[AVAIL_OFF..AVAIL_OFF + 2].copy_from_slice(&VRING_AVAIL_F_NO_INTERRUPT.to_le_bytes());
        mem.sync_for_device();
        Ok(Self {
            mem,
            qidx,
            size,
            avail_idx: 0,
            last_used: 0,
            stale: false,
            notify_off,
        })
    }

    pub(crate) fn size(&self) -> u16 {
        self.size
    }

    fn desc_phys(&self) -> u64 {
        self.mem.phys()
    }

    fn avail_phys(&self) -> u64 {
        self.mem.phys() + AVAIL_OFF as u64
    }

    fn used_phys(&self) -> u64 {
        self.mem.phys() + USED_OFF as u64
    }

    fn write_desc(&mut self, idx: u16, addr: u64, len: u32, flags: u16, next: u16) {
        let base = usize::from(idx) * 16;
        let s = self.mem.as_mut_slice();
        s[base..base + 8].copy_from_slice(&addr.to_le_bytes());
        s[base + 8..base + 12].copy_from_slice(&len.to_le_bytes());
        s[base + 12..base + 14].copy_from_slice(&flags.to_le_bytes());
        s[base + 14..base + 16].copy_from_slice(&next.to_le_bytes());
    }

    fn used_idx(&self) -> u16 {
        self.mem.sync_for_cpu();
        let s = self.mem.as_slice();
        u16::from_le_bytes([s[USED_OFF + 2], s[USED_OFF + 3]])
    }

    /// Submits a 3-descriptor chain (header, payload, status) and waits for
    /// completion.
    pub(crate) fn exec_chain(&mut self, notify: &KernelMmio, descs: &[(u64, u32, u16)]) -> Result<()> {
        self.submit_chain(notify, descs)?;
        if self.wait_used(self.last_used.wrapping_add(1)) {
            return Ok(());
        }
        self.stale = true;
        Err("virtio request timed out".into())
    }

    /// Posts a chain and rings the doorbell without waiting; [`Virtqueue::try_complete`] sees it
    /// finish. One request at a time: the caller serializes.
    pub(crate) fn submit_chain(&mut self, notify: &KernelMmio, descs: &[(u64, u32, u16)]) -> Result<()> {
        if descs.is_empty() || descs.len() > usize::from(self.size) {
            return Err("virtio descriptor chain out of bounds".into());
        }
        if self.stale {
            // The timed-out request is the only one that can be outstanding.
            let want = self.last_used.wrapping_add(1);
            if !self.wait_used(want) {
                return Err("virtio queue busy: an earlier request never completed".into());
            }
            self.stale = false;
        }
        let n = descs.len();
        for (i, &(addr, len, mut flags)) in descs.iter().enumerate() {
            #[allow(clippy::cast_possible_truncation)]
            let idx = i as u16;
            let next = if i + 1 < n {
                flags |= VRING_DESC_F_NEXT;
                idx + 1
            } else {
                0
            };
            self.write_desc(idx, addr, len, flags, next);
        }

        // Publish head descriptor 0 in available ring.
        let slot = usize::from(self.avail_idx % self.size);
        let ring_off = AVAIL_OFF + 4 + slot * 2;
        self.mem.as_mut_slice()[ring_off..ring_off + 2].copy_from_slice(&0u16.to_le_bytes());
        self.mem.sync_for_device();
        self.avail_idx = self.avail_idx.wrapping_add(1);
        self.mem.as_mut_slice()[AVAIL_OFF + 2..AVAIL_OFF + 4].copy_from_slice(&self.avail_idx.to_le_bytes());
        self.mem.sync_for_device();

        fence(Ordering::SeqCst);
        notify
            .write16(self.notify_off, self.qidx)
            .map_err(|_| "virtio notify write failed")?;
        Ok(())
    }

    /// Whether the request posted by [`Virtqueue::submit_chain`] has finished; records it consumed.
    pub(crate) fn try_complete(&mut self) -> bool {
        let want = self.last_used.wrapping_add(1);
        if self.used_idx() == want {
            self.last_used = want;
            true
        } else {
            false
        }
    }

    /// The caller gave up on the posted request: the device may still complete it, so the next
    /// submission waits for that first.
    pub(crate) fn mark_stale(&mut self) {
        self.stale = true;
    }

    /// Spins until the used index reaches `want`; records it as consumed.
    fn wait_used(&mut self, want: u16) -> bool {
        for _ in 0..50_000_000u32 {
            if self.used_idx() == want {
                self.last_used = want;
                return true;
            }
            core::hint::spin_loop();
        }
        false
    }

    /// Posts a single device-writable RX descriptor `desc_idx` into the
    /// available ring and rings the queue doorbell without blocking.
    pub(crate) fn push_rx_buf(&mut self, notify: &KernelMmio, desc_idx: u16, phys: u64, len: u32) -> Result<()> {
        if desc_idx >= self.size {
            return Err("virtio rx descriptor out of bounds".into());
        }
        self.write_desc(desc_idx, phys, len, VRING_DESC_F_WRITE, 0);
        let slot = usize::from(self.avail_idx % self.size);
        let ring_off = AVAIL_OFF + 4 + slot * 2;
        self.mem.as_mut_slice()[ring_off..ring_off + 2].copy_from_slice(&desc_idx.to_le_bytes());
        self.mem.sync_for_device();
        self.avail_idx = self.avail_idx.wrapping_add(1);
        self.mem.as_mut_slice()[AVAIL_OFF + 2..AVAIL_OFF + 4].copy_from_slice(&self.avail_idx.to_le_bytes());
        self.mem.sync_for_device();
        fence(Ordering::SeqCst);
        notify
            .write16(self.notify_off, self.qidx)
            .map_err(|_| "virtio rx notify failed")?;
        Ok(())
    }

    /// Pops one completed `(desc_idx, written_len)` entry from the used ring,
    /// if available.
    pub(crate) fn poll_used(&mut self) -> Option<(u16, u32)> {
        if self.used_idx() == self.last_used {
            return None;
        }
        let slot = usize::from(self.last_used % self.size);
        let entry_off = USED_OFF + 4 + slot * 8;
        let s = self.mem.as_slice();
        let id = u32::from_le_bytes([s[entry_off], s[entry_off + 1], s[entry_off + 2], s[entry_off + 3]]);
        let len = u32::from_le_bytes([s[entry_off + 4], s[entry_off + 5], s[entry_off + 6], s[entry_off + 7]]);
        self.last_used = self.last_used.wrapping_add(1);
        #[allow(clippy::cast_possible_truncation)]
        Some((id as u16, len))
    }
}

/// Mapped modern Virtio 1.x PCI device.
pub(crate) struct VirtioPci {
    common: KernelMmio,
    notify: KernelMmio,
    notify_mult: u32,
    isr: Option<KernelMmio>,
    device_cfg: Option<KernelMmio>,
    features_lo: u32,
}

impl VirtioPci {
    /// Discovers modern Virtio 1.x PCI capabilities, resets the device, and
    /// negotiates `VIRTIO_F_VERSION_1` plus `driver_features_lo`.
    pub(crate) fn init(owner: DeviceId, dev: &PciDevice, driver_features_lo: u32) -> Result<Self> {
        pci::disable_msi(dev.addr);
        pci::enable_bus_master(dev.addr, false);

        let mut common_loc = None;
        let mut notify_loc = None;
        let mut notify_mult = 0u32;
        let mut isr_loc = None;
        let mut dev_loc = None;

        for (cap_id, off) in pci::capabilities(dev.addr) {
            if cap_id != 0x09 {
                continue;
            }
            let base = u16::from(off);
            let cfg_type = pci::read8(dev.addr, base + 3);
            let bar = pci::read8(dev.addr, base + 4);
            let offset = pci::read32(dev.addr, base + 8);
            let length = pci::read32(dev.addr, base + 12);
            match cfg_type {
                VIRTIO_PCI_CAP_COMMON_CFG => common_loc = Some((bar, offset, length)),
                VIRTIO_PCI_CAP_NOTIFY_CFG => {
                    notify_loc = Some((bar, offset, length));
                    notify_mult = pci::read32(dev.addr, base + 16);
                }
                VIRTIO_PCI_CAP_ISR_CFG => isr_loc = Some((bar, offset, length)),
                VIRTIO_PCI_CAP_DEVICE_CFG => dev_loc = Some((bar, offset, length)),
                _ => {}
            }
        }

        let map_cap = |loc: (u8, u32, u32)| -> Result<KernelMmio> {
            let bar = dev
                .bars
                .iter()
                .find(|b| b.index == loc.0 && !b.is_io)
                .ok_or("virtio capability BAR missing")?;
            let phys = bar.base + u64::from(loc.1);
            let len = (loc.2 as usize).max(64);
            KernelMmio::map(Some(owner), phys, len)
        };

        let common = map_cap(common_loc.ok_or("virtio missing COMMON_CFG")?)?;
        let notify = map_cap(notify_loc.ok_or("virtio missing NOTIFY_CFG")?)?;
        let isr = isr_loc.and_then(|l| map_cap(l).ok());
        let device_cfg = dev_loc.map(map_cap).transpose()?;

        // Reset device and acknowledge.
        common.write8(COMMON_STATUS, 0).map_err(|_| "virtio reset")?;
        common
            .write8(COMMON_STATUS, STATUS_ACKNOWLEDGE)
            .map_err(|_| "virtio ack")?;
        common
            .write8(COMMON_STATUS, STATUS_ACKNOWLEDGE | STATUS_DRIVER)
            .map_err(|_| "virtio drv")?;

        // Feature negotiation (low 32 bits + VIRTIO_F_VERSION_1 in high 32 bits).
        common.write32(COMMON_DFSELECT, 0).map_err(|_| "virtio df0")?;
        let dev_lo = common.read32(COMMON_DF).map_err(|_| "virtio df0")?;
        common.write32(COMMON_DFSELECT, 1).map_err(|_| "virtio df1")?;
        let dev_hi = common.read32(COMMON_DF).map_err(|_| "virtio df1")?;
        if dev_hi & VIRTIO_F_VERSION_1_HI == 0 {
            return Err("virtio device does not support VIRTIO_F_VERSION_1".into());
        }

        let negotiated_lo = dev_lo & driver_features_lo;
        common.write32(COMMON_GFSELECT, 0).map_err(|_| "virtio gf0")?;
        common.write32(COMMON_GF, negotiated_lo).map_err(|_| "virtio gf0")?;
        common.write32(COMMON_GFSELECT, 1).map_err(|_| "virtio gf1")?;
        common
            .write32(COMMON_GF, VIRTIO_F_VERSION_1_HI)
            .map_err(|_| "virtio gf1")?;

        common
            .write8(COMMON_STATUS, STATUS_ACKNOWLEDGE | STATUS_DRIVER | STATUS_FEATURES_OK)
            .map_err(|_| "virtio features_ok")?;
        let st = common.read8(COMMON_STATUS).map_err(|_| "virtio status")?;
        if st & STATUS_FEATURES_OK == 0 {
            return Err("virtio device rejected features".into());
        }

        Ok(Self {
            common,
            notify,
            notify_mult,
            isr,
            device_cfg,
            features_lo: negotiated_lo,
        })
    }

    pub(crate) fn features_lo(&self) -> u32 {
        self.features_lo
    }

    pub(crate) fn device_cfg(&self) -> Option<&KernelMmio> {
        self.device_cfg.as_ref()
    }

    pub(crate) fn notify_mmio(&self) -> &KernelMmio {
        &self.notify
    }

    /// Configures and enables virtqueue `qidx` (capped at 64 entries).
    pub(crate) fn setup_queue(&self, owner: DeviceId, qidx: u16) -> Result<Virtqueue> {
        self.common
            .write16(COMMON_Q_SELECT, qidx)
            .map_err(|_| "virtio qselect")?;
        let max_size = self.common.read16(COMMON_Q_SIZE).map_err(|_| "virtio qsize")?;
        if max_size == 0 {
            return Err("virtio queue unavailable".into());
        }
        let size = max_size.min(64);
        let q_notify_off = self.common.read16(COMMON_Q_NOTIFY_OFF).map_err(|_| "virtio qnoff")?;
        let notify_byte_off = (u32::from(q_notify_off) * self.notify_mult) as usize;

        let vq = Virtqueue::alloc(owner, qidx, size, notify_byte_off)?;
        self.common.write16(COMMON_Q_SIZE, size).map_err(|_| "virtio qsize")?;
        #[allow(clippy::cast_possible_truncation)]
        {
            self.common
                .write32(COMMON_Q_DESC_LO, vq.desc_phys() as u32)
                .map_err(|_| "virtio qdesc")?;
            self.common
                .write32(COMMON_Q_DESC_HI, (vq.desc_phys() >> 32) as u32)
                .map_err(|_| "virtio qdesc")?;
            self.common
                .write32(COMMON_Q_AVAIL_LO, vq.avail_phys() as u32)
                .map_err(|_| "virtio qavail")?;
            self.common
                .write32(COMMON_Q_AVAIL_HI, (vq.avail_phys() >> 32) as u32)
                .map_err(|_| "virtio qavail")?;
            self.common
                .write32(COMMON_Q_USED_LO, vq.used_phys() as u32)
                .map_err(|_| "virtio qused")?;
            self.common
                .write32(COMMON_Q_USED_HI, (vq.used_phys() >> 32) as u32)
                .map_err(|_| "virtio qused")?;
        }
        self.common.write16(COMMON_Q_ENABLE, 1).map_err(|_| "virtio qenable")?;
        Ok(vq)
    }

    /// Routes queue `qidx`'s interrupt to MSI-X table entry `vector`. False if the device
    /// refuses (it answers `0xffff`, no vector), in which case the queue stays polled.
    pub(crate) fn set_queue_vector(&self, qidx: u16, vector: u16) -> bool {
        if self.common.write16(COMMON_Q_SELECT, qidx).is_err()
            || self.common.write16(COMMON_Q_MSIX_VECTOR, vector).is_err()
        {
            return false;
        }
        self.common.read16(COMMON_Q_MSIX_VECTOR).is_ok_and(|v| v == vector)
    }

    pub(crate) fn set_driver_ok(&self) -> Result<()> {
        self.common
            .write8(
                COMMON_STATUS,
                STATUS_ACKNOWLEDGE | STATUS_DRIVER | STATUS_FEATURES_OK | STATUS_DRIVER_OK,
            )
            .map_err(|_| "virtio driver_ok")?;
        Ok(())
    }

    pub(crate) fn ack_isr(&self) {
        if let Some(isr) = &self.isr {
            let _ = isr.read8(0);
        }
    }

    pub(crate) fn reset(&self) {
        let _ = self.common.write8(COMMON_STATUS, 0);
    }
}

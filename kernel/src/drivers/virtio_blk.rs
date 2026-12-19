//! Virtio 1.x block device driver (`#![forbid(unsafe_code)]`), registered on
//! `#S` with 9front's controller letter `sdF` (`sdF0`, `sdG0`, …).

#![forbid(unsafe_code)]

use alloc::boxed::Box;
use alloc::format;
use alloc::string::String;
use alloc::sync::Arc;

use devtree::{DriverSpec, MatchEntry, Naming, PciMatch, Rank};
use regs::MmioSpace as _;

use crate::drivers::virtio_pci::{VRING_DESC_F_WRITE, VirtioPci, Virtqueue};
use crate::port::devmgr::{self, AttachCx, DriverBinding, StopCx};
use crate::port::devsd::{self, SdDevice};
use crate::port::dma::DmaBuf;
use crate::port::error::Result;
use crate::port::iowait;
use crate::port::irq::{self, PciIrq};
use crate::port::lock::SpinLock;
use crate::port::pci;

const VIRTIO_BLK_T_IN: u32 = 0;
const VIRTIO_BLK_T_OUT: u32 = 1;
const VIRTIO_BLK_T_FLUSH: u32 = 4;
/// Feature bit 9: the device has a write cache and takes FLUSH requests.
const VIRTIO_BLK_F_FLUSH: u32 = 1 << 9;

const VIRTIO_BLK_S_OK: u8 = 0;

struct Inner {
    pci: VirtioPci,
    vq: Virtqueue,
    /// Reusable DMA scratch page:
    /// - `0..16`: request header (`type: u32, reserved: u32, sector: u64`)
    /// - `16`: 1-byte status
    /// - `512..65536`: bounce data buffer (up to 64 KiB - 512 B per transfer)
    io_buf: DmaBuf,
}

struct VirtioBlkDev {
    sectors: u64,
    /// `VIRTIO_BLK_F_FLUSH` was negotiated.
    flush_ok: bool,
    inner: SpinLock<Option<Inner>>,
    gate: &'static iowait::IoGate,
}

const DATA_OFF: usize = 512;
const MAX_XFER: usize = 32 * 1024; // 64 sectors per request

impl VirtioBlkDev {
    fn do_io(&self, req_type: u32, lba: u64, data: &mut [u8], is_write: bool) -> Result<()> {
        let mut op = BlkOp {
            dev: self,
            req_type,
            lba,
            data,
            is_write,
        };
        self.gate.run(&mut op, iowait::TIMEOUT_NS)
    }
}

/// One virtio-blk request, run by the device's gate. Each method takes the device lock for its own
/// short step and never holds it across the wait.
struct BlkOp<'a> {
    dev: &'a VirtioBlkDev,
    req_type: u32,
    lba: u64,
    data: &'a mut [u8],
    is_write: bool,
}

impl iowait::IoOp for BlkOp<'_> {
    fn start(&mut self) -> Result<()> {
        let mut guard = self.dev.inner.lock();
        let Inner { pci, vq, io_buf } = guard.as_mut().ok_or("virtio-blk detached")?;

        // Build 16-byte virtio_blk_req header.
        let buf = io_buf.as_mut_slice();
        buf[0..4].copy_from_slice(&self.req_type.to_le_bytes());
        buf[4..8].copy_from_slice(&0u32.to_le_bytes());
        buf[8..16].copy_from_slice(&self.lba.to_le_bytes());
        buf[16] = 0xff; // sentinel status
        if self.is_write && !self.data.is_empty() {
            buf[DATA_OFF..DATA_OFF + self.data.len()].copy_from_slice(self.data);
        }
        io_buf.sync_for_device();

        let hdr_phys = io_buf.phys();
        let status_phys = io_buf.phys() + 16;
        if self.data.is_empty() {
            vq.submit_chain(
                pci.notify_mmio(),
                &[(hdr_phys, 16, 0), (status_phys, 1, VRING_DESC_F_WRITE)],
            )
        } else {
            let data_phys = io_buf.phys() + DATA_OFF as u64;
            let data_flags = if self.is_write { 0 } else { VRING_DESC_F_WRITE };
            #[allow(clippy::cast_possible_truncation)]
            let data_len = self.data.len() as u32;
            vq.submit_chain(
                pci.notify_mmio(),
                &[
                    (hdr_phys, 16, 0),
                    (data_phys, data_len, data_flags),
                    (status_phys, 1, VRING_DESC_F_WRITE),
                ],
            )
        }
    }

    fn poll(&mut self) -> Option<Result<()>> {
        let mut guard = self.dev.inner.lock();
        let Some(Inner { pci, vq, io_buf }) = guard.as_mut() else {
            return Some(Err("virtio-blk detached".into()));
        };
        if !vq.try_complete() {
            return None;
        }
        pci.ack_isr();
        io_buf.sync_for_cpu();
        let status = io_buf.as_slice()[16];
        if status != VIRTIO_BLK_S_OK {
            return Some(Err("virtio-blk i/o error".into()));
        }
        if !self.is_write && !self.data.is_empty() {
            self.data
                .copy_from_slice(&io_buf.as_slice()[DATA_OFF..DATA_OFF + self.data.len()]);
        }
        Some(Ok(()))
    }

    fn timed_out(&mut self) {
        if let Some(inner) = self.dev.inner.lock().as_mut() {
            inner.vq.mark_stale();
        }
    }
}

impl SdDevice for VirtioBlkDev {
    fn sectors(&self) -> u64 {
        self.sectors
    }

    fn model(&self) -> &'static str {
        "virtio-blk"
    }

    fn read_blocks(&self, lba: u64, buf: &mut [u8]) -> Result<()> {
        if !buf.len().is_multiple_of(512) {
            return Err("unaligned virtio-blk read".into());
        }
        let mut off = 0usize;
        while off < buf.len() {
            let take = (buf.len() - off).min(MAX_XFER);
            let cur_lba = lba + (off / 512) as u64;
            self.do_io(VIRTIO_BLK_T_IN, cur_lba, &mut buf[off..off + take], false)?;
            off += take;
        }
        Ok(())
    }

    fn write_blocks(&self, lba: u64, buf: &[u8]) -> Result<()> {
        if !buf.len().is_multiple_of(512) {
            return Err("unaligned virtio-blk write".into());
        }
        let mut off = 0usize;
        let mut tmp = alloc::vec![0u8; buf.len().min(MAX_XFER)];
        while off < buf.len() {
            let take = (buf.len() - off).min(MAX_XFER);
            tmp[..take].copy_from_slice(&buf[off..off + take]);
            let cur_lba = lba + (off / 512) as u64;
            self.do_io(VIRTIO_BLK_T_OUT, cur_lba, &mut tmp[..take], true)?;
            off += take;
        }
        Ok(())
    }

    fn flush(&self) -> Result<()> {
        if self.flush_ok {
            self.do_io(VIRTIO_BLK_T_FLUSH, 0, &mut [], false)
        } else {
            // Without the feature the device is write-through: nothing to flush.
            Ok(())
        }
    }
}

struct VirtioBlkBinding {
    sd_name: String,
    dev: Arc<VirtioBlkDev>,
    /// Held so the vector is released when the binding goes.
    _irq: Option<PciIrq>,
}

/// MSI-X handler: only wakes the waiter, which polls the used ring itself.
fn blk_irq(slot: usize) {
    iowait::irq(slot);
}

impl DriverBinding for VirtioBlkBinding {
    fn stop(&mut self, _cx: &mut StopCx) {
        devsd::unregister_unit(&self.sd_name);
        if let Some(inner) = self.dev.inner.lock().take() {
            inner.pci.reset();
        }
    }
}

fn attach(cx: &AttachCx) -> Result<Box<dyn DriverBinding>> {
    let pdev = pci::device(cx.id)?;
    let vpci = VirtioPci::init(cx.id, &pdev, VIRTIO_BLK_F_FLUSH)?;
    let vq = vpci.setup_queue(cx.id, 0)?;
    let dev_cfg = vpci.device_cfg().ok_or("virtio-blk missing device cfg")?;
    let cap_lo = dev_cfg.read32(0).map_err(|_| "virtio-blk cap")?;
    let cap_hi = dev_cfg.read32(4).map_err(|_| "virtio-blk cap")?;
    let sectors = (u64::from(cap_hi) << 32) | u64::from(cap_lo);
    // One MSI-X vector for the request queue, else the legacy INTx pin; without either the
    // waiter spins.
    let (gate, irq_grant) = match iowait::alloc_gate() {
        Some((slot, gate)) => {
            let mut got = None;
            if !crate::port::config::no_msi()
                && let Ok((target, grant)) =
                    irq::alloc_msi(Some(cx.id), pdev.addr.requester_id(), 0, "virtio-blk", blk_irq, slot)
                && pci::enable_msix(&pdev, 0, target).is_ok()
                && vpci.set_queue_vector(0, 0)
            {
                got = Some(PciIrq::Msi(grant));
            }
            if got.is_none() {
                // Without MSI-X enabled the device raises its pin; `ack_isr` clears it.
                pci::disable_msi(pdev.addr);
                if let Ok(g) = irq::alloc_intx(&pdev, blk_irq, slot) {
                    gate.set_intx(g.member());
                    got = Some(PciIrq::Intx(g));
                }
            }
            if got.is_some() {
                gate.arm();
            }
            (gate, got)
        }
        None => (iowait::private_gate(), None),
    };
    vpci.set_driver_ok()?;

    let io_buf = DmaBuf::alloc(Some(cx.id), DATA_OFF + MAX_XFER)?;
    let flush_ok = vpci.features_lo() & VIRTIO_BLK_F_FLUSH != 0;
    let dev = Arc::new(VirtioBlkDev {
        sectors,
        flush_ok,
        inner: SpinLock::new(Some(Inner { pci: vpci, vq, io_buf })),
        gate,
    });
    let sd_name = format!("{}0", cx.unit_name);
    let _gate = devsd::register_unit(&sd_name, dev.clone());
    Ok(Box::new(VirtioBlkBinding {
        sd_name,
        dev,
        _irq: irq_grant,
    }))
}

const SPEC: DriverSpec = DriverSpec {
    name: "virtio-blk",
    naming: Naming::SdLetter(b'F'),
    matches: &[
        MatchEntry::Pci(PciMatch::device(0x1af4, 0x1042).with_rank(Rank::Exact)),
        MatchEntry::Pci(PciMatch::device(0x1af4, 0x1001).with_rank(Rank::Default)),
    ],
    user_tier: false,
};

/// Registers the `virtio-blk` driver with [`devmgr`].
pub(crate) fn register() {
    devmgr::register_driver(SPEC, attach);
}

pub(crate) mod ktests {
    use crate::port::{
        devmgr, devsd,
        ktest::{Fail, TestResult},
        pci,
    };

    pub(crate) fn virtio_blk_reads_gpt_and_resets() -> TestResult {
        // `sdF0` is the first virtio-blk disk only where no AHCI controller
        // came first: the X870E's second AHCI controller is `sdF0` (a data
        // disk), so look for the virtio-blk PCI function before the unit.
        let vblk_id = pci::all_devices()
            .into_iter()
            .find(|d| d.vendor == 0x1af4 && (d.device == 0x1001 || d.device == 0x1042))
            .map(|d| d.id);
        let Some(vblk_id) = vblk_id else {
            return Err(Fail::Skipped("no virtio-blk device"));
        };
        let Some(gate) = devsd::get_unit("sdF0") else {
            return Err(Fail::Skipped("no virtio-blk device"));
        };
        let mut sec = [0u8; 512];
        {
            let unit = gate.enter().map_err(|_| "sdF0 gate closed")?;
            unit.read_range(0, unit.sectors, 0, &mut sec)
                .map_err(|_| "sdF0 LBA 0 read failed")?;
            if sec[510] != 0x55 || sec[511] != 0xaa {
                return Err("sdF0 LBA 0 missing MBR 0x55aa signature".into());
            }
            unit.read_range(0, unit.sectors, 512, &mut sec)
                .map_err(|_| "sdF0 LBA 1 read failed")?;
            if &sec[0..8] != b"EFI PART" {
                return Err("sdF0 LBA 1 missing EFI PART GPT signature".into());
            }
        }

        // Detach/reattach stress (DRIVER-MODEL.md §5.3): reset virtio-blk and re-read GPT!
        for _ in 0..2 {
            devmgr::reset(vblk_id).map_err(|_| "virtio-blk reset failed")?;
        }
        // Old gate must now be revoked (EHUNGUP).
        if gate.enter().is_ok() {
            return Err("old sdF0 gate still open after reset".into());
        }
        drop(gate);

        let gate2 = devsd::get_unit("sdF0").ok_or("sdF0 missing after reset")?;
        let unit2 = gate2.enter().map_err(|_| "sdF0 gate closed after reset")?;
        sec.fill(0);
        unit2
            .read_range(0, unit2.sectors, 512, &mut sec)
            .map_err(|_| "sdF0 post-reset read failed")?;
        if &sec[0..8] != b"EFI PART" {
            return Err("sdF0 post-reset GPT mismatch".into());
        }
        Ok(())
    }
}

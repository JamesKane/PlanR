//! `NVMe` block storage driver (`#![forbid(unsafe_code)]`), registered on `#S`
//! with 9front's controller letter `sdN` (`sdN0`, `sdO0`, …).

#![forbid(unsafe_code)]

use alloc::boxed::Box;
use alloc::format;
use alloc::string::String;
use alloc::sync::Arc;
use core::sync::atomic::{Ordering, fence};

use devtree::{DriverSpec, MatchEntry, Naming, PciMatch, Rank};
use regs::{MmioSpace as _, reg_block};

use crate::port::clock;
use crate::port::devmgr::{self, AttachCx, DriverBinding, StopCx};
use crate::port::devsd::{self, SdDevice};
use crate::port::dma::{DmaBuf, KernelMmio};
use crate::port::error::Result;
use crate::port::iowait;
use crate::port::irq::{self, PciIrq};
use crate::port::lock::SpinLock;
use crate::port::pci;

reg_block! {
    /// NVMe 1.4+ controller registers (BAR0).
    pub(crate) struct NvmeRegs {
        ro 0x00 => cap:   u64,
        ro 0x08 => vs:    u32,
        rw 0x0c => intms: u32,
        rw 0x10 => intmc: u32,
        rw 0x14 => cc:    u32,
        ro 0x1c => csts:  u32,
        rw 0x24 => aqa:   u32,
        rw 0x28 => asq:   u64,
        rw 0x30 => acq:   u64,
    }
}

const CC_EN: u32 = 1 << 0;
const CC_SHN_NORMAL: u32 = 1 << 14;
const CC_IOSQES_64B: u32 = 6 << 16;
const CC_IOCQES_16B: u32 = 4 << 20;

const CSTS_RDY: u32 = 1 << 0;
const CSTS_CFS: u32 = 1 << 1;
const CSTS_SHST_MASK: u32 = 3 << 2;
const CSTS_SHST_DONE: u32 = 2 << 2;

const ADMIN_OP_CREATE_IOSQ: u8 = 0x01;
const ADMIN_OP_CREATE_IOCQ: u8 = 0x05;
const ADMIN_OP_IDENTIFY: u8 = 0x06;

const NVM_OP_FLUSH: u8 = 0x00;
const NVM_OP_WRITE: u8 = 0x01;
const NVM_OP_READ: u8 = 0x02;

const Q_DEPTH: u16 = 64;
const PAGE_SIZE: usize = 4096;
/// Maximum transfer size per `NVMe` command (64 KiB = 16 pages, exercising PRP lists).
const MAX_XFER: usize = 16 * PAGE_SIZE;

struct QueuePair {
    qid: u16,
    sq: DmaBuf,
    cq: DmaBuf,
    sq_tail: u16,
    cq_head: u16,
    cq_phase: u16,
    next_cid: u16,
    /// Command id of a command that timed out. The controller may still
    /// complete it, and may still DMA through its buffers, so the queue is
    /// not used again until that completion has been reaped.
    stale_cid: Option<u16>,
}

impl QueuePair {
    fn alloc(owner: devtree::DeviceId, qid: u16) -> Result<Self> {
        let sq = DmaBuf::alloc(Some(owner), usize::from(Q_DEPTH) * 64)?;
        let cq = DmaBuf::alloc(Some(owner), usize::from(Q_DEPTH) * 16)?;
        Ok(Self {
            qid,
            sq,
            cq,
            sq_tail: 0,
            cq_head: 0,
            cq_phase: 1,
            next_cid: 1,
            stale_cid: None,
        })
    }

    fn sq_doorbell_off(&self, stride: usize) -> usize {
        0x1000 + usize::from(self.qid) * 2 * stride
    }

    fn cq_doorbell_off(&self, stride: usize) -> usize {
        0x1000 + (usize::from(self.qid) * 2 + 1) * stride
    }

    /// Posts a command and returns its id; completion is seen by [`QueuePair::check`].
    #[allow(clippy::too_many_arguments)]
    fn submit(
        &mut self,
        mmio: &KernelMmio,
        stride: usize,
        opcode: u8,
        nsid: u32,
        prp1: u64,
        prp2: u64,
        cdw10: u32,
        cdw11: u32,
        cdw12: u32,
    ) -> Result<u16> {
        // A previous command timed out: wait for its completion before
        // reusing the queue or its data buffers.
        if self.stale_cid.is_some() {
            self.reap_stale(mmio, stride)?;
        }
        let cid = self.next_cid;
        self.next_cid = self.next_cid.wrapping_add(1).max(1);

        let slot = usize::from(self.sq_tail) * 64;
        let mut cmd = [0u8; 64];
        let header = u32::from(opcode) | (u32::from(cid) << 16);
        cmd[0..4].copy_from_slice(&header.to_le_bytes());
        cmd[4..8].copy_from_slice(&nsid.to_le_bytes());
        cmd[24..32].copy_from_slice(&prp1.to_le_bytes());
        cmd[32..40].copy_from_slice(&prp2.to_le_bytes());
        cmd[40..44].copy_from_slice(&cdw10.to_le_bytes());
        cmd[44..48].copy_from_slice(&cdw11.to_le_bytes());
        cmd[48..52].copy_from_slice(&cdw12.to_le_bytes());
        self.sq.as_mut_slice()[slot..slot + 64].copy_from_slice(&cmd);
        self.sq.sync_for_device();

        self.sq_tail = (self.sq_tail + 1) % Q_DEPTH;
        fence(Ordering::SeqCst);
        mmio.write32(self.sq_doorbell_off(stride), u32::from(self.sq_tail))
            .map_err(|_| "nvme sq doorbell write failed")?;

        Ok(cid)
    }

    /// Posts a command and polls for it, for the admin queue and set-up.
    #[allow(clippy::too_many_arguments)]
    fn submit_and_wait(
        &mut self,
        mmio: &KernelMmio,
        stride: usize,
        opcode: u8,
        nsid: u32,
        prp1: u64,
        prp2: u64,
        cdw10: u32,
        cdw11: u32,
        cdw12: u32,
    ) -> Result<u32> {
        let cid = self.submit(mmio, stride, opcode, nsid, prp1, prp2, cdw10, cdw11, cdw12)?;
        if let Some(dw0) = self.wait_completion(mmio, stride, cid)? {
            Ok(dw0)
        } else {
            self.stale_cid = Some(cid);
            Err("nvme command timed out".into())
        }
    }

    /// Polls for the completion of command `cid`. `Ok(None)` is a timeout. A
    /// completion of the earlier timed-out command is consumed on the way.
    fn wait_completion(&mut self, mmio: &KernelMmio, stride: usize, cid: u16) -> Result<Option<u32>> {
        for _ in 0..50_000_000u32 {
            if let Some(dw0) = self.check(mmio, stride, cid)? {
                return Ok(Some(dw0));
            }
            core::hint::spin_loop();
        }
        Ok(None)
    }

    /// One look at the completion queue for command `cid`: `Ok(None)` if it has not completed.
    /// Completions of an earlier timed-out command are consumed on the way.
    fn check(&mut self, mmio: &KernelMmio, stride: usize, cid: u16) -> Result<Option<u32>> {
        loop {
            let cq_off = usize::from(self.cq_head) * 16;
            self.cq.sync_for_cpu();
            let s = self.cq.as_slice();
            let status_phase = u16::from_le_bytes([s[cq_off + 14], s[cq_off + 15]]);
            if (status_phase & 1) != self.cq_phase {
                return Ok(None);
            }
            let dw0 = u32::from_le_bytes([s[cq_off], s[cq_off + 1], s[cq_off + 2], s[cq_off + 3]]);
            let cqe_cid = u16::from_le_bytes([s[cq_off + 12], s[cq_off + 13]]);
            let sc = (status_phase >> 1) & 0x7fff;

            self.cq_head += 1;
            if self.cq_head == Q_DEPTH {
                self.cq_head = 0;
                self.cq_phase ^= 1;
            }
            mmio.write32(self.cq_doorbell_off(stride), u32::from(self.cq_head))
                .map_err(|_| "nvme cq doorbell write failed")?;

            if self.stale_cid == Some(cqe_cid) && cqe_cid != cid {
                self.stale_cid = None;
                continue;
            }
            if cqe_cid != cid {
                return Err("nvme completion cid mismatch".into());
            }
            if sc != 0 {
                return Err("nvme command failed".into());
            }
            return Ok(Some(dw0));
        }
    }

    /// Waits for the completion of the command that timed out.
    fn reap_stale(&mut self, mmio: &KernelMmio, stride: usize) -> Result<()> {
        let Some(stale) = self.stale_cid else {
            return Ok(());
        };
        // Wait for it as if it were the command being run; a timeout leaves
        // the queue marked busy.
        match self.wait_completion(mmio, stride, stale) {
            Ok(Some(_)) | Err(_) => {
                // Completed (with whatever status): the queue is clean.
                self.stale_cid = None;
                Ok(())
            }
            Ok(None) => Err("nvme queue busy: an earlier command never completed".into()),
        }
    }
}

struct Inner {
    regs: NvmeRegs<KernelMmio>,
    stride: usize,
    _admin: QueuePair,
    io: QueuePair,
    io_buf: DmaBuf,
    prp_list: DmaBuf,
}

impl Inner {
    fn shutdown(&self) {
        let m = self.regs.mmio();
        if let Ok(cc) = self.regs.cc().read(m) {
            let _ = self.regs.cc().write(m, (cc & !(3 << 14)) | CC_SHN_NORMAL);
            // A normal shutdown can take the controller seconds (CAP.TO / RTD3).
            for _ in 0..200_000_000u32 {
                if self
                    .regs
                    .csts()
                    .read(m)
                    .is_ok_and(|s| (s & CSTS_SHST_MASK) == CSTS_SHST_DONE)
                {
                    break;
                }
                core::hint::spin_loop();
            }
            let _ = self.regs.cc().write(m, 0);
        }
    }
}

struct NvmeDev {
    nsid: u32,
    sectors: u64,
    secsize: u32,
    model: String,
    serial: String,
    inner: SpinLock<Option<Inner>>,
    gate: &'static iowait::IoGate,
}

impl NvmeDev {
    fn do_rw(&self, opcode: u8, lba: u64, data: &mut [u8], is_write: bool) -> Result<()> {
        let ss = self.secsize as usize;
        let nblocks = data.len() / ss;
        if nblocks == 0 || data.len() > MAX_XFER {
            return Err("nvme transfer size out of bounds".into());
        }
        let mut op = NvmeOp {
            dev: self,
            opcode,
            lba,
            nblocks,
            data,
            is_write,
            cid: None,
        };
        self.gate.run(&mut op, iowait::TIMEOUT_NS)
    }
}

/// One `NVMe` command, run by the device's [`iowait::IoGate`]. Each method takes the device lock
/// for its own short step and never holds it across the wait.
struct NvmeOp<'a> {
    dev: &'a NvmeDev,
    opcode: u8,
    lba: u64,
    nblocks: usize,
    data: &'a mut [u8],
    is_write: bool,
    cid: Option<u16>,
}

impl iowait::IoOp for NvmeOp<'_> {
    fn start(&mut self) -> Result<()> {
        let mut guard = self.dev.inner.lock();
        let inner = guard.as_mut().ok_or("nvme detached")?;
        if self.opcode == NVM_OP_FLUSH {
            self.cid = Some(inner.io.submit(
                inner.regs.mmio(),
                inner.stride,
                NVM_OP_FLUSH,
                self.dev.nsid,
                0,
                0,
                0,
                0,
                0,
            )?);
            return Ok(());
        }
        if self.is_write {
            inner.io_buf.as_mut_slice()[..self.data.len()].copy_from_slice(self.data);
        }
        inner.io_buf.sync_for_device();

        let prp1 = inner.io_buf.phys();
        let pages = self.data.len().div_ceil(PAGE_SIZE);
        let prp2 = if pages <= 1 {
            0
        } else if pages == 2 {
            prp1 + PAGE_SIZE as u64
        } else {
            let list = inner.prp_list.as_mut_slice();
            for p in 1..pages {
                let addr = prp1 + (p * PAGE_SIZE) as u64;
                list[(p - 1) * 8..p * 8].copy_from_slice(&addr.to_le_bytes());
            }
            inner.prp_list.sync_for_device();
            inner.prp_list.phys()
        };

        #[allow(clippy::cast_possible_truncation)]
        let cdw10 = self.lba as u32;
        #[allow(clippy::cast_possible_truncation)]
        let cdw11 = (self.lba >> 32) as u32;
        #[allow(clippy::cast_possible_truncation)]
        let cdw12 = (self.nblocks - 1) as u32;
        self.cid = Some(inner.io.submit(
            inner.regs.mmio(),
            inner.stride,
            self.opcode,
            self.dev.nsid,
            prp1,
            prp2,
            cdw10,
            cdw11,
            cdw12,
        )?);
        Ok(())
    }

    fn poll(&mut self) -> Option<Result<()>> {
        let cid = self.cid?;
        let mut guard = self.dev.inner.lock();
        let Some(inner) = guard.as_mut() else {
            return Some(Err("nvme detached".into()));
        };
        match inner.io.check(inner.regs.mmio(), inner.stride, cid) {
            Ok(None) => None,
            Ok(Some(_)) => {
                if !self.is_write && self.opcode != NVM_OP_FLUSH {
                    inner.io_buf.sync_for_cpu();
                    self.data.copy_from_slice(&inner.io_buf.as_slice()[..self.data.len()]);
                }
                Some(Ok(()))
            }
            Err(e) => Some(Err(e)),
        }
    }

    fn timed_out(&mut self) {
        if let (Some(cid), Some(inner)) = (self.cid, self.dev.inner.lock().as_mut()) {
            inner.io.stale_cid = Some(cid);
        }
    }
}

impl SdDevice for NvmeDev {
    fn sectors(&self) -> u64 {
        self.sectors
    }

    fn sector_size(&self) -> u32 {
        self.secsize
    }

    fn model(&self) -> &str {
        &self.model
    }

    fn serial(&self) -> &str {
        &self.serial
    }

    fn read_blocks(&self, lba: u64, buf: &mut [u8]) -> Result<()> {
        let ss = self.secsize as usize;
        if !buf.len().is_multiple_of(ss) {
            return Err("unaligned nvme read".into());
        }
        let mut off = 0usize;
        while off < buf.len() {
            let take = (buf.len() - off).min(MAX_XFER);
            let cur_lba = lba + (off / ss) as u64;
            self.do_rw(NVM_OP_READ, cur_lba, &mut buf[off..off + take], false)?;
            off += take;
        }
        Ok(())
    }

    fn write_blocks(&self, lba: u64, buf: &[u8]) -> Result<()> {
        let ss = self.secsize as usize;
        if !buf.len().is_multiple_of(ss) {
            return Err("unaligned nvme write".into());
        }
        let mut off = 0usize;
        let mut tmp = alloc::vec![0u8; buf.len().min(MAX_XFER)];
        while off < buf.len() {
            let take = (buf.len() - off).min(MAX_XFER);
            tmp[..take].copy_from_slice(&buf[off..off + take]);
            let cur_lba = lba + (off / ss) as u64;
            self.do_rw(NVM_OP_WRITE, cur_lba, &mut tmp[..take], true)?;
            off += take;
        }
        Ok(())
    }

    fn flush(&self) -> Result<()> {
        let mut op = NvmeOp {
            dev: self,
            opcode: NVM_OP_FLUSH,
            lba: 0,
            nblocks: 0,
            data: &mut [],
            is_write: false,
            cid: None,
        };
        self.gate.run(&mut op, iowait::TIMEOUT_NS)
    }
}

struct NvmeBinding {
    sd_name: String,
    dev: Arc<NvmeDev>,
    /// Held so the vector is released when the binding goes.
    _irq: Option<PciIrq>,
}

impl DriverBinding for NvmeBinding {
    fn stop(&mut self, _cx: &mut StopCx) {
        devsd::unregister_unit(&self.sd_name);
        if let Some(inner) = self.dev.inner.lock().take() {
            inner.shutdown();
        }
    }
}

fn wait_rdy(regs: &NvmeRegs<KernelMmio>, want: bool, timeout_ms: u64) -> Result<()> {
    let m = regs.mmio();
    let deadline = clock::now_ns().saturating_add(timeout_ms.max(500).saturating_mul(1_000_000));
    loop {
        let st = regs.csts().read(m).map_err(|_| "nvme csts read failed")?;
        if st & CSTS_CFS != 0 {
            return Err("nvme controller fatal status".into());
        }
        if ((st & CSTS_RDY) != 0) == want {
            return Ok(());
        }
        if clock::now_ns() >= deadline {
            return Err("nvme controller ready timeout".into());
        }
        core::hint::spin_loop();
    }
}

/// MSI handler: only wakes the waiter, which polls the queue itself.
fn nvme_irq(slot: usize) {
    iowait::irq(slot);
}

/// The device's gate, armed if an interrupt now reaches it: MSI-X or MSI, else the legacy `INTx` pin.
fn wire_irq(owner: devtree::DeviceId, pdev: &pci::PciDevice) -> (&'static iowait::IoGate, Option<PciIrq>) {
    let Some((slot, gate)) = iowait::alloc_gate() else {
        return (iowait::private_gate(), None);
    };
    if !crate::port::config::no_msi()
        && let Ok((target, grant)) = irq::alloc_msi(Some(owner), pdev.addr.requester_id(), 0, "nvme", nvme_irq, slot)
        && (pci::enable_msix(pdev, 0, target).is_ok() || pci::enable_msi(pdev.addr, target).is_ok())
    {
        gate.arm();
        return (gate, Some(PciIrq::Msi(grant)));
    }
    if let Ok(g) = irq::alloc_intx(pdev, nvme_irq, slot) {
        gate.set_intx(g.member());
        gate.arm();
        return (gate, Some(PciIrq::Intx(g)));
    }
    (gate, None)
}

#[allow(clippy::too_many_lines)]
fn attach(cx: &AttachCx) -> Result<Box<dyn DriverBinding>> {
    let pdev = pci::device(cx.id)?;
    pci::disable_msi(pdev.addr);
    pci::enable_bus_master(pdev.addr, true);

    let bar0 = pdev
        .bars
        .iter()
        .find(|b| b.index == 0 && !b.is_io && b.base != 0)
        .ok_or("nvme missing BAR0")?;
    let mmio_size = usize::try_from(bar0.size.clamp(0x4000, 0x10_0000)).map_err(|_| "nvme BAR0 size")?;
    let regs = NvmeRegs::new(KernelMmio::map(Some(cx.id), bar0.base, mmio_size)?);

    let cap = regs.cap().read(regs.mmio()).map_err(|_| "nvme cap read")?;
    let dstrd = ((cap >> 32) & 0xf) as usize;
    let stride = 4usize << dstrd;
    // CAP.TO is in 500 ms units (NVMe 1.4 §3.1.1).
    let timeout_ms = (((cap >> 24) & 0xff).max(4)) * 500;

    // Mask all interrupts (polling mode) and disable controller.
    let _ = regs.intms().write(regs.mmio(), 0xffff_ffff);
    let cc = regs.cc().read(regs.mmio()).map_err(|_| "nvme cc read")?;
    if cc & CC_EN != 0 {
        regs.cc()
            .write(regs.mmio(), cc & !CC_EN)
            .map_err(|_| "nvme cc disable")?;
        wait_rdy(&regs, false, timeout_ms)?;
    }

    let mut admin = QueuePair::alloc(cx.id, 0)?;
    let aqa = (u32::from(Q_DEPTH - 1) << 16) | u32::from(Q_DEPTH - 1);
    regs.aqa().write(regs.mmio(), aqa).map_err(|_| "nvme aqa write")?;
    regs.asq()
        .write(regs.mmio(), admin.sq.phys())
        .map_err(|_| "nvme asq write")?;
    regs.acq()
        .write(regs.mmio(), admin.cq.phys())
        .map_err(|_| "nvme acq write")?;
    regs.cc()
        .write(regs.mmio(), CC_IOCQES_16B | CC_IOSQES_64B | CC_EN)
        .map_err(|_| "nvme cc enable")?;
    wait_rdy(&regs, true, timeout_ms)?;

    // Identify Controller (CNS=1) to read serial and model strings.
    let ident_buf = DmaBuf::alloc(Some(cx.id), PAGE_SIZE)?;
    admin.submit_and_wait(
        regs.mmio(),
        stride,
        ADMIN_OP_IDENTIFY,
        0,
        ident_buf.phys(),
        0,
        1, // CNS = Identify Controller
        0,
        0,
    )?;
    ident_buf.sync_for_cpu();
    let serial = core::str::from_utf8(&ident_buf.as_slice()[4..24])
        .unwrap_or("")
        .trim()
        .to_string();
    let model = core::str::from_utf8(&ident_buf.as_slice()[24..64])
        .unwrap_or("nvme")
        .trim()
        .to_string();

    // The first active namespace (CNS=2 lists them in ascending order). A
    // controller that does not answer the list gets namespace 1.
    let nsid = match admin.submit_and_wait(
        regs.mmio(),
        stride,
        ADMIN_OP_IDENTIFY,
        0,
        ident_buf.phys(),
        0,
        2, // CNS = Active Namespace ID list
        0,
        0,
    ) {
        Ok(_) => {
            ident_buf.sync_for_cpu();
            let b = ident_buf.as_slice();
            match u32::from_le_bytes([b[0], b[1], b[2], b[3]]) {
                0 => 1,
                n => n,
            }
        }
        Err(_) => 1,
    };

    // Identify that namespace (CNS=0).
    admin.submit_and_wait(
        regs.mmio(),
        stride,
        ADMIN_OP_IDENTIFY,
        nsid,
        ident_buf.phys(),
        0,
        0, // CNS = Identify Namespace
        0,
        0,
    )?;
    ident_buf.sync_for_cpu();
    let ns = ident_buf.as_slice();
    let sectors = u64::from_le_bytes([ns[0], ns[1], ns[2], ns[3], ns[4], ns[5], ns[6], ns[7]]);
    if sectors == 0 {
        return Err("nvme namespace is empty".into());
    }
    let flbas = usize::from(ns[26] & 0x0f);
    let lbaf_off = 128 + flbas * 4;
    let lbaf = u32::from_le_bytes([ns[lbaf_off], ns[lbaf_off + 1], ns[lbaf_off + 2], ns[lbaf_off + 3]]);
    let lbads = (lbaf >> 16) & 0xff;
    let secsize = 1u32.checked_shl(lbads).unwrap_or(512);
    if !(512..=4096).contains(&secsize) {
        return Err("nvme unsupported sector size".into());
    }
    drop(ident_buf);

    // One MSI-X (or MSI) vector for the I/O completion queue. Without it the waiter spins.
    let (gate, irq_grant) = wire_irq(cx.id, &pdev);
    if irq_grant.is_some() {
        // MSI uses INTMS/INTMC; MSI-X ignores them. Unmask what attach masked.
        let _ = regs.intmc().write(regs.mmio(), 0xffff_ffff);
    }

    // Create I/O CQ (QID=1) and I/O SQ (QID=1).
    let io = QueuePair::alloc(cx.id, 1)?;
    admin.submit_and_wait(
        regs.mmio(),
        stride,
        ADMIN_OP_CREATE_IOCQ,
        0,
        io.cq.phys(),
        0,
        (u32::from(Q_DEPTH - 1) << 16) | 1,
        1 | if irq_grant.is_some() { 2 } else { 0 }, // PC=1, IEN when a vector is wired, IV=0
        0,
    )?;
    admin.submit_and_wait(
        regs.mmio(),
        stride,
        ADMIN_OP_CREATE_IOSQ,
        0,
        io.sq.phys(),
        0,
        (u32::from(Q_DEPTH - 1) << 16) | 1,
        (1 << 16) | 1, // CQID=1, PC=1
        0,
    )?;

    let io_buf = DmaBuf::alloc(Some(cx.id), MAX_XFER)?;
    let prp_list = DmaBuf::alloc(Some(cx.id), PAGE_SIZE)?;
    let dev = Arc::new(NvmeDev {
        gate,
        nsid,
        sectors,
        secsize,
        model: if model.is_empty() { String::from("nvme") } else { model },
        serial,
        inner: SpinLock::new(Some(Inner {
            regs,
            stride,
            _admin: admin,
            io,
            io_buf,
            prp_list,
        })),
    });
    let sd_name = format!("{}0", cx.unit_name);
    let _gate = devsd::register_unit(&sd_name, dev.clone());
    Ok(Box::new(NvmeBinding {
        sd_name,
        dev,
        _irq: irq_grant,
    }))
}

use alloc::string::ToString as _;

const SPEC: DriverSpec = DriverSpec {
    name: "nvme",
    naming: Naming::SdLetter(b'N'),
    matches: &[MatchEntry::Pci(PciMatch::class(0x01_08_02).with_rank(Rank::Default))],
    user_tier: false,
};

/// Registers the `NVMe` driver with [`devmgr`].
pub(crate) fn register() {
    devmgr::register_driver(SPEC, attach);
}

pub(crate) mod ktests {
    use alloc::vec;

    use crate::port::{
        devmgr, devsd,
        ktest::{Fail, TestResult},
        pci,
    };

    pub(crate) fn nvme_rw_flush_and_reset() -> TestResult {
        let Some(gate) = devsd::get_unit("sdN0") else {
            return Err(Fail::Skipped("no NVMe device"));
        };
        let mut orig = vec![0u8; 16384];
        let mut pattern = vec![0u8; 16384];
        for (i, b) in pattern.iter_mut().enumerate() {
            #[allow(clippy::cast_possible_truncation)]
            {
                *b = ((i * 31) ^ 0xa5) as u8;
            }
        }
        let mut readback = vec![0u8; 16384];
        let is_qemu_scratch = {
            let unit = gate.enter().map_err(|_| "sdN0 gate closed")?;
            let off = 64 * u64::from(unit.secsize);
            unit.read_range(0, unit.sectors, off, &mut orig)
                .map_err(|_| "sdN0 read failed")?;
            if unit.is_qemu_virtual() {
                // QEMU virtual scratch NVMe: exercise 16 KiB PRP-list write, flush & restore.
                let irqs_before = crate::port::iowait::irq_count();
                let _ = unit.write_ctl("rw");
                unit.write_range(0, unit.sectors, off, &pattern)
                    .map_err(|_| "sdN0 write failed")?;
                unit.dev.flush().map_err(|_| "sdN0 flush failed")?;
                unit.read_range(0, unit.sectors, off, &mut readback)
                    .map_err(|_| "sdN0 readback failed")?;
                if readback != pattern {
                    return Err("sdN0 16 KiB PRP-list readback mismatch".into());
                }
                unit.write_range(0, unit.sectors, off, &orig)
                    .map_err(|_| "sdN0 restore failed")?;
                unit.dev.flush().map_err(|_| "sdN0 restore flush failed")?;
                // QEMU's controller does signal MSI-X; if none arrived the waits were all polled.
                // A level-triggered INTx pin can drop (the polled completion acknowledges it) before
                // a command-sized window sees it, so there the line need only have delivered
                // some interrupt since boot.
                let taken = if crate::port::config::no_msi() {
                    crate::port::irq::intx_count() != 0
                } else {
                    crate::port::iowait::irq_count() != irqs_before
                };
                if !taken {
                    return Err("sdN0: no completion interrupt was taken".into());
                }
                true
            } else {
                // Storage safety rule: NEVER write to a physical NVMe in ktests!
                // On foreign/shared disks, actively verify whole-disk writes are refused.
                if !unit.is_range_writable(0, unit.sectors) {
                    if unit.write_range(0, unit.sectors, off, &pattern).is_ok() {
                        return Err("storage safety violation: foreign physical NVMe accepted write".into());
                    }
                    if unit.write_ctl("rw").is_ok() {
                        return Err("storage safety violation: foreign physical NVMe accepted ctl rw".into());
                    }
                }
                false
            }
        };
        if !is_qemu_scratch {
            return Ok(());
        }

        // Detach/reattach stress (2x reset) + verify old gate revoked & zero leaks.
        let nvme_id = pci::all_devices()
            .into_iter()
            .find(|d| d.class == 0x01_08_02)
            .map(|d| d.id)
            .ok_or("nvme PCI node not found")?;
        for _ in 0..2 {
            devmgr::reset(nvme_id).map_err(|_| "nvme reset failed")?;
        }
        if gate.enter().is_ok() {
            return Err("old sdN0 gate still open after reset".into());
        }
        drop(gate);

        let gate2 = devsd::get_unit("sdN0").ok_or("sdN0 missing after reset")?;
        let unit2 = gate2.enter().map_err(|_| "sdN0 gate closed after reset")?;
        readback.fill(0);
        let off = 64 * u64::from(unit2.secsize);
        unit2
            .read_range(0, unit2.sectors, off, &mut readback)
            .map_err(|_| "sdN0 post-reset read failed")?;
        if readback != orig {
            return Err("sdN0 post-reset read mismatch".into());
        }
        Ok(())
    }
}

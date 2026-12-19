//! AHCI SATA block storage driver (`#![forbid(unsafe_code)]`), registered on
//! `#S` with 9front's controller letter `sdE` (`sdE0`, `sdE1`, …).

#![forbid(unsafe_code)]

use alloc::boxed::Box;
use alloc::format;
use alloc::string::String;
use alloc::sync::Arc;
use alloc::vec::Vec;
use core::sync::atomic::{Ordering, fence};

use devtree::{DriverSpec, MatchEntry, Naming, PciMatch, Rank};
use regs::{MmioSpace as _, reg_block};

use crate::port::devmgr::{self, AttachCx, DriverBinding, StopCx};
use crate::port::devsd::{self, SdDevice};
use crate::port::dma::{DmaBuf, KernelMmio};
use crate::port::error::Result;
use crate::port::iowait;
use crate::port::irq::{self, PciIrq};
use crate::port::lock::SpinLock;
use crate::port::pci;

reg_block! {
    /// AHCI HBA generic host control registers (ABAR / BAR5).
    pub(crate) struct HbaRegs {
        ro 0x00 => cap: u32,
        rw 0x04 => ghc: u32,
        rw 0x08 => is:  u32,
        ro 0x0c => pi:  u32,
        ro 0x10 => vs:  u32,
    }
}

const GHC_AE: u32 = 1 << 31;
const GHC_IE: u32 = 1 << 1;

const PORT_BASE: usize = 0x100;
const PORT_STRIDE: usize = 0x80;

const P_CLB: usize = 0x00;
const P_CLBU: usize = 0x04;
const P_FB: usize = 0x08;
const P_FBU: usize = 0x0c;
const P_IS: usize = 0x10;
const P_IE: usize = 0x14;
const P_CMD: usize = 0x18;
const P_TFD: usize = 0x20;
const P_SIG: usize = 0x24;
const P_SSTS: usize = 0x28;
const P_SCTL: usize = 0x2c;
const P_SERR: usize = 0x30;
const P_CI: usize = 0x38;

/// `PxIE`: device-to-host FIS, PIO setup, DMA setup and set-device-bits completions.
const P_IE_COMPLETION: u32 = 0xf;
/// `PxIE`: task file error, host bus fatal, host bus data and interface fatal errors.
const P_IE_ERRORS: u32 = 0xf << 27;

const P_CMD_ST: u32 = 1 << 0;
const P_CMD_SUD: u32 = 1 << 1;
const P_CMD_POD: u32 = 1 << 2;
const P_CMD_FRE: u32 = 1 << 4;
const P_CMD_FR: u32 = 1 << 14;
const P_CMD_CR: u32 = 1 << 15;

const P_TFD_ERR: u32 = 1 << 0;
const P_TFD_DRQ: u32 = 1 << 3;
const P_TFD_BSY: u32 = 1 << 7;

const SATA_SIG_ATA: u32 = 0x0000_0101;
const FIS_TYPE_REG_H2D: u8 = 0x27;

const ATA_CMD_READ_DMA_EXT: u8 = 0x25;
const ATA_CMD_WRITE_DMA_EXT: u8 = 0x35;
const ATA_CMD_FLUSH_EXT: u8 = 0xea;
const ATA_CMD_IDENTIFY: u8 = 0xec;

const CL_OFF: usize = 0x000;
const FB_OFF: usize = 0x400;
const CT_OFF: usize = 0x500;
const MAX_XFER: usize = 64 * 1024; // 128 sectors per DMA command

struct PortInner {
    hba: Arc<HbaRegs<KernelMmio>>,
    port: usize,
    mem: DmaBuf,
    io_buf: DmaBuf,
}

impl PortInner {
    fn pread(&self, reg: usize) -> Result<u32> {
        self.hba
            .mmio()
            .read32(PORT_BASE + self.port * PORT_STRIDE + reg)
            .map_err(|_| "ahci port read failed".into())
    }

    fn pwrite(&self, reg: usize, val: u32) -> Result<()> {
        self.hba
            .mmio()
            .write32(PORT_BASE + self.port * PORT_STRIDE + reg, val)
            .map_err(|_| "ahci port write failed".into())
    }

    fn stop_cmd(&self) -> Result<()> {
        let mut cmd = self.pread(P_CMD)?;
        cmd &= !(P_CMD_ST | P_CMD_FRE);
        self.pwrite(P_CMD, cmd)?;
        for _ in 0..5_000_000u32 {
            let cur = self.pread(P_CMD)?;
            if cur & (P_CMD_CR | P_CMD_FR) == 0 {
                return Ok(());
            }
            core::hint::spin_loop();
        }
        Err("ahci port stop timeout".into())
    }

    fn start_cmd(&self) -> Result<()> {
        for _ in 0..5_000_000u32 {
            if self.pread(P_CMD)? & P_CMD_CR == 0 {
                break;
            }
            core::hint::spin_loop();
        }
        let cmd = self.pread(P_CMD)?;
        self.pwrite(P_CMD, cmd | P_CMD_SUD | P_CMD_POD | P_CMD_FRE | P_CMD_ST)
    }

    /// Brings the port back to a usable state after an error or a timeout:
    /// stops the command engine, clears the error state, issues a COMRESET if
    /// the device is still busy, and restarts. A command that was in flight is
    /// dead afterwards, so its buffers are safe to reuse.
    fn recover(&mut self) -> Result<()> {
        let _ = self.stop_cmd();
        self.pwrite(P_IS, 0xffff_ffff)?;
        self.pwrite(P_SERR, 0xffff_ffff)?;
        if self.pread(P_TFD)? & (P_TFD_BSY | P_TFD_DRQ) != 0 {
            // COMRESET: hold DET=1 for over a millisecond, then release.
            let sctl = self.pread(P_SCTL)?;
            self.pwrite(P_SCTL, (sctl & !0xf) | 1)?;
            for _ in 0..2_000_000u32 {
                core::hint::spin_loop();
            }
            self.pwrite(P_SCTL, sctl & !0xf)?;
            let mut up = false;
            for _ in 0..50_000_000u32 {
                if self.pread(P_SSTS)? & 0xf == 3 {
                    up = true;
                    break;
                }
                core::hint::spin_loop();
            }
            self.pwrite(P_SERR, 0xffff_ffff)?;
            if !up {
                return Err("ahci device did not come back after COMRESET".into());
            }
        }
        self.start_cmd()
    }

    fn recover_logged(&mut self) {
        if let Err(e) = self.recover() {
            crate::println!("ahci: port {} recovery failed: {}", self.port, e.as_str());
        }
    }

    fn exec(&mut self, ata_cmd: u8, lba: u64, count: u16, data_len: usize, is_write: bool) -> Result<()> {
        let res = self.exec_once(ata_cmd, lba, count, data_len, is_write);
        if res.is_err() {
            // Leave the port working for the next command (and say why this
            // one failed rather than leaving every later command to time out).
            if let Err(e) = self.recover() {
                crate::println!("ahci: port {} recovery failed: {}", self.port, e.as_str());
            }
        }
        res
    }

    fn exec_once(&mut self, ata_cmd: u8, lba: u64, count: u16, data_len: usize, is_write: bool) -> Result<()> {
        self.issue(ata_cmd, lba, count, data_len, is_write)?;
        for _ in 0..50_000_000u32 {
            if self.done()?.is_some() {
                return Ok(());
            }
            core::hint::spin_loop();
        }
        Err("ahci command timed out".into())
    }

    /// Clears the controller-level pending bit for this port (write one to clear), so the next
    /// port event raises the interrupt again.
    fn ack_hba(&self) {
        let _ = self.hba.is().write(self.hba.mmio(), 1 << self.port);
    }

    /// One look at the command issued by [`PortInner::issue`]: `Ok(None)` while it runs.
    fn done(&mut self) -> Result<Option<()>> {
        let ci = self.pread(P_CI)?;
        let is = self.pread(P_IS)?;
        // TFES (30), HBFS (29), HBDS (28), IFS (27): all fatal to the command.
        if is & (0xf << 27) != 0 {
            let _ = self.pwrite(P_IS, is);
            self.ack_hba();
            return Err("ahci task file error".into());
        }
        if ci & 1 == 0 {
            let _ = self.pwrite(P_IS, is);
            self.ack_hba();
            if self.pread(P_TFD)? & P_TFD_ERR != 0 {
                return Err("ahci command error".into());
            }
            return Ok(Some(()));
        }
        Ok(None)
    }

    /// Builds and issues one command in slot 0, without waiting for it.
    fn issue(&mut self, ata_cmd: u8, lba: u64, count: u16, data_len: usize, is_write: bool) -> Result<()> {
        // Wait for port idle (BSY=0, DRQ=0).
        let mut idle = false;
        for _ in 0..5_000_000u32 {
            if self.pread(P_TFD)? & (P_TFD_BSY | P_TFD_DRQ) == 0 {
                idle = true;
                break;
            }
            core::hint::spin_loop();
        }
        if !idle {
            return Err("ahci port busy".into());
        }

        // Clear pending interrupt & error bits.
        self.pwrite(P_IS, 0xffff_ffff)?;
        self.pwrite(P_SERR, 0xffff_ffff)?;

        let ct_phys = self.mem.phys() + CT_OFF as u64;
        let data_phys = self.io_buf.phys();
        let prdtl: u16 = u16::from(data_len > 0);

        let mem = self.mem.as_mut_slice();
        // Zero command header slot 0 and command table.
        mem[CL_OFF..CL_OFF + 32].fill(0);
        mem[CT_OFF..CT_OFF + 256].fill(0);

        // Command header (slot 0): CFL=5 dwords (20-byte H2D FIS), W bit, PRDTL.
        let flags = 5u32 | (if is_write { 1 << 6 } else { 0 }) | (u32::from(prdtl) << 16);
        mem[CL_OFF..CL_OFF + 4].copy_from_slice(&flags.to_le_bytes());
        #[allow(clippy::cast_possible_truncation)]
        mem[CL_OFF + 8..CL_OFF + 12].copy_from_slice(&(ct_phys as u32).to_le_bytes());
        #[allow(clippy::cast_possible_truncation)]
        mem[CL_OFF + 12..CL_OFF + 16].copy_from_slice(&((ct_phys >> 32) as u32).to_le_bytes());

        // H2D Register FIS at CT_OFF.
        let fis = &mut mem[CT_OFF..CT_OFF + 20];
        fis[0] = FIS_TYPE_REG_H2D;
        fis[1] = 0x80; // Command register update
        fis[2] = ata_cmd;
        #[allow(clippy::cast_possible_truncation)]
        {
            fis[4] = lba as u8;
            fis[5] = (lba >> 8) as u8;
            fis[6] = (lba >> 16) as u8;
            fis[7] = if ata_cmd == ATA_CMD_IDENTIFY { 0 } else { 1 << 6 };
            fis[8] = (lba >> 24) as u8;
            fis[9] = (lba >> 32) as u8;
            fis[10] = (lba >> 40) as u8;
            fis[12] = count as u8;
            fis[13] = (count >> 8) as u8;
        }

        // Single PRDT entry at CT_OFF + 0x80 (up to 64 KiB contiguous DmaBuf).
        if data_len > 0 {
            let prdt = &mut mem[CT_OFF + 0x80..CT_OFF + 0x90];
            #[allow(clippy::cast_possible_truncation)]
            prdt[0..4].copy_from_slice(&(data_phys as u32).to_le_bytes());
            #[allow(clippy::cast_possible_truncation)]
            prdt[4..8].copy_from_slice(&((data_phys >> 32) as u32).to_le_bytes());
            #[allow(clippy::cast_possible_truncation)]
            let dbc = (data_len - 1) as u32;
            prdt[12..16].copy_from_slice(&dbc.to_le_bytes());
        }

        self.mem.sync_for_device();
        self.io_buf.sync_for_device();
        fence(Ordering::SeqCst);

        self.pwrite(P_CI, 1)?;
        Ok(())
    }
}

struct AhciDev {
    sectors: u64,
    model: String,
    serial: String,
    inner: SpinLock<Option<PortInner>>,
    /// One gate per controller: its ports share an interrupt, and commands go one at a time.
    gate: &'static iowait::IoGate,
}

/// A command is allowed this long (a drive may be spinning up or retrying).
const CMD_TIMEOUT_NS: u64 = 5_000_000_000;

impl AhciDev {
    fn run_chunk(&self, ata_cmd: u8, lba: u64, data: &mut [u8], is_write: bool) -> Result<()> {
        let mut op = AhciOp {
            dev: self,
            ata_cmd,
            lba,
            data,
            is_write,
        };
        self.gate.run(&mut op, CMD_TIMEOUT_NS)
    }
}

/// One DMA command, run by the controller's gate. Each method takes the port lock for its own
/// short step and never holds it across the wait. An error or timeout resets the port, as the
/// spinning path does, so its buffers are safe to reuse.
struct AhciOp<'a> {
    dev: &'a AhciDev,
    ata_cmd: u8,
    lba: u64,
    data: &'a mut [u8],
    is_write: bool,
}

impl iowait::IoOp for AhciOp<'_> {
    fn start(&mut self) -> Result<()> {
        let mut guard = self.dev.inner.lock();
        let inner = guard.as_mut().ok_or("ahci detached")?;
        if self.is_write {
            inner.io_buf.as_mut_slice()[..self.data.len()].copy_from_slice(self.data);
        }
        #[allow(clippy::cast_possible_truncation)]
        let count = (self.data.len() / 512) as u16;
        let r = inner.issue(self.ata_cmd, self.lba, count, self.data.len(), self.is_write);
        if r.is_err() {
            inner.recover_logged();
        }
        r
    }

    fn poll(&mut self) -> Option<Result<()>> {
        let mut guard = self.dev.inner.lock();
        let Some(inner) = guard.as_mut() else {
            return Some(Err("ahci detached".into()));
        };
        match inner.done() {
            Ok(None) => None,
            Ok(Some(())) => {
                if !self.is_write {
                    inner.io_buf.sync_for_cpu();
                    self.data.copy_from_slice(&inner.io_buf.as_slice()[..self.data.len()]);
                }
                Some(Ok(()))
            }
            Err(e) => {
                inner.recover_logged();
                Some(Err(e))
            }
        }
    }

    fn timed_out(&mut self) {
        if let Some(inner) = self.dev.inner.lock().as_mut() {
            inner.recover_logged();
        }
    }
}

impl SdDevice for AhciDev {
    fn sectors(&self) -> u64 {
        self.sectors
    }

    fn model(&self) -> &str {
        &self.model
    }

    fn serial(&self) -> &str {
        &self.serial
    }

    fn read_blocks(&self, lba: u64, buf: &mut [u8]) -> Result<()> {
        if !buf.len().is_multiple_of(512) {
            return Err("unaligned ahci read".into());
        }
        let mut off = 0usize;
        while off < buf.len() {
            let take = (buf.len() - off).min(MAX_XFER);
            let cur_lba = lba + (off / 512) as u64;
            self.run_chunk(ATA_CMD_READ_DMA_EXT, cur_lba, &mut buf[off..off + take], false)?;
            off += take;
        }
        Ok(())
    }

    fn write_blocks(&self, lba: u64, buf: &[u8]) -> Result<()> {
        if !buf.len().is_multiple_of(512) {
            return Err("unaligned ahci write".into());
        }
        let mut off = 0usize;
        let mut tmp = alloc::vec![0u8; buf.len().min(MAX_XFER)];
        while off < buf.len() {
            let take = (buf.len() - off).min(MAX_XFER);
            tmp[..take].copy_from_slice(&buf[off..off + take]);
            let cur_lba = lba + (off / 512) as u64;
            self.run_chunk(ATA_CMD_WRITE_DMA_EXT, cur_lba, &mut tmp[..take], true)?;
            off += take;
        }
        Ok(())
    }

    fn flush(&self) -> Result<()> {
        self.run_chunk(ATA_CMD_FLUSH_EXT, 0, &mut [], false)
    }
}

struct AhciBinding {
    units: Vec<(String, Arc<AhciDev>)>,
    hba: Option<Arc<HbaRegs<KernelMmio>>>,
    /// Held so the vector is released when the binding goes.
    _irq: Option<PciIrq>,
}

impl DriverBinding for AhciBinding {
    fn stop(&mut self, _cx: &mut StopCx) {
        // No more interrupts: the rest of the shutdown (the flush) polls.
        if let Some(hba) = &self.hba {
            let ghc = hba.ghc().read(hba.mmio()).unwrap_or(GHC_AE);
            let _ = hba.ghc().write(hba.mmio(), ghc & !GHC_IE);
        }
        for (name, dev) in self.units.drain(..) {
            devsd::unregister_unit(&name);
            if let Some(mut inner) = dev.inner.lock().take() {
                // Empty the drive's write cache before the command engine stops
                // and the DMA memory goes away.
                if let Err(e) = inner.exec(ATA_CMD_FLUSH_EXT, 0, 0, 0, false) {
                    crate::println!("ahci: flush at stop failed: {}", e.as_str());
                }
                if inner.stop_cmd().is_err() {
                    // The controller may still be using the command list;
                    // keeping the buffers is safer than freeing them.
                    core::mem::forget(inner);
                }
            }
        }
        self.hba = None;
    }
}

fn parse_identify(id: &[u8]) -> (u64, String, String) {
    let word = |w: usize| u16::from_le_bytes([id[w * 2], id[w * 2 + 1]]);
    let lba48 = u64::from(word(100))
        | (u64::from(word(101)) << 16)
        | (u64::from(word(102)) << 32)
        | (u64::from(word(103)) << 48);
    let sectors = if lba48 > 0 {
        lba48
    } else {
        u64::from(word(60)) | (u64::from(word(61)) << 16)
    };
    let extract_str = |start: usize, end: usize| {
        let mut bytes = Vec::with_capacity((end - start) * 2);
        for w in start..end {
            let v = word(w);
            bytes.push((v >> 8) as u8);
            #[allow(clippy::cast_possible_truncation)]
            bytes.push(v as u8);
        }
        String::from(core::str::from_utf8(&bytes).unwrap_or("").trim())
    };
    let serial = extract_str(10, 20);
    let model = extract_str(27, 47);
    let model = if model.is_empty() { String::from("sata") } else { model };
    (sectors, model, serial)
}

/// MSI handler: only wakes the waiter, which polls the port itself.
fn ahci_irq(slot: usize) {
    iowait::irq(slot);
}

/// The controller's gate, armed if an interrupt now reaches it: MSI or MSI-X, else the legacy `INTx` pin.
fn wire_irq(owner: devtree::DeviceId, pdev: &pci::PciDevice) -> (&'static iowait::IoGate, Option<PciIrq>) {
    let Some((slot, gate)) = iowait::alloc_gate() else {
        return (iowait::private_gate(), None);
    };
    if !crate::port::config::no_msi()
        && let Ok((target, grant)) = irq::alloc_msi(Some(owner), pdev.addr.requester_id(), 0, "ahci", ahci_irq, slot)
        && (pci::enable_msi(pdev.addr, target).is_ok() || pci::enable_msix(pdev, 0, target).is_ok())
    {
        gate.arm();
        return (gate, Some(PciIrq::Msi(grant)));
    }
    if let Ok(g) = irq::alloc_intx(pdev, ahci_irq, slot) {
        gate.set_intx(g.member());
        gate.arm();
        return (gate, Some(PciIrq::Intx(g)));
    }
    (gate, None)
}

/// Brings up one SATA port. `Ok(None)` is a port with no usable ATA disk.
fn probe_port(
    cx: &AttachCx,
    hba: &Arc<HbaRegs<KernelMmio>>,
    port: usize,
    gate: &'static iowait::IoGate,
) -> Result<Option<Arc<AhciDev>>> {
    let mem = DmaBuf::alloc(Some(cx.id), 4096)?;
    let io_buf = DmaBuf::alloc(Some(cx.id), MAX_XFER)?;
    let mut inner = PortInner {
        hba: Arc::clone(hba),
        port,
        mem,
        io_buf,
    };
    inner.stop_cmd()?;
    inner.pwrite(P_IE, 0)?;
    let cl_phys = inner.mem.phys() + CL_OFF as u64;
    let fb_phys = inner.mem.phys() + FB_OFF as u64;
    #[allow(clippy::cast_possible_truncation)]
    {
        inner.pwrite(P_CLB, cl_phys as u32)?;
        inner.pwrite(P_CLBU, (cl_phys >> 32) as u32)?;
        inner.pwrite(P_FB, fb_phys as u32)?;
        inner.pwrite(P_FBU, (fb_phys >> 32) as u32)?;
    }
    inner.pwrite(P_SERR, 0xffff_ffff)?;
    inner.pwrite(P_IS, 0xffff_ffff)?;
    inner.start_cmd()?;

    // A disk that is spinning up, or a port that firmware left uninitialised,
    // shows its signature late: P_SIG stays 0xffff_ffff until FRE triggers the
    // initial D2H Register FIS.
    let mut sig = inner.pread(P_SIG).unwrap_or(0);
    for _ in 0..20_000_000u32 {
        if sig != 0xffff_ffff && sig != 0 {
            break;
        }
        core::hint::spin_loop();
        sig = inner.pread(P_SIG).unwrap_or(0);
    }
    if sig != SATA_SIG_ATA {
        let _ = inner.stop_cmd();
        return Ok(None);
    }

    inner.exec(ATA_CMD_IDENTIFY, 0, 0, 512, false)?;
    inner.io_buf.sync_for_cpu();
    let id = &inner.io_buf.as_slice()[..512];
    if !logical_sector_is_512(id) {
        crate::println!("ahci: port {port}: logical sector size is not 512 bytes; not supported, skipped");
        let _ = inner.stop_cmd();
        return Ok(None);
    }
    let (sectors, model, serial) = parse_identify(id);
    if sectors == 0 {
        let _ = inner.stop_cmd();
        return Ok(None);
    }
    Ok(Some(Arc::new(AhciDev {
        sectors,
        model,
        serial,
        inner: SpinLock::new(Some(inner)),
        gate,
    })))
}

/// IDENTIFY word 106: bit 14 set and bit 15 clear means the word is valid;
/// bit 12 then says the logical sector is longer than 256 words (4Kn).
fn logical_sector_is_512(id: &[u8]) -> bool {
    let w106 = u16::from_le_bytes([id[212], id[213]]);
    !(w106 & 0xc000 == 0x4000 && w106 & (1 << 12) != 0)
}

fn attach(cx: &AttachCx) -> Result<Box<dyn DriverBinding>> {
    let pdev = pci::device(cx.id)?;
    pci::disable_msi(pdev.addr);
    pci::enable_bus_master(pdev.addr, true);

    let abar = pdev
        .bars
        .iter()
        .find(|b| b.index == 5 && !b.is_io && b.base != 0)
        .ok_or("ahci missing BAR5 (ABAR)")?;
    let mmio_size = usize::try_from(abar.size.clamp(0x1100, 0x1_0000)).map_err(|_| "ahci BAR5 size")?;
    let hba = Arc::new(HbaRegs::new(KernelMmio::map(Some(cx.id), abar.base, mmio_size)?));

    // Enable AHCI mode and disable global HBA interrupts (polling mode).
    let ghc = hba.ghc().read(hba.mmio()).map_err(|_| "ahci ghc read")?;
    hba.ghc()
        .write(hba.mmio(), (ghc | GHC_AE) & !GHC_IE)
        .map_err(|_| "ahci ghc write")?;
    let pi = hba.pi().read(hba.mmio()).map_err(|_| "ahci pi read")?;

    // One MSI (or MSI-X) vector for the controller; ports are probed by polling and switch to
    // it once they are up. Without it the waiter spins.
    let (gate, irq_grant) = wire_irq(cx.id, &pdev);

    let mut units = Vec::new();
    let mut ports = Vec::new();
    for port in 0..32usize {
        if pi & (1 << port) == 0 {
            continue;
        }
        let pbase = PORT_BASE + port * PORT_STRIDE;
        let ssts = hba.mmio().read32(pbase + P_SSTS).unwrap_or(0);
        if (ssts & 0x0f) != 3 || ((ssts >> 8) & 0x0f) != 1 {
            continue;
        }

        let dev = match probe_port(cx, &hba, port, gate) {
            Ok(Some(dev)) => dev,
            Ok(None) => continue,
            Err(e) => {
                // One bad port must not take the controller's other disks with it.
                crate::println!("ahci: port {port}: {}", e.as_str());
                continue;
            }
        };
        let sd_name = format!("{}{}", cx.unit_name, units.len());
        let _gate = devsd::register_unit(&sd_name, dev.clone());
        units.push((sd_name, dev));
        ports.push(port);
    }

    if irq_grant.is_some() && !ports.is_empty() {
        for &port in &ports {
            let _ = hba
                .mmio()
                .write32(PORT_BASE + port * PORT_STRIDE + P_IE, P_IE_COMPLETION | P_IE_ERRORS);
        }
        let ghc = hba.ghc().read(hba.mmio()).unwrap_or(GHC_AE);
        let _ = hba.ghc().write(hba.mmio(), ghc | GHC_AE | GHC_IE);
    }

    Ok(Box::new(AhciBinding {
        units,
        hba: Some(hba),
        _irq: irq_grant,
    }))
}

const SPEC: DriverSpec = DriverSpec {
    name: "ahci",
    naming: Naming::SdLetter(b'E'),
    matches: &[MatchEntry::Pci(PciMatch::class(0x01_06_01).with_rank(Rank::Default))],
    user_tier: false,
};

/// Registers the AHCI SATA driver with [`devmgr`].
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

    pub(crate) fn ahci_rw_flush_and_reset() -> TestResult {
        let Some(gate) = devsd::get_unit("sdE0") else {
            return Err(Fail::Skipped("no AHCI SATA drive"));
        };
        let mut orig = vec![0u8; 4096];
        let mut pattern = vec![0u8; 4096];
        for (i, b) in pattern.iter_mut().enumerate() {
            #[allow(clippy::cast_possible_truncation)]
            {
                *b = ((i * 17) ^ 0x5a) as u8;
            }
        }
        let mut readback = vec![0u8; 4096];
        let is_qemu_scratch = {
            let unit = gate.enter().map_err(|_| "sdE0 gate closed")?;
            let off = 32 * 512;
            unit.read_range(0, unit.sectors, off, &mut orig)
                .map_err(|_| "sdE0 read failed")?;
            if unit.is_qemu_virtual() {
                let irqs_before = crate::port::iowait::irq_count();
                let _ = unit.write_ctl("rw");
                unit.write_range(0, unit.sectors, off, &pattern)
                    .map_err(|_| "sdE0 write failed")?;
                unit.dev.flush().map_err(|_| "sdE0 flush failed")?;
                unit.read_range(0, unit.sectors, off, &mut readback)
                    .map_err(|_| "sdE0 readback failed")?;
                if readback != pattern {
                    return Err("sdE0 readback mismatch".into());
                }
                unit.write_range(0, unit.sectors, off, &orig)
                    .map_err(|_| "sdE0 restore failed")?;
                unit.dev.flush().map_err(|_| "sdE0 restore flush failed")?;
                // A level-triggered INTx pin can drop (the polled completion acknowledges it) before
                // a command-sized window sees it, so there the line need only have delivered
                // some interrupt since boot.
                let taken = if crate::port::config::no_msi() {
                    crate::port::irq::intx_count() != 0
                } else {
                    crate::port::iowait::irq_count() != irqs_before
                };
                if !taken {
                    return Err("sdE0: no completion interrupt was taken".into());
                }
                true
            } else {
                // Storage safety rule: NEVER write to physical SATA drives (e.g. RAID data disks).
                if !unit.is_range_writable(0, unit.sectors) {
                    if unit.write_range(0, unit.sectors, off, &pattern).is_ok() {
                        return Err("storage safety violation: foreign physical SATA disk accepted write".into());
                    }
                    if unit.write_ctl("rw").is_ok() {
                        return Err("storage safety violation: foreign physical SATA disk accepted ctl rw".into());
                    }
                }
                false
            }
        };
        if !is_qemu_scratch {
            return Ok(());
        }

        let ahci_id = pci::all_devices()
            .into_iter()
            .find(|d| d.class == 0x01_06_01)
            .map(|d| d.id)
            .ok_or("ahci PCI node not found")?;
        for _ in 0..2 {
            devmgr::reset(ahci_id).map_err(|_| "ahci reset failed")?;
        }
        if gate.enter().is_ok() {
            return Err("old sdE0 gate still open after reset".into());
        }
        drop(gate);

        let gate2 = devsd::get_unit("sdE0").ok_or("sdE0 missing after reset")?;
        let unit2 = gate2.enter().map_err(|_| "sdE0 gate closed after reset")?;
        readback.fill(0);
        unit2
            .read_range(0, unit2.sectors, 32 * 512, &mut readback)
            .map_err(|_| "sdE0 post-reset read failed")?;
        if readback != orig {
            return Err("sdE0 post-reset read mismatch".into());
        }
        Ok(())
    }
}

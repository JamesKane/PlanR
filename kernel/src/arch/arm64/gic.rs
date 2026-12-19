//! GICv3/v4 interrupt controller: the distributor, each CPU's
//! redistributor, and the system-register CPU interface.
//!
//! Interrupts are Group 1 Non-secure, all at one priority, and SPIs are
//! routed to the boot CPU. SGIs are always enabled; PPIs and SPIs are
//! enabled by whoever handles them. Interrupt IDs are the vector numbers the
//! portable code sees: SGIs 0-15, PPIs 16-31, SPIs 32-1019. LPIs (and the
//! ITS) come with `PCIe` MSI.

use alloc::collections::BTreeMap;
use core::arch::asm;
use core::sync::atomic::{AtomicU64, AtomicUsize, Ordering};

use acpi::{Madt, MadtEntry};
use bootinfo::phys_to_virt;

use crate::port::cpu::{self, MAXCPU};
use crate::port::intr;
use crate::port::lock::SpinLock;
use crate::port::mm::{self, MapKind};
use crate::println;

// Distributor registers.
const GICD_CTLR: u64 = 0x0000;
const GICD_TYPER: u64 = 0x0004;
const GICD_IIDR: u64 = 0x0008;
const GICD_IGROUPR: u64 = 0x0080;
const GICD_ISENABLER: u64 = 0x0100;
const GICD_ICENABLER: u64 = 0x0180;
const GICD_ICPENDR: u64 = 0x0280;
const GICD_IPRIORITYR: u64 = 0x0400;
const GICD_ICFGR: u64 = 0x0c00;
const GICD_IROUTER: u64 = 0x6000;
const GICD_PIDR2: u64 = 0xffe8;
const GICD_CTLR_RWP: u32 = 1 << 31;
/// `EnableGrp1NS` (or `EnableGrp1` with one security state) and `ARE_NS`
/// (or `ARE`): the bit positions agree.
const GICD_CTLR_ENABLE: u32 = (1 << 1) | (1 << 4);
const GICD_BYTES: u64 = 0x1_0000;

// Redistributor: an RD frame, then an SGI frame 64 KiB on.
const GICR_TYPER: u64 = 0x0008;
const GICR_WAKER: u64 = 0x0014;
const GICR_TYPER_VLPIS: u64 = 1 << 1;
const GICR_TYPER_LAST: u64 = 1 << 4;
const GICR_WAKER_SLEEP: u32 = 1 << 1;
const GICR_WAKER_ASLEEP: u32 = 1 << 2;
const SGI_FRAME: u64 = 0x1_0000;
const GICR_IGROUPR0: u64 = SGI_FRAME + 0x0080;
const GICR_ISENABLER0: u64 = SGI_FRAME + 0x0100;
const GICR_ICENABLER0: u64 = SGI_FRAME + 0x0180;
const GICR_ICPENDR0: u64 = SGI_FRAME + 0x0280;
const GICR_IPRIORITYR: u64 = SGI_FRAME + 0x0400;
const GICR_ICFGR1: u64 = SGI_FRAME + 0x0c04;

/// The one priority every interrupt gets: mid-range, so `ICC_PMR_EL1` at
/// 0xff admits it and there is room above for an NMI-like class later.
const PRIORITY: u8 = 0xa0;
const SPURIOUS: u32 = 1020;

static GICD: AtomicU64 = AtomicU64::new(0);
/// Each CPU's redistributor (RD frame) virtual and physical addresses, by CPU index.
static GICR: [AtomicU64; MAXCPU] = [const { AtomicU64::new(0) }; MAXCPU];
static GICR_PHYS: [AtomicU64; MAXCPU] = [const { AtomicU64::new(0) }; MAXCPU];

/// The mapped redistributor regions, as (physical base, virtual base, length).
const MAX_REGIONS: usize = 16;
static REGIONS: [(AtomicU64, AtomicU64, AtomicU64); MAX_REGIONS] =
    [const { (AtomicU64::new(0), AtomicU64::new(0), AtomicU64::new(0)) }; MAX_REGIONS];
static NREGIONS: AtomicUsize = AtomicUsize::new(0);

fn rd32(addr: u64) -> u32 {
    // SAFETY: callers pass addresses inside the mapped GIC frames.
    unsafe { (addr as *const u32).read_volatile() }
}

fn wr32(addr: u64, v: u32) {
    // SAFETY: as in `rd32`.
    unsafe { (addr as *mut u32).write_volatile(v) }
}

fn rd64(addr: u64) -> u64 {
    // SAFETY: as in `rd32`.
    unsafe { (addr as *const u64).read_volatile() }
}

fn wr64(addr: u64, v: u64) {
    // SAFETY: as in `rd32`.
    unsafe { (addr as *mut u64).write_volatile(v) }
}

fn gicd() -> u64 {
    GICD.load(Ordering::Relaxed)
}

fn gicr() -> u64 {
    GICR[cpu::current().index()].load(Ordering::Relaxed)
}

fn wait_rwp() {
    for _ in 0..1_000_000 {
        if rd32(gicd() + GICD_CTLR) & GICD_CTLR_RWP == 0 {
            return;
        }
        core::hint::spin_loop();
    }
}

pub(crate) fn mpidr() -> u64 {
    let v: u64;
    // SAFETY: reads an ID register.
    unsafe { asm!("mrs {}, mpidr_el1", out(reg) v, options(nomem, nostack)) };
    v
}

/// Affinity as `GICR_TYPER[63:32]` packs it: Aff3.Aff2.Aff1.Aff0.
fn packed_affinity(mpidr: u64) -> u32 {
    ((mpidr >> 8) & 0xff00_0000) as u32 | (mpidr & 0x00ff_ffff) as u32
}

/// Finds the redistributor for affinity `aff` in a mapped region, returning
/// `(va, phys)`.
fn find_redistributor(phys: u64, va: u64, len: u64, aff: u32) -> Option<(u64, u64)> {
    let mut off = 0;
    while off + 2 * SGI_FRAME <= len {
        let typer = rd64(va + off + GICR_TYPER);
        if (typer >> 32) as u32 == aff {
            return Some((va + off, phys + off));
        }
        if typer & GICR_TYPER_LAST != 0 {
            break;
        }
        // GICv4 adds two frames for virtual LPIs.
        off += if typer & GICR_TYPER_VLPIS != 0 { 4 } else { 2 } * SGI_FRAME;
    }
    None
}

/// GIC-600/700 `GICR_PWRR` (implementation defined): bit 0 asks for the
/// redistributor to be powered down, bit 1 reports that it is.
const GICR_PWRR: u64 = 0x0024;

/// Prints what each redistributor frame's `GICR_TYPER` and `GICR_PWRR` read
/// as, every 128 KiB (a v3 frame; v4 frames are twice that), for
/// diagnosing a CPU whose redistributor the walk did not find.
fn dump_redistributors(aff: u32) {
    crate::println!("gic: no redistributor with affinity {aff:#x}; TYPER/PWRR every 128 KiB:");
    for (_, va, len) in &REGIONS[..NREGIONS.load(Ordering::Acquire)] {
        let (va, len) = (va.load(Ordering::Relaxed), len.load(Ordering::Relaxed));
        let mut off = 0;
        while off + 2 * SGI_FRAME <= len {
            crate::print!(
                " {:#x}:{:x}/{:x}",
                off,
                rd64(va + off + GICR_TYPER),
                rd32(va + off + GICR_PWRR)
            );
            off += 2 * SGI_FRAME;
        }
        crate::println!();
    }
}

/// Maps the redistributor regions: the MADT's GICR entries, or failing
/// those, each GICC's own redistributor.
fn map_redistributors(madt: &Madt<'_>) -> Result<(), &'static str> {
    let regions = madt.entries().filter_map(|e| match e {
        MadtEntry::Gicr { base, length } => Some((base, u64::from(length))),
        _ => None,
    });
    let per_cpu = madt.entries().filter_map(|e| match e {
        MadtEntry::Gicc { gicr_base, enabled, .. } if gicr_base != 0 && enabled => Some((gicr_base, 2 * SGI_FRAME)),
        _ => None,
    });
    let mut n = 0;
    for (base, len) in regions {
        add_region(n, base, len)?;
        n += 1;
    }
    if n == 0 {
        for (base, len) in per_cpu {
            add_region(n, base, len)?;
            n += 1;
        }
    }
    NREGIONS.store(n, Ordering::Release);
    Ok(())
}

fn add_region(n: usize, base: u64, len: u64) -> Result<(), &'static str> {
    let slot = REGIONS.get(n).ok_or("too many redistributor regions")?;
    let va = mm::map_phys(base, len, MapKind::Device).ok_or("cannot map a redistributor")?;
    slot.0.store(base, Ordering::Relaxed);
    slot.1.store(va, Ordering::Relaxed);
    slot.2.store(len, Ordering::Relaxed);
    Ok(())
}

/// Finds and records the calling CPU's redistributor.
fn attach_redistributor() -> Result<(), &'static str> {
    let aff = packed_affinity(mpidr());
    let (rd_va, rd_phys) = REGIONS[..NREGIONS.load(Ordering::Acquire)]
        .iter()
        .find_map(|(phys, va, len)| {
            find_redistributor(
                phys.load(Ordering::Relaxed),
                va.load(Ordering::Relaxed),
                len.load(Ordering::Relaxed),
                aff,
            )
        })
        .ok_or_else(|| {
            dump_redistributors(aff);
            "no redistributor for this CPU"
        })?;
    let idx = cpu::current().index();
    GICR[idx].store(rd_va, Ordering::Relaxed);
    GICR_PHYS[idx].store(rd_phys, Ordering::Relaxed);
    Ok(())
}

fn midr() -> u64 {
    let v: u64;
    // SAFETY: reads an ID register.
    unsafe { asm!("mrs {}, midr_el1", out(reg) v, options(nomem, nostack)) };
    v
}

/// Brings up the distributor, the boot CPU's redistributor and its CPU
/// interface, with every interrupt disabled.
pub(crate) fn init(madt: &Madt<'_>, iort: Option<acpi::Iort<'static>>) -> Result<(), &'static str> {
    let (dist, version) = madt
        .entries()
        .find_map(|e| match e {
            MadtEntry::Gicd { base, version, .. } => Some((base, version)),
            _ => None,
        })
        .ok_or("no GIC distributor in MADT")?;
    let va = mm::map_phys(dist, GICD_BYTES, MapKind::Device).ok_or("cannot map the GIC distributor")?;
    GICD.store(va, Ordering::Relaxed);
    let arch_rev = (rd32(va + GICD_PIDR2) >> 4) & 0xf;
    let version = if version == 0 { arch_rev as u8 } else { version };
    if version < 3 {
        return Err("GICv2 is not supported (ADR 0003 requires GICv3)");
    }
    map_redistributors(madt)?;
    let me = mpidr();
    init_distributor(me);
    init_cpu()?;
    let lines = 32 * ((rd32(va + GICD_TYPER) & 0x1f) + 1);
    let iidr = rd32(va + GICD_IIDR);
    println!(
        "gic: v{version} distributor at {dist:#x} (IIDR {iidr:#010x}), {} SPIs; cpu affinity {:#x} (MIDR {:#010x})",
        lines - 32,
        packed_affinity(me),
        midr() & 0xffff_ffff
    );
    init_its(madt, iort);
    Ok(())
}

/// Brings up the calling CPU's redistributor and CPU interface.
pub(crate) fn init_cpu() -> Result<(), &'static str> {
    attach_redistributor()?;
    init_redistributor()?;
    init_cpu_interface()
}

fn init_distributor(me: u64) {
    let d = gicd();
    wr32(d + GICD_CTLR, 0);
    wait_rwp();
    let lines = 32 * ((rd32(d + GICD_TYPER) & 0x1f) + 1);
    let lines = lines.min(1020);
    // SPIs: Group 1, disabled, not pending, level, one priority, to us.
    for i in (32..lines).step_by(32) {
        let o = u64::from(i / 32) * 4;
        wr32(d + GICD_IGROUPR + o, u32::MAX);
        wr32(d + GICD_ICENABLER + o, u32::MAX);
        wr32(d + GICD_ICPENDR + o, u32::MAX);
    }
    for i in (32..lines).step_by(16) {
        wr32(d + GICD_ICFGR + u64::from(i / 16) * 4, 0);
    }
    for i in (32..lines).step_by(4) {
        wr32(d + GICD_IPRIORITYR + u64::from(i), u32::from_ne_bytes([PRIORITY; 4]));
    }
    for i in 32..lines {
        wr64(d + GICD_IROUTER + u64::from(i) * 8, me & 0xff_00ff_ffff);
    }
    wait_rwp();
    wr32(d + GICD_CTLR, GICD_CTLR_ENABLE);
    wait_rwp();
}

fn init_redistributor() -> Result<(), &'static str> {
    let r = gicr();
    wr32(r + GICR_WAKER, rd32(r + GICR_WAKER) & !GICR_WAKER_SLEEP);
    let mut awake = false;
    for _ in 0..1_000_000 {
        if rd32(r + GICR_WAKER) & GICR_WAKER_ASLEEP == 0 {
            awake = true;
            break;
        }
        core::hint::spin_loop();
    }
    if !awake {
        return Err("redistributor did not wake");
    }
    // SGIs and PPIs: Group 1, disabled, not pending, one priority.
    wr32(r + GICR_IGROUPR0, u32::MAX);
    wr32(r + GICR_ICENABLER0, u32::MAX);
    wr32(r + GICR_ICPENDR0, u32::MAX);
    for i in (0..32).step_by(4) {
        wr32(r + GICR_IPRIORITYR + i, u32::from_ne_bytes([PRIORITY; 4]));
    }
    // SGIs are the kernel's own inter-processor interrupts: always on. One
    // arriving without a handler is a kernel bug and is reported as such.
    wr32(r + GICR_ISENABLER0, 0xffff);
    Ok(())
}

fn init_cpu_interface() -> Result<(), &'static str> {
    let sre: u64;
    // SAFETY: enables the system-register interface (SRE); with firmware
    // at EL2 this needs ICC_SRE_EL2.Enable, which 9boot sets.
    unsafe {
        asm!(
            "mrs {t}, icc_sre_el1",
            "orr {t}, {t}, #1",
            "msr icc_sre_el1, {t}",
            "isb",
            "mrs {t}, icc_sre_el1",
            t = out(reg) sre,
            options(nostack),
        );
    }
    if sre & 1 == 0 {
        return Err("GIC system-register interface disabled by a higher EL");
    }
    // SAFETY: priority mask admits everything, no preemption grouping,
    // EOI both drops priority and deactivates, Group 1 enabled.
    unsafe {
        asm!(
            "msr icc_pmr_el1, {pmr}",
            "msr icc_bpr1_el1, xzr",
            "msr icc_ctlr_el1, xzr",
            "msr icc_igrpen1_el1, {one}",
            "isb",
            pmr = in(reg) 0xffu64,
            one = in(reg) 1u64,
            options(nostack),
        );
    }
    Ok(())
}

/// Enables SGI or PPI `id` on this CPU; `edge` selects edge triggering
/// (PPIs only; SGIs are always edge).
pub(crate) fn enable_local(id: u32, edge: bool) {
    let r = gicr();
    if (16..32).contains(&id) {
        let shift = 2 * (id - 16) + 1;
        let cfg = rd32(r + GICR_ICFGR1);
        wr32(r + GICR_ICFGR1, (cfg & !(1 << shift)) | (u32::from(edge) << shift));
    }
    wr32(r + GICR_ISENABLER0, 1 << id);
}

/// Whether `id` is an SPI this distributor has.
pub(crate) fn is_spi(id: u32) -> bool {
    let lines = 32 * ((rd32(gicd() + GICD_TYPER) & 0x1f) + 1);
    (32..lines.min(1020)).contains(&id)
}

/// Enables SPI `id`, left as `init_distributor` set it: Group 1, level,
/// routed to the boot CPU.
pub(crate) fn enable_spi(id: u32) {
    wr32(gicd() + GICD_ISENABLER + u64::from(id / 32) * 4, 1 << (id % 32));
}

/// Configures trigger mode and enables SPI `id`.
pub(crate) fn enable_spi_mode(id: u32, level: bool) {
    let reg = gicd() + GICD_ICFGR + u64::from(id / 16) * 4;
    let shift = (id % 16) * 2 + 1;
    let cur = rd32(reg);
    let next = if level { cur & !(1 << shift) } else { cur | (1 << shift) };
    wr32(reg, next);
    enable_spi(id);
}

/// Disables SPI `id`.
pub(crate) fn disable_spi(id: u32) {
    wr32(gicd() + GICD_ICENABLER + u64::from(id / 32) * 4, 1 << (id % 32));
}

// --- GICv3 ITS (Interrupt Translation Service) for PCIe MSI/MSI-X ---

const GITS_CTLR: u64 = 0x0000;
const GITS_IIDR: u64 = 0x0004;
const GITS_TYPER: u64 = 0x0008;
const GITS_CBASER: u64 = 0x0080;
const GITS_CWRITER: u64 = 0x0088;
const GITS_CREADR: u64 = 0x0090;
const GITS_BASER: u64 = 0x0100;
const GITS_TRANSLATER_OFF: u64 = 0x1_0040;
const GITS_BYTES: u64 = 0x2_0000;
const GITS_CTLR_QUIESCENT: u32 = 1 << 31;

const GICR_CTLR: u64 = 0x0000;
const GICR_PROPBASER: u64 = 0x0070;
const GICR_PENDBASER: u64 = 0x0078;

const ITS_CMD_SIZE: usize = 32;
const ITS_QUEUE_PAGES: usize = 16; // 64 KiB command queue (order 4)
const ITS_QUEUE_BYTES: usize = ITS_QUEUE_PAGES * 4096;
const ITS_DMA_LIMIT: u64 = 1u64 << 32;

struct ItsState {
    phys: u64,
    va: u64,
    cmd_va: u64,
    cmd_write: usize,
    rd_target: u64,
    /// One bit per LPI in `intr::LPI_BASE..+LPI_COUNT` that has an ITS mapping.
    lpi_used: [u64; intr::LPI_COUNT / 64],
    device_limit: u32,
    itt_entry_size: usize,
    iort: Option<acpi::Iort<'static>>,
    itts: BTreeMap<u32, u64>,
}

/// Allocates `2^order` zeroed frames for GIC/ITS tables, preferring `<4 GiB`
/// physical addresses so untranslated DMA works on platforms with high RAM
/// banks (e.g. CIX Sky1).
fn alloc_its_frames(order: usize) -> Option<u64> {
    mm::alloc_frames_below(order, ITS_DMA_LIMIT).or_else(|| mm::alloc_frames(order))
}

static ITS: SpinLock<Option<ItsState>> = SpinLock::new(None);

fn dsb_sy() {
    // SAFETY: data synchronization barrier.
    unsafe { asm!("dsb sy", options(nostack)) };
}

fn clean_dcache(va: u64, len: usize) {
    let mut addr = va & !63;
    let end = va.saturating_add(len as u64);
    while addr < end {
        // SAFETY: cleans and invalidates one cache line by VA to PoC.
        unsafe { asm!("dc civac, {}", in(reg) addr, options(nostack)) };
        addr += 64;
    }
    dsb_sy();
}

impl ItsState {
    fn submit(&mut self, words: [u64; 4]) {
        let slot = (self.cmd_va + self.cmd_write as u64) as *mut u64;
        for (i, &w) in words.iter().enumerate() {
            // SAFETY: `cmd_va` is our 64 KiB aligned ITS command queue.
            unsafe { slot.add(i).write_volatile(w) };
        }
        clean_dcache(self.cmd_va + self.cmd_write as u64, ITS_CMD_SIZE);
        self.cmd_write = (self.cmd_write + ITS_CMD_SIZE) % ITS_QUEUE_BYTES;
        wr64(self.va + GITS_CWRITER, self.cmd_write as u64);
        dsb_sy();
        for _ in 0..1_000_000 {
            #[allow(clippy::cast_possible_truncation)]
            if (rd64(self.va + GITS_CREADR) as usize & (ITS_QUEUE_BYTES - 1)) == self.cmd_write {
                return;
            }
            core::hint::spin_loop();
        }
    }

    fn cmd_sync(&mut self) {
        self.submit([0x05, 0, self.rd_target, 0]);
    }

    fn cmd_mapc(&mut self, icid: u16) {
        let valid = 1u64 << 63;
        self.submit([0x09, 0, valid | self.rd_target | u64::from(icid), 0]);
    }

    fn cmd_invall(&mut self, icid: u16) {
        self.submit([0x0d, 0, u64::from(icid), 0]);
    }

    fn cmd_mapd(&mut self, dev_id: u32, itt_phys: u64, size_bits: u8) {
        let valid = 1u64 << 63;
        self.submit([
            0x08 | (u64::from(dev_id) << 32),
            u64::from(size_bits),
            valid | (itt_phys & !0xff),
            0,
        ]);
    }

    fn cmd_mapti(&mut self, dev_id: u32, event_id: u32, lpi: u32, icid: u16) {
        self.submit([
            0x0a | (u64::from(dev_id) << 32),
            u64::from(event_id) | (u64::from(lpi) << 32),
            u64::from(icid),
            0,
        ]);
    }

    fn cmd_inv(&mut self, dev_id: u32, event_id: u32) {
        self.submit([0x0c | (u64::from(dev_id) << 32), u64::from(event_id), 0, 0]);
    }
}

/// Programs one `GITS_BASER<n>` with a flat table of at least `bytes`, trying
/// 4 KiB, 16 KiB, and 64 KiB page sizes until the hardware accepts one.
fn setup_its_baser(va: u64, idx: u64, baser: u64, bytes: usize) -> bool {
    let reg = va + GITS_BASER + idx * 8;
    let ty_bits = baser & (0b111u64 << 56);
    for (ps_code, page_bytes) in [(0u64, 4096usize), (1u64, 16 * 1024), (2u64, 64 * 1024)] {
        let pages = bytes.div_ceil(page_bytes).clamp(1, 256);
        if pages * page_bytes < bytes && ps_code < 2 {
            continue;
        }
        let alloc_bytes = (pages * page_bytes).max(page_bytes);
        let order = alloc_bytes.div_ceil(4096).next_power_of_two().trailing_zeros() as usize;
        let Some(tbl_phys) = alloc_its_frames(order) else {
            return false;
        };
        if !tbl_phys.is_multiple_of(page_bytes as u64) {
            continue;
        }
        clean_dcache(phys_to_virt(tbl_phys), 4096 << order);
        // Valid(63) | RaWaWb(61:59=7) | Type(58:56) | Phys(47:12) | InnerShareable(11:10=1) | PageSize(9:8) | Pages-1
        let val = (1u64 << 63)
            | (7u64 << 59)
            | ty_bits
            | (tbl_phys & 0x0000_ffff_ffff_f000)
            | (1u64 << 10)
            | (ps_code << 8)
            | ((pages as u64) - 1);
        wr64(reg, val);
        let got = rd64(reg);
        if ((got >> 8) & 0x3) == ps_code && (got & (1u64 << 63)) != 0 {
            return true;
        }
    }
    false
}

fn init_its(madt: &Madt<'_>, iort: Option<acpi::Iort<'static>>) {
    let Some(its_phys) = madt.entries().find_map(|e| match e {
        MadtEntry::GicIts { base, .. } => Some(base),
        _ => None,
    }) else {
        return;
    };
    let Some(va) = mm::map_phys(its_phys, GITS_BYTES, MapKind::Device) else {
        return;
    };

    // Disable ITS and wait for Quiescent before programming base registers.
    wr32(va + GITS_CTLR, 0);
    for _ in 0..1_000_000 {
        if rd32(va + GITS_CTLR) & GITS_CTLR_QUIESCENT != 0 {
            break;
        }
        core::hint::spin_loop();
    }
    let typer = rd64(va + GITS_TYPER);
    let pta = (typer & (1 << 19)) != 0;
    let itt_entry_size = ((typer >> 4) & 0xf) as usize + 1;
    let dev_bits = ((typer >> 13) & 0x1f) as u32 + 1;
    // Cover up to full 16-bit PCIe requester IDs (65,536 devices, e.g. Sky1
    // buses 48..255 with RIDs 0x3000..0xffff).
    let mut device_limit = 1u32 << dev_bits.min(16);

    // 1. Set up LPI property & pending tables on boot CPU's redistributor.
    let Some(prop_phys) = alloc_its_frames(2) else {
        return;
    }; // 16 KiB
    let Some(pend_phys) = alloc_its_frames(4) else {
        return;
    }; // 64 KiB
    let prop_va = phys_to_virt(prop_phys);
    // Enable all LPIs at PRIORITY (bit 0 = enable, bits 7:2 = priority).
    // SAFETY: `prop_va` is our 16 KiB frame allocation.
    unsafe { core::ptr::write_bytes(prop_va as *mut u8, (PRIORITY & !3) | 1, 16 * 1024) };
    clean_dcache(prop_va, 16 * 1024);
    clean_dcache(phys_to_virt(pend_phys), 64 * 1024);

    let r = gicr();
    let cache_attr: u64 = (1 << 10) | (7 << 7); // InnerShareable | RaWaWb
    wr64(
        r + GICR_PROPBASER,
        (prop_phys & 0x000f_ffff_ffff_f000) | cache_attr | 0x0d,
    );
    wr64(
        r + GICR_PENDBASER,
        (pend_phys & 0x000f_ffff_ffff_0000) | cache_attr | (1 << 62),
    );
    wr32(r + GICR_CTLR, rd32(r + GICR_CTLR) | 1); // EnableLPIs
    dsb_sy();

    // Compute redistributor target for MAPC/SYNC: when PTA=1, use the boot
    // CPU's own matched redistributor physical address (NOT offset 0 of the
    // GICR region, since e.g. CIX Sky1 boots on MPIDR 0xA00).
    let rd_target = if pta {
        GICR_PHYS[0].load(Ordering::Relaxed) & 0x000f_ffff_ffff_0000
    } else {
        let proc_num = (rd64(r + GICR_TYPER) >> 8) & 0xffff;
        proc_num << 16
    };

    // 2. Allocate flat Device and Collection tables in GITS_BASER[0..8].
    for i in 0..8u64 {
        let reg = va + GITS_BASER + i * 8;
        let baser = rd64(reg);
        let ty = (baser >> 56) & 0x7;
        let entry_size = (((baser >> 48) & 0x1f) as usize) + 1;
        let bytes = match ty {
            1 => {
                let most = (256 * 65536) / entry_size.max(1);
                device_limit = device_limit.min(u32::try_from(most).unwrap_or(u32::MAX));
                (device_limit as usize).saturating_mul(entry_size)
            }
            4 => MAXCPU.saturating_mul(entry_size).max(4096),
            _ => continue,
        };
        if !setup_its_baser(va, i, baser, bytes) {
            println!("gic: ITS BASER[{i}] setup failed ({bytes} bytes); ITS disabled");
            return;
        }
    }

    // 3. Allocate 64 KiB command queue in GITS_CBASER.
    let Some(cmd_phys) = alloc_its_frames(4) else {
        return;
    };
    let cmd_va = phys_to_virt(cmd_phys);
    clean_dcache(cmd_va, ITS_QUEUE_BYTES);
    let cbaser = (1u64 << 63) | (7u64 << 59) | (1u64 << 10) | (cmd_phys & 0x0000_ffff_ffff_f000) | 0x0f;
    wr64(va + GITS_CBASER, cbaser);
    wr64(va + GITS_CWRITER, 0);
    wr32(va + GITS_CTLR, 1);
    dsb_sy();

    let has_iort = iort.is_some();
    let iidr = rd32(va + GITS_IIDR);
    let mut state = ItsState {
        phys: its_phys,
        va,
        cmd_va,
        cmd_write: 0,
        rd_target,
        lpi_used: [0; intr::LPI_COUNT / 64],
        device_limit,
        itt_entry_size,
        iort,
        itts: BTreeMap::new(),
    };
    state.cmd_mapc(0);
    state.cmd_invall(0);
    state.cmd_sync();
    *ITS.lock() = Some(state);
    println!(
        "gic: ITS at {its_phys:#x} (IIDR {iidr:#010x}), {dev_bits}-bit devices (limit {device_limit}), LPIs 8192..8448{}",
        if has_iort { ", IORT" } else { "" }
    );
}

/// Allocates one LPI via the `GICv3` ITS for requester `dev_id` (packed as
/// `(segment << 16) | rid`) and `event_id`.
pub(crate) fn its_alloc_msi(dev_id: u32, event_id: u32) -> crate::port::error::Result<crate::port::irq::MsiTarget> {
    let mut guard = ITS.lock();
    let Some(its) = guard.as_mut() else {
        return Err("no GICv3 ITS available".into());
    };
    let its_dev_id = its_device_id(its, dev_id)?;

    // The first LPI that no mapping holds and no handler owns. LPIs come
    // back when a grant is dropped (`its_free_msi`), so the 256 are a limit
    // on how many are live at once, not on how many were ever handed out.
    let Some(idx) = (0..intr::LPI_COUNT)
        .find(|&i| its.lpi_used[i / 64] & (1 << (i % 64)) == 0 && intr::is_free(intr::LPI_BASE + i))
    else {
        return Err("no free LPI vectors".into());
    };
    let lpi = u32::try_from(intr::LPI_BASE + idx).map_err(|_| "LPI out of range")?;

    if !its.itts.contains_key(&its_dev_id) {
        let itt_bytes = (256usize * its.itt_entry_size).max(4096);
        let order = itt_bytes.div_ceil(4096).next_power_of_two().trailing_zeros() as usize;
        let itt_phys = alloc_its_frames(order).ok_or("out of memory for ITT")?;
        clean_dcache(phys_to_virt(itt_phys), 4096 << order);
        its.cmd_mapd(its_dev_id, itt_phys, 7); // up to 256 events per device
        its.itts.insert(its_dev_id, itt_phys);
    }
    its.cmd_mapti(its_dev_id, event_id, lpi, 0);
    its.cmd_inv(its_dev_id, event_id);
    its.cmd_sync();
    its.lpi_used[idx / 64] |= 1 << (idx % 64);

    Ok(crate::port::irq::MsiTarget {
        addr: its.phys + GITS_TRANSLATER_OFF,
        data: event_id,
        vector: lpi as usize,
    })
}

/// The ITS `DeviceID` for requester `dev_id` (`(segment << 16) | rid`): the
/// IORT's mapping when there is one, else the RID itself.
fn its_device_id(its: &ItsState, dev_id: u32) -> crate::port::error::Result<u32> {
    let segment = dev_id >> 16;
    let rid = dev_id & 0xffff;
    let its_dev_id = if let Some(ref iort) = its.iort
        && let Some(rc) = iort.root_complex(segment)
        && let Some((_, mapped)) = iort.its_device_id(&rc, rid)
    {
        mapped
    } else {
        rid
    };
    if its_dev_id >= its.device_limit {
        return Err("ITS device ID exceeds device table limit".into());
    }
    Ok(its_dev_id)
}

/// Releases the LPI behind `(dev_id, event_id)`: DISCARD removes the
/// mapping, so a device that keeps signalling reaches nothing, and the LPI
/// can be handed out again.
pub(crate) fn its_free_msi(dev_id: u32, event_id: u32, vector: usize) {
    let mut guard = ITS.lock();
    let Some(its) = guard.as_mut() else {
        return;
    };
    let Ok(its_dev_id) = its_device_id(its, dev_id) else {
        return;
    };
    its.submit([0x0f | (u64::from(its_dev_id) << 32), u64::from(event_id), 0, 0]);
    its.cmd_sync();
    if let Some(idx) = vector.checked_sub(intr::LPI_BASE).filter(|&i| i < intr::LPI_COUNT) {
        its.lpi_used[idx / 64] &= !(1 << (idx % 64));
    }
}

/// Sends SGI `id` to this CPU.
pub(crate) fn self_sgi(id: u32) {
    send_sgi(id, mpidr());
}

/// Sends SGI `id` to the CPU with affinity `m` (an MPIDR value).
pub(crate) fn send_sgi(id: u32, m: u64) {
    let aff0 = m & 0xff;
    let target = 1u64 << (aff0 % 16);
    let rs = aff0 / 16;
    let v = target
        | ((m >> 8) & 0xff) << 16
        | u64::from(id & 0xf) << 24
        | ((m >> 16) & 0xff) << 32
        | rs << 44
        | ((m >> 32) & 0xff) << 48;
    // SAFETY: generates an SGI; isb makes it visible before we continue.
    unsafe { asm!("msr icc_sgi1r_el1, {}", "isb", in(reg) v, options(nostack)) };
}

/// Handles one IRQ: acknowledge, dispatch, end. False if nothing was
/// registered for it.
pub(crate) fn irq() -> bool {
    let iar: u64;
    // SAFETY: acknowledging marks the interrupt active; we end it below.
    unsafe { asm!("mrs {}, icc_iar1_el1", out(reg) iar, options(nostack)) };
    let id = (iar & 0xff_ffff) as u32;
    if (SPURIOUS..1024).contains(&id) {
        return true;
    }
    let handled = intr::dispatch(id as usize);
    // SAFETY: ends the interrupt acknowledged above.
    unsafe { asm!("msr icc_eoir1_el1, {}", "isb", in(reg) iar, options(nostack)) };
    handled
}

//! ACPI glue: physical memory access for `lib/acpi`, and the boot report.

use alloc::collections::BTreeMap;
use alloc::format;
use alloc::string::String;
use alloc::vec::Vec;
use core::fmt::Write as _;

use acpi::aml::{AmlContext, AmlError, AmlHost, CrsResource, InitOptions, OpRegionSpace, PciLoc};
use acpi::{Acpi, CacheKind, Error, Gas, Iort, IortKind, PhysMem, Pptt, PpttNode, Signature, SpcrIrq};
use bootinfo::phys_to_virt;
use devtree::{BusIdent, Resource};

use crate::port::lock::SpinLock;
use crate::port::mm::{self, MapKind};
use crate::port::pci::{self, PciAddr};
use crate::port::{clock, console, devmgr};
use crate::println;

/// Physical memory as the kernel sees it: the direct map for RAM, and
/// on-demand read-only mappings for anything else (some firmware keeps
/// ACPI tables in reserved ranges).
#[derive(Debug)]
pub(crate) struct KernelMem;

impl PhysMem for KernelMem {
    fn read(&self, phys: u64, len: usize) -> Option<&[u8]> {
        let n = len as u64;
        let va = if mm::in_direct_map(phys, n) {
            phys_to_virt(phys)
        } else {
            // Leaks the mapping; table reads during bring-up are few.
            mm::map_phys(phys, n, MapKind::NormalReadOnly)?
        };
        // SAFETY: `va` maps `len` readable bytes for the kernel's lifetime.
        Some(unsafe { core::slice::from_raw_parts(va as *const u8, len) })
    }
}

static MEM: KernelMem = KernelMem;

/// Why ACPI is unavailable.
#[derive(Debug, Clone, Copy)]
pub(crate) enum Unavailable {
    NoRsdp,
    Bad(Error),
}

impl core::fmt::Display for Unavailable {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        match self {
            Unavailable::NoRsdp => f.write_str("no RSDP from the loader (ACPI is required, ADR 0003)"),
            Unavailable::Bad(e) => write!(f, "{e}"),
        }
    }
}

/// The system's ACPI tables.
#[derive(Debug)]
pub(crate) struct System {
    pub(crate) tables: Acpi<'static, KernelMem>,
    rsdp: u64,
}

/// Cached S5 power-off info extracted from FADT + AML `\_S5`.
#[allow(dead_code)]
#[derive(Debug, Clone, Copy)]
pub(crate) struct S5Info {
    pub(crate) pm1a: Option<Gas>,
    pub(crate) pm1b: Option<Gas>,
    pub(crate) slp_typa: u8,
    pub(crate) slp_typb: u8,
}

static S5_INFO: SpinLock<Option<S5Info>> = SpinLock::new(None);
static RESET_INFO: SpinLock<Option<(Gas, u8)>> = SpinLock::new(None);
static TOPOLOGY: SpinLock<String> = SpinLock::new(String::new());
static AML_DEVICES: SpinLock<usize> = SpinLock::new(0);

/// Returns a human-readable CPU topology summary derived from ACPI `PPTT` (if
/// present), exposed via `#P/topology`.
pub(crate) fn topology() -> String {
    TOPOLOGY.lock().clone()
}

/// Normalizes an ACPI namespace path so `\_SB_.COM2` matches `\_SB.COM2`.
fn norm_acpi_path(path: &str) -> String {
    let trimmed = path.trim_start_matches('\\');
    let mut out = String::with_capacity(trimmed.len());
    for (i, seg) in trimmed.split('.').enumerate() {
        if i > 0 {
            out.push('.');
        }
        out.push_str(seg.trim_end_matches('_'));
    }
    out
}

/// Attempts to resolve a `DBG2` console UART's interrupt GSI from an AML
/// device's `_CRS` by matching either normalized ACPI path or MMIO base.
fn try_resolve_dbg2_irq(dev: &acpi::aml::AcpiDevice, want_ns: &str, want_base: u64) {
    let ns_match = !want_ns.is_empty() && norm_acpi_path(&dev.path) == want_ns;
    let mmio_match = want_base != 0
        && dev
            .crs
            .iter()
            .any(|r| matches!(r, CrsResource::Mmio { base, .. } if *base == want_base));
    if (ns_match || mmio_match)
        && let Some(gsi) = dev.crs.iter().find_map(|r| match r {
            CrsResource::Irq { gsi, .. } => Some(*gsi),
            _ => None,
        })
    {
        console::set_input_irq(SpcrIrq::Gsi(gsi));
        println!("console: resolved DBG2 {} IRQ -> GSI {gsi}", dev.path);
    }
}

/// Returns cached ACPI S5 power-off parameters if discovered from FADT + AML.
#[allow(dead_code)]
pub(crate) fn s5_info() -> Option<S5Info> {
    *S5_INFO.lock()
}

/// Returns the cached FADT reset register and value, if firmware provides one.
#[allow(dead_code)]
pub(crate) fn reset_info() -> Option<(Gas, u8)> {
    *RESET_INFO.lock()
}

/// What AML's operation regions and timing reach on this machine:
/// physical memory outside RAM, I/O ports (x86), PCI config space through
/// ECAM, and the clock. Anything else (PCC, embedded controller, GPIO, ...)
/// is `RegionUnsupported`, so a method that needs it fails visibly.
struct KernelHost {
    /// Device mappings made so far, by physical page.
    pages: BTreeMap<u64, u64>,
}

impl KernelHost {
    const fn new() -> Self {
        Self { pages: BTreeMap::new() }
    }

    /// The virtual address for an aligned access of `bytes` at `addr`. RAM
    /// the allocator may hand out is refused: firmware has no business
    /// poking it, and a wrong address there would corrupt the kernel.
    fn mmio(&mut self, addr: u64, bytes: u64) -> Result<u64, AmlError> {
        if !addr.is_multiple_of(bytes) {
            return Err(AmlError::BadRegion);
        }
        if mm::overlaps_usable(addr, bytes) {
            return Err(AmlError::RegionUnsupported);
        }
        // Memory the kernel already maps (reserved firmware RAM such as the
        // variable block `GETV` reads) is read through that mapping: a second,
        // device-attribute mapping of the same page would disagree with it.
        if mm::in_direct_map(addr, bytes) {
            return Ok(phys_to_virt(addr));
        }
        let page = addr & !0xfff;
        let va = if let Some(&va) = self.pages.get(&page) {
            va
        } else {
            let va = mm::map_phys(page, 0x1000, MapKind::Device).ok_or(AmlError::RegionUnsupported)?;
            self.pages.insert(page, va);
            va
        };
        Ok(va + (addr - page))
    }

    fn loc(loc: PciLoc) -> PciAddr {
        PciAddr {
            seg: loc.seg,
            bus: loc.bus,
            dev: loc.dev,
            func: loc.func,
        }
    }
}

impl AmlHost for KernelHost {
    fn read_region(&mut self, space: OpRegionSpace, addr: u64, bits: u8) -> Result<u64, AmlError> {
        match space {
            OpRegionSpace::SystemMemory => {
                let va = self.mmio(addr, u64::from(bits / 8))?;
                // SAFETY: `va` is an aligned, mapped device address outside RAM.
                unsafe {
                    Ok(match bits {
                        8 => u64::from((va as *const u8).read_volatile()),
                        16 => u64::from((va as *const u16).read_volatile()),
                        32 => u64::from((va as *const u32).read_volatile()),
                        _ => (va as *const u64).read_volatile(),
                    })
                }
            }
            #[cfg(target_arch = "x86_64")]
            OpRegionSpace::SystemIo => {
                let port = u16::try_from(addr).map_err(|_| AmlError::OutOfRegion)?;
                match bits {
                    8 => Ok(u64::from(crate::arch::inb(port))),
                    16 => Ok(u64::from(crate::arch::inw(port))),
                    32 => Ok(u64::from(crate::arch::inl(port))),
                    _ => Err(AmlError::RegionUnsupported),
                }
            }
            _ => Err(AmlError::RegionUnsupported),
        }
    }

    // The access width cuts the value on purpose.
    #[allow(clippy::cast_possible_truncation)]
    fn write_region(&mut self, space: OpRegionSpace, addr: u64, bits: u8, value: u64) -> Result<(), AmlError> {
        match space {
            OpRegionSpace::SystemMemory => {
                let va = self.mmio(addr, u64::from(bits / 8))?;
                // SAFETY: `va` is an aligned, mapped device address outside RAM.
                unsafe {
                    match bits {
                        8 => (va as *mut u8).write_volatile(value as u8),
                        16 => (va as *mut u16).write_volatile(value as u16),
                        32 => (va as *mut u32).write_volatile(value as u32),
                        _ => (va as *mut u64).write_volatile(value),
                    }
                }
                Ok(())
            }
            #[cfg(target_arch = "x86_64")]
            OpRegionSpace::SystemIo => {
                let port = u16::try_from(addr).map_err(|_| AmlError::OutOfRegion)?;
                match bits {
                    8 => crate::arch::outb(port, value as u8),
                    16 => crate::arch::outw(port, value as u16),
                    32 => crate::arch::outl(port, value as u32),
                    _ => return Err(AmlError::RegionUnsupported),
                }
                Ok(())
            }
            _ => Err(AmlError::RegionUnsupported),
        }
    }

    fn read_pci(&mut self, loc: PciLoc, offset: u16, bits: u8) -> Result<u64, AmlError> {
        let a = Self::loc(loc);
        if !pci::reachable(a) {
            return Err(AmlError::RegionUnsupported);
        }
        match bits {
            8 => Ok(u64::from(pci::read8(a, offset))),
            16 => Ok(u64::from(pci::read16(a, offset))),
            32 => Ok(u64::from(pci::read32(a, offset))),
            _ => Ok(u64::from(pci::read32(a, offset)) | u64::from(pci::read32(a, offset + 4)) << 32),
        }
    }

    // The access width cuts the value on purpose.
    #[allow(clippy::cast_possible_truncation)]
    fn write_pci(&mut self, loc: PciLoc, offset: u16, bits: u8, value: u64) -> Result<(), AmlError> {
        let a = Self::loc(loc);
        if !pci::reachable(a) {
            return Err(AmlError::RegionUnsupported);
        }
        match bits {
            8 => pci::write8(a, offset, value as u8),
            16 => pci::write16(a, offset, value as u16),
            32 => pci::write32(a, offset, value as u32),
            _ => {
                pci::write32(a, offset, value as u32);
                pci::write32(a, offset + 4, (value >> 32) as u32);
            }
        }
        Ok(())
    }

    fn handles(&self, space: OpRegionSpace) -> bool {
        matches!(space, OpRegionSpace::SystemMemory | OpRegionSpace::PciConfig)
            || (space == OpRegionSpace::SystemIo && cfg!(target_arch = "x86_64"))
    }

    fn stall_us(&mut self, us: u64) {
        clock::spin_until(|| false, us * 1_000);
    }

    fn sleep_ms(&mut self, ms: u64) {
        clock::spin_until(|| false, ms * 1_000_000);
    }

    fn timer_100ns(&mut self) -> u64 {
        clock::now_ns() / 100
    }
}

/// Loads DSDT + SSDTs into [`AmlContext`], records `\_S5` for power-off, and
/// populates [`devmgr`] with present ACPI platform devices (`_HID`/`_CRS`).
/// The `_PRT` of one PCI root bridge: which segment and first bus it serves, and its routes.
struct PrtRoute {
    seg: u16,
    bus: u8,
    entries: Vec<acpi::aml::PrtEntry>,
}

static PRT: SpinLock<Vec<PrtRoute>> = SpinLock::new(Vec::new());

/// The GSI that the interrupt pin `pin` (1 = INTA .. 4 = INTD) of device `dev` on the root bus
/// `(seg, bus)` is wired to, from the firmware's `_PRT`. None for a device behind a bridge, for
/// a route through a PCI interrupt link device (only direct GSIs are used), or with no route.
pub(crate) fn pci_intx_gsi(seg: u16, bus: u8, dev: u8, pin: u8) -> Option<u32> {
    let idx = pin.checked_sub(1).filter(|p| *p < 4)?;
    let routes = PRT.lock();
    routes
        .iter()
        .find(|r| r.seg == seg && r.bus == bus)?
        .entries
        .iter()
        .find(|e| e.device == u16::from(dev) && e.pin == idx && e.source.is_none())
        .map(|e| e.gsi)
}

/// The last name segment of an ACPI path: `\\_SB_.GSIA` and `GSIA` are both `GSIA`.
fn last_segment(path: &str) -> &str {
    path.rsplit(['.', '\\', '^']).next().unwrap_or(path)
}

/// Replaces each `_PRT` entry that names an interrupt link device with the link's own interrupt
/// (its `_CRS`, element `gsi` of the entry's source index), so every kept entry is a direct GSI.
/// An entry whose link cannot be found is dropped: the device stays polled.
fn resolve_links(entries: Vec<acpi::aml::PrtEntry>, devs: &[acpi::aml::AcpiDevice]) -> Vec<acpi::aml::PrtEntry> {
    entries
        .into_iter()
        .filter_map(|mut e| {
            let Some(src) = e.source.take() else {
                return Some(e);
            };
            let name = last_segment(&src);
            let link = devs.iter().find(|d| last_segment(&d.path) == name)?;
            let gsis: Vec<u32> = link
                .crs
                .iter()
                .filter_map(|r| match r {
                    acpi::aml::CrsResource::Irq { gsi, .. } => Some(*gsi),
                    _ => None,
                })
                .collect();
            e.gsi = *gsis.get(e.gsi as usize)?;
            Some(e)
        })
        .collect()
}

/// Keeps each PCI root bridge's interrupt routing table for [`pci_intx_gsi`].
fn record_pci_routes(ctx: &mut AmlContext, devs: &[acpi::aml::AcpiDevice], host: &mut KernelHost) {
    let mut routes = Vec::new();
    for d in devs {
        let root = d.hid.as_deref().is_some_and(|h| h == "PNP0A03" || h == "PNP0A08")
            || d.cid.iter().any(|c| c == "PNP0A03" || c == "PNP0A08");
        if !root {
            continue;
        }
        let entries = resolve_links(ctx.pci_routing_table(&d.path, host), devs);
        if entries.is_empty() {
            continue;
        }
        let num = |ctx: &mut AmlContext, host: &mut KernelHost, name: &str| {
            ctx.eval(&format!("{}.{name}", d.path), &[], host)
                .map_or(0, |v| v.as_int())
        };
        #[allow(clippy::cast_possible_truncation)]
        routes.push(PrtRoute {
            seg: num(ctx, host, "_SEG") as u16,
            bus: num(ctx, host, "_BBN") as u8,
            entries,
        });
    }
    *PRT.lock() = routes;
}

pub(crate) fn init_bus(sys: Option<&System>) {
    let Some(sys) = sys else {
        return;
    };
    if let Some(fadt) = sys.tables.fadt()
        && let Some(reset) = fadt.reset()
    {
        *RESET_INFO.lock() = Some(reset);
    }
    pci::init_windows(sys);
    let mut ctx = AmlContext::new();
    if let Some(fadt) = sys.tables.fadt()
        && let Some(dsdt_phys) = fadt.dsdt()
        && let Some(hdr) = MEM.read(dsdt_phys, 8)
    {
        let len = u32::from_le_bytes([hdr[4], hdr[5], hdr[6], hdr[7]]) as usize;
        if (36..=DUMP_MAX).contains(&len)
            && let Some(bytes) = MEM.read(dsdt_phys, len)
        {
            // A table that does not load leaves the rest of the namespace
            // usable; the failure is in `ctx.errors()`, reported below.
            let _ = ctx.load_table(bytes);
        }
    }
    for t in sys.tables.tables().flatten() {
        if t.signature() == Signature::SSDT {
            let _ = ctx.load_table(t.bytes());
        }
    }

    let mut host = KernelHost::new();
    let init = ctx.init_namespace(
        &InitOptions {
            // x86 firmware asks which interrupt model is in use: the APIC.
            pic_mode: cfg!(target_arch = "x86_64").then_some(1),
        },
        &mut host,
    );
    report_init(&init);
    if let Some((slp_typa, slp_typb)) = ctx.s5_sleep_types(&mut host) {
        let (cnt_a, cnt_b) = sys.tables.fadt().map_or((None, None), |f| (f.pm1a_cnt(), f.pm1b_cnt()));
        *S5_INFO.lock() = Some(S5Info {
            pm1a: cnt_a,
            pm1b: cnt_b,
            slp_typa,
            slp_typb,
        });
    }

    let dbg2 = console::input_irq()
        .is_none()
        .then(console::dbg2_target)
        .flatten()
        .map(|(ns, base)| (norm_acpi_path(&ns), base));

    let devs = ctx.devices(&mut host);
    record_pci_routes(&mut ctx, &devs, &mut host);
    let (added, absent) = register_devices(devs, dbg2.as_ref());
    *AML_DEVICES.lock() = added;
    println!(
        "acpi: AML loaded ({} objects, {added} platform device(s), {absent} absent by _STA, S5 {})",
        ctx.len(),
        if S5_INFO.lock().is_some() { "ready" } else { "none" }
    );
    report_errors(&ctx);
}

/// Prints what `init_namespace` did.
fn report_init(init: &acpi::aml::InitReport) {
    let osc = if init.osc.is_empty() {
        String::from("n/a")
    } else {
        init.osc
            .iter()
            .map(|(p, st)| format!("{p}={st:#x}"))
            .collect::<Vec<_>>()
            .join(",")
    };
    println!(
        "acpi: init: _PIC {}, _OSC {osc}, _REG in {} scope(s), _INI on {} device(s)",
        if init.pic { "ran" } else { "n/a" },
        init.reg,
        init.ini
    );
}

/// Says what the interpreter could not do, instead of dropping it: a
/// method that failed may have hidden a device or left one half set up.
fn report_errors(ctx: &AmlContext) {
    let errors = ctx.errors();
    if errors.is_empty() {
        return;
    }
    println!("acpi: AML: {} method/table error(s):", errors.len());
    for (path, e) in errors.iter().take(12) {
        println!("acpi:   {path}: {e}");
    }
    if errors.len() > 12 {
        println!("acpi:   ... and {} more", errors.len() - 12);
    }
}

/// Adds each present device that has a `_HID` to [`devmgr`]; returns how many
/// were added and how many `_STA` said are absent.
fn register_devices(devices: Vec<acpi::aml::AcpiDevice>, dbg2: Option<&(String, u64)>) -> (usize, usize) {
    let root = devmgr::root_id();
    let mut added = 0usize;
    let mut absent = 0usize;
    for dev in devices {
        // The console is used whatever `_STA` says: firmware may hide its
        // debug UART from the OS and still expect it to be the console.
        if console::input_irq().is_none()
            && let Some((want_ns, want_base)) = dbg2
        {
            try_resolve_dbg2_irq(&dev, want_ns, *want_base);
        }
        if !dev.is_present() {
            absent += 1;
            continue;
        }
        let Some(hid) = dev.hid else {
            continue;
        };
        let mut res = Vec::new();
        for r in dev.crs {
            match r {
                CrsResource::Mmio { base, len, .. } => res.push(Resource::Mmio {
                    base,
                    len,
                    prefetchable: false,
                }),
                CrsResource::Io { base, len } => res.push(Resource::IoPort { base, len }),
                CrsResource::Irq {
                    gsi, level, active_low, ..
                } => res.push(Resource::Irq { gsi, level, active_low }),
                CrsResource::BusRange { .. } | CrsResource::Gpio { .. } | CrsResource::SerialBus { .. } => {}
            }
        }
        devmgr::add_node(
            root,
            BusIdent::Acpi {
                path: dev.path,
                hid,
                cid: dev.cid,
                uid: dev.uid,
            },
            res,
        );
        added += 1;
    }
    (added, absent)
}

pub(crate) mod ktests {
    use crate::port::ktest::TestResult;

    pub(crate) fn aml_bus_enumerated() -> TestResult {
        if *super::AML_DEVICES.lock() == 0 {
            return Err("no ACPI platform devices enumerated by AML".into());
        }
        Ok(())
    }
}

/// Starts every line of a table dump; `xtask acpidump` parses them.
const DUMP: &str = "acpidump:";
/// The longest table dumped. QEMU's and the boards' DSDTs are well under.
const DUMP_MAX: usize = 4 << 20;

impl System {
    pub(crate) fn new(rsdp: Option<u64>) -> Result<System, Unavailable> {
        let rsdp = rsdp.ok_or(Unavailable::NoRsdp)?;
        Acpi::new(&MEM, rsdp)
            .map(|tables| System { tables, rsdp })
            .map_err(Unavailable::Bad)
    }

    /// Prints the RSDP, the root table, every table it lists, and the DSDT
    /// and FACS, in hex, for `xtask acpidump` to capture into
    /// `oracle/acpi-corpus`. Tables are dumped as found, bad checksums and
    /// all.
    pub(crate) fn dump(&self) {
        println!("{DUMP} begin");
        let r = &self.tables.rsdp;
        dump_bytes(&"RSDP", self.rsdp, if r.revision >= 2 { 36 } else { 20 });
        dump_table(if r.xsdt != 0 { r.xsdt } else { u64::from(r.rsdt) });
        for phys in self.tables.table_addresses() {
            dump_table(phys);
        }
        if let Some(fadt) = self.tables.fadt() {
            for phys in [fadt.dsdt(), fadt.facs()].into_iter().flatten() {
                dump_table(phys);
            }
        }
        println!("{DUMP} end");
    }

    pub(crate) fn report(&self) {
        let r = &self.tables.rsdp;
        crate::print!("acpi: RSDP rev {} OEM \"{}\"; tables:", r.revision, r.oem_id());
        for t in self.tables.tables() {
            match t {
                Ok(t) => crate::print!(" {}", t.signature()),
                Err(e) => crate::print!(" [{e}]"),
            }
        }
        println!();
        if let Some(madt) = self.tables.madt() {
            println!("cpus: {} usable in MADT", madt.cpu_count());
        }
        if let Some(fadt) = self.tables.fadt() {
            let s = fadt.sdt();
            println!("fadt: revision {}.{}", s.revision(), fadt.minor_version());
            if let Some(c) = fadt.psci() {
                println!("psci: {c:?} conduit");
            }
        }
        for sig in [Signature::SPCR, Signature::DBG2] {
            if self.tables.find(sig).is_none() {
                println!("acpi: no {sig}");
            }
        }
        for e in self.tables.mcfg() {
            let (base, len) = e.window();
            println!(
                "pci: segment {} buses {:#x}-{:#x}, ECAM at {base:#x} ({} MiB)",
                e.segment,
                e.bus_start,
                e.bus_end,
                len >> 20
            );
        }
        if let Some(p) = self.tables.pptt() {
            report_pptt(p);
        }
        if let Some(t) = self.tables.iort() {
            report_iort(t);
        }
    }
}

/// Dumps the table at `phys`, its length taken from its header.
fn dump_table(phys: u64) {
    let Some(hdr) = MEM.read(phys, 8) else {
        println!("{DUMP} unreadable {phys:#x}");
        return;
    };
    let sig = Signature([hdr[0], hdr[1], hdr[2], hdr[3]]);
    let len = u32::from_le_bytes([hdr[4], hdr[5], hdr[6], hdr[7]]) as usize;
    dump_bytes(&format_args!("{sig}"), phys, len);
}

/// Prints a `table` line, then the bytes in hex, 64 to a line, each line
/// starting `acpidump: =`.
fn dump_bytes(name: &dyn core::fmt::Display, phys: u64, len: usize) {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let Some(bytes) = MEM.read(phys, len).filter(|_| len <= DUMP_MAX) else {
        println!("{DUMP} unreadable {name} {phys:#x} {len}");
        return;
    };
    println!("{DUMP} table {name} {phys:#x} {len}");
    for chunk in bytes.chunks(64) {
        let mut line = [0u8; 128];
        for (i, b) in chunk.iter().enumerate() {
            line[2 * i] = HEX[usize::from(b >> 4)];
            line[2 * i + 1] = HEX[usize::from(b & 0xf)];
        }
        println!(
            "{DUMP} = {}",
            core::str::from_utf8(&line[..2 * chunk.len()]).unwrap_or("")
        );
    }
}

/// Counts the processors and packages, and lists the first processor's
/// caches.
fn report_pptt(p: Pptt<'_>) {
    let (mut cpus, mut packages) = (0, 0);
    let mut first = None;
    let mut clusters: BTreeMap<u32, usize> = BTreeMap::new();
    for n in p.nodes() {
        if let PpttNode::Processor(n) = n {
            if n.flags.leaf() {
                cpus += 1;
                first = first.or(Some(n));
                if let Some(parent) = n.parent {
                    *clusters.entry(parent).or_insert(0) += 1;
                }
            }
            if n.flags.physical_package() {
                packages += 1;
            }
        }
    }
    let cluster_count = clusters.len();
    crate::print!("pptt: {cpus} processors, {packages} packages, {cluster_count} cluster(s)");
    let mut topo = format!("packages {packages} clusters {cluster_count} cpus {cpus}");
    if !clusters.is_empty() {
        topo.push_str(" sizes");
        for &count in clusters.values() {
            let _ = write!(topo, " {count}");
        }
    }
    topo.push('\n');
    *TOPOLOGY.lock() = topo;
    if let Some(cpu) = first {
        crate::print!("; caches of the first:");
        if p.caches(cpu).next().is_none() {
            crate::print!(" none listed");
        }
        for (level, c) in p.caches(cpu) {
            let kind = match c.kind {
                Some(CacheKind::Data) => "d",
                Some(CacheKind::Instruction) => "i",
                _ => "",
            };
            crate::print!(" L{level}{kind}");
            if let Some(size) = c.size {
                crate::print!(" {}K", size >> 10);
            }
        }
    }
    println!();
}

/// Counts the nodes by kind, and says where each PCI segment's IDs go.
fn report_iort(t: Iort<'_>) {
    let (mut its, mut smmus, mut rcs, mut named) = (0, 0, 0, 0);
    for n in t.nodes() {
        match n.kind {
            IortKind::ItsGroup(_) => its += 1,
            IortKind::SmmuV1V2 { .. } | IortKind::SmmuV3 { .. } => smmus += 1,
            IortKind::RootComplex { .. } => rcs += 1,
            IortKind::NamedComponent { .. } => named += 1,
            _ => {}
        }
    }
    println!("iort: {its} ITS groups, {smmus} SMMUs, {rcs} root complexes, {named} named components");
    for rc in t.nodes() {
        let IortKind::RootComplex { segment, .. } = rc.kind else {
            continue;
        };
        crate::print!("iort: PCI segment {segment}:");
        if let Some((IortKind::SmmuV3 { base, .. } | IortKind::SmmuV1V2 { base, .. }, _)) =
            t.stream_id(&rc, 0).map(|(n, id)| (n.kind, id))
        {
            crate::print!(" behind the SMMU at {base:#x}");
        } else {
            crate::print!(" no SMMU");
        }
        let its = if t.its_device_id(&rc, 0).is_some() {
            "MSIs to an ITS"
        } else {
            "no ITS"
        };
        println!(", {its}");
    }
}

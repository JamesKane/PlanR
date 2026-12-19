//! `PCIe` ECAM bus enumerator and configuration-space / capability helpers
//! (ACPI `MCFG`, MSI, MSI-X, FLR, and vendor capabilities).

use alloc::collections::BTreeMap;
use alloc::vec::Vec;

use acpi::McfgEntry;
use devtree::{BusIdent, DeviceId, Resource};

use crate::port::acpi::System;
use crate::port::devmgr;
use crate::port::dma::KernelMmio;
use crate::port::error::{ENONEXIST, Result};
use crate::port::irq::MsiTarget;
use crate::port::lock::SpinLock;
use crate::port::mm::{self, MapKind};
use crate::println;
use regs::MmioSpace as _;

/// `PCIe` Segment:Bus:Device.Function address.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) struct PciAddr {
    pub(crate) seg: u16,
    pub(crate) bus: u8,
    pub(crate) dev: u8,
    pub(crate) func: u8,
}

impl PciAddr {
    /// Packed `(seg << 16) | (bus << 8) | (dev << 3) | func` requester ID for
    /// `GICv3` ITS + ACPI `IORT` translation on arm64.
    #[allow(dead_code)]
    pub(crate) const fn requester_id(self) -> u32 {
        ((self.seg as u32) << 16) | ((self.bus as u32) << 8) | ((self.dev as u32) << 3) | (self.func as u32)
    }
}

/// Decoded PCI Base Address Register.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct PciBar {
    pub(crate) index: u8,
    pub(crate) base: u64,
    pub(crate) size: u64,
    pub(crate) is_io: bool,
    pub(crate) is_64: bool,
    pub(crate) prefetchable: bool,
}

/// Complete metadata for one discovered `PCIe` function, indexed by
/// [`DeviceId`].
#[allow(dead_code)]
#[derive(Debug, Clone)]
pub(crate) struct PciDevice {
    pub(crate) id: DeviceId,
    pub(crate) addr: PciAddr,
    pub(crate) vendor: u16,
    pub(crate) device: u16,
    pub(crate) class: u32,
    pub(crate) rev: u8,
    pub(crate) bars: Vec<PciBar>,
    pub(crate) irq_line: u8,
    pub(crate) irq_pin: u8,
}

#[derive(Debug, Clone, Copy)]
struct EcamWindow {
    seg: u16,
    bus_start: u8,
    bus_end: u8,
    phys: u64,
}

struct PciState {
    windows: Vec<EcamWindow>,
    /// Mapped virtual base per `(seg, bus)` (each bus is 1 MiB of ECAM).
    bus_va: BTreeMap<(u16, u8), u64>,
    devices: BTreeMap<DeviceId, PciDevice>,
}

impl PciState {
    const fn new() -> Self {
        Self {
            windows: Vec::new(),
            bus_va: BTreeMap::new(),
            devices: BTreeMap::new(),
        }
    }

    fn bus_base(&mut self, seg: u16, bus: u8) -> Option<u64> {
        if let Some(&va) = self.bus_va.get(&(seg, bus)) {
            return Some(va);
        }
        let win = self
            .windows
            .iter()
            .find(|w| w.seg == seg && bus >= w.bus_start && bus <= w.bus_end)?;
        let phys = win.phys + (u64::from(bus) << 20);
        let va = mm::map_phys(phys, 1 << 20, MapKind::Device)?;
        self.bus_va.insert((seg, bus), va);
        Some(va)
    }

    fn func_va(&mut self, addr: PciAddr) -> Option<u64> {
        let base = self.bus_base(addr.seg, addr.bus)?;
        Some(base + (u64::from(addr.dev) << 15) + (u64::from(addr.func) << 12))
    }
}

static PCI: SpinLock<PciState> = SpinLock::new(PciState::new());

pub(crate) fn read8(addr: PciAddr, offset: u16) -> u8 {
    if offset >= 4096 {
        return 0xff;
    }
    let Some(va) = PCI.lock().func_va(addr) else {
        return 0xff;
    };
    // SAFETY: `va + offset` is inside the mapped 4 KiB ECAM function config space.
    unsafe { ((va + u64::from(offset)) as *const u8).read_volatile() }
}

pub(crate) fn read16(addr: PciAddr, offset: u16) -> u16 {
    if offset >= 4095 || !offset.is_multiple_of(2) {
        return 0xffff;
    }
    let Some(va) = PCI.lock().func_va(addr) else {
        return 0xffff;
    };
    // SAFETY: aligned read inside the mapped 4 KiB ECAM config space.
    unsafe { ((va + u64::from(offset)) as *const u16).read_volatile() }
}

pub(crate) fn read32(addr: PciAddr, offset: u16) -> u32 {
    if offset >= 4093 || !offset.is_multiple_of(4) {
        return 0xffff_ffff;
    }
    let Some(va) = PCI.lock().func_va(addr) else {
        return 0xffff_ffff;
    };
    // SAFETY: aligned read inside the mapped 4 KiB ECAM config space.
    unsafe { ((va + u64::from(offset)) as *const u32).read_volatile() }
}

pub(crate) fn write8(addr: PciAddr, offset: u16, val: u8) {
    if offset >= 4096 {
        return;
    }
    let Some(va) = PCI.lock().func_va(addr) else {
        return;
    };
    // SAFETY: a write inside the mapped 4 KiB ECAM function config space.
    unsafe { ((va + u64::from(offset)) as *mut u8).write_volatile(val) };
}

/// Whether config space for `addr` is reachable (its bus is in an ECAM window).
pub(crate) fn reachable(addr: PciAddr) -> bool {
    PCI.lock().func_va(addr).is_some()
}

pub(crate) fn write16(addr: PciAddr, offset: u16, val: u16) {
    if offset >= 4095 || !offset.is_multiple_of(2) {
        return;
    }
    let Some(va) = PCI.lock().func_va(addr) else {
        return;
    };
    // SAFETY: aligned write inside the mapped 4 KiB ECAM config space.
    unsafe { ((va + u64::from(offset)) as *mut u16).write_volatile(val) };
}

pub(crate) fn write32(addr: PciAddr, offset: u16, val: u32) {
    if offset >= 4093 || !offset.is_multiple_of(4) {
        return;
    }
    let Some(va) = PCI.lock().func_va(addr) else {
        return;
    };
    // SAFETY: aligned write inside the mapped 4 KiB ECAM config space.
    unsafe { ((va + u64::from(offset)) as *mut u32).write_volatile(val) };
}

/// Enables Bus Master, Memory Space, and optionally disables legacy `INTx`.
#[allow(dead_code)]
pub(crate) fn enable_bus_master(addr: PciAddr, disable_intx: bool) {
    let mut cmd = read16(addr, 0x04);
    cmd |= 0x0006; // Memory Space + Bus Master
    if disable_intx {
        cmd |= 1 << 10;
    } else {
        cmd &= !(1 << 10);
    }
    write16(addr, 0x04, cmd);
}

/// Returns `(cap_id, offset)` for every capability in `addr`'s capability list.
#[allow(dead_code)]
pub(crate) fn capabilities(addr: PciAddr) -> Vec<(u8, u8)> {
    let mut out = Vec::new();
    let status = read16(addr, 0x06);
    if status & (1 << 4) == 0 {
        return out;
    }
    let mut ptr = read8(addr, 0x34) & !3;
    let mut guard = 48usize;
    while ptr >= 0x40 && guard > 0 {
        let id = read8(addr, u16::from(ptr));
        let next = read8(addr, u16::from(ptr) + 1) & !3;
        out.push((id, ptr));
        if next == ptr {
            break;
        }
        ptr = next;
        guard -= 1;
    }
    out
}

/// Finds the first PCI capability with ID `cap_id` (e.g. `0x05` MSI, `0x11`
/// MSI-X, `0x10` `PCIe`, `0x09` vendor).
#[allow(dead_code)]
pub(crate) fn find_cap(addr: PciAddr, cap_id: u8) -> Option<u8> {
    capabilities(addr)
        .into_iter()
        .find(|&(id, _)| id == cap_id)
        .map(|(_, off)| off)
}

/// Turns off MSI and MSI-X on the function, so a vector programmed by an earlier attach (whose
/// handler is gone) cannot fire. Call at the start of an attach, before the device is brought up.
pub(crate) fn disable_msi(addr: PciAddr) {
    if let Some(cap) = find_cap(addr, 0x05) {
        let base = u16::from(cap);
        let ctl = read16(addr, base + 2);
        write16(addr, base + 2, ctl & !1);
    }
    if let Some(cap) = find_cap(addr, 0x11) {
        let base = u16::from(cap);
        let ctl = read16(addr, base + 2);
        // Enable off, function mask on.
        write16(addr, base + 2, (ctl & !(1 << 15)) | (1 << 14));
    }
}

/// Programs a single PCI MSI vector (capability `0x05`) for `target`.
#[allow(dead_code)]
pub(crate) fn enable_msi(addr: PciAddr, target: MsiTarget) -> Result<()> {
    let cap = find_cap(addr, 0x05).ok_or("device has no MSI capability")?;
    let base = u16::from(cap);
    let mut ctl = read16(addr, base + 2);
    let is_64 = ctl & (1 << 7) != 0;
    #[allow(clippy::cast_possible_truncation)]
    write32(addr, base + 4, target.addr as u32);
    if is_64 {
        write32(addr, base + 8, (target.addr >> 32) as u32);
        #[allow(clippy::cast_possible_truncation)]
        write16(addr, base + 12, target.data as u16);
    } else {
        #[allow(clippy::cast_possible_truncation)]
        write16(addr, base + 8, target.data as u16);
    }
    // Request 1 vector (MME = 0) and enable MSI (bit 0).
    ctl = (ctl & !(0x7 << 4)) | 1;
    write16(addr, base + 2, ctl);
    enable_bus_master(addr, true);
    Ok(())
}

/// Programs MSI-X entry `entry_idx` (capability `0x11`) for `target` and
/// enables MSI-X on the device.
#[allow(dead_code)]
pub(crate) fn enable_msix(dev: &PciDevice, entry_idx: u16, target: MsiTarget) -> Result<()> {
    let cap = find_cap(dev.addr, 0x11).ok_or("device has no MSI-X capability")?;
    let base = u16::from(cap);
    let ctl = read16(dev.addr, base + 2);
    let table_size = (ctl & 0x07ff) + 1;
    if entry_idx >= table_size {
        return Err("MSI-X entry index out of range".into());
    }
    let table_info = read32(dev.addr, base + 4);
    #[allow(clippy::cast_possible_truncation)]
    let bir = (table_info & 0x7) as u8;
    let table_off = u64::from(table_info & !0x7);
    let bar = dev
        .bars
        .iter()
        .find(|b| b.index == bir && !b.is_io)
        .ok_or("MSI-X table BAR missing")?;
    let entry_phys = bar.base + table_off + u64::from(entry_idx) * 16;
    let mmio = KernelMmio::map(None, entry_phys, 16)?;
    #[allow(clippy::cast_possible_truncation)]
    mmio.write32(0, target.addr as u32).map_err(|_| "msix write")?;
    mmio.write32(4, (target.addr >> 32) as u32).map_err(|_| "msix write")?;
    mmio.write32(8, target.data).map_err(|_| "msix write")?;
    mmio.write32(12, 0).map_err(|_| "msix write")?; // unmask vector

    // Enable MSI-X (bit 15), clear Function Mask (bit 14).
    write16(dev.addr, base + 2, (ctl | (1 << 15)) & !(1 << 14));
    enable_bus_master(dev.addr, true);
    Ok(())
}

/// Looks up the discovered [`PciDevice`] metadata for `id`.
#[allow(dead_code)]
pub(crate) fn device(id: DeviceId) -> Result<PciDevice> {
    PCI.lock().devices.get(&id).cloned().ok_or(ENONEXIST.into())
}

/// Returns all discovered `PCIe` devices.
pub(crate) fn all_devices() -> Vec<PciDevice> {
    PCI.lock().devices.values().cloned().collect()
}

fn probe_bars(addr: PciAddr, max_bars: u8, vendor: u16, class: u32) -> Vec<PciBar> {
    let mut bars = Vec::new();
    // Never disable MEM/IO decoding or write 0xffff_ffff to BARs on physical
    // display controllers (class 0x03xxxx, excluding virtio-gpu-pci which is
    // not the firmware linear GOP): disabling decode on an active boot GOP GPU
    // (e.g. RTX 4070) can blank or hang the live framebuffer console.
    let is_display = (class >> 16) == 0x03 && vendor != 0x1af4;
    let saved_cmd = read16(addr, 0x04);
    if !is_display {
        write16(addr, 0x04, saved_cmd & !0x0003);
    }

    let mut i = 0u8;
    while i < max_bars {
        let off = 0x10 + u16::from(i) * 4;
        let orig = read32(addr, off);
        if orig == 0 {
            i += 1;
            continue;
        }
        let is_io = orig & 1 != 0;
        if is_io {
            if is_display {
                bars.push(PciBar {
                    index: i,
                    base: u64::from(orig & !0x3),
                    size: 0,
                    is_io: true,
                    is_64: false,
                    prefetchable: false,
                });
                i += 1;
                continue;
            }
            write32(addr, off, 0xffff_ffff);
            let mask = read32(addr, off);
            write32(addr, off, orig);
            let size = u64::from((!(mask & !0x3)).wrapping_add(1)) & 0xffff;
            if size > 0 {
                bars.push(PciBar {
                    index: i,
                    base: u64::from(orig & !0x3),
                    size,
                    is_io: true,
                    is_64: false,
                    prefetchable: false,
                });
            }
            i += 1;
        } else {
            let mem_type = (orig >> 1) & 0x3;
            let prefetchable = orig & (1 << 3) != 0;
            let is_64 = mem_type == 2 && i + 1 < max_bars;
            let orig_hi = if is_64 { read32(addr, off + 4) } else { 0 };
            let base = (u64::from(orig_hi) << 32) | u64::from(orig & !0xf);
            if is_display {
                if base != 0 {
                    bars.push(PciBar {
                        index: i,
                        base,
                        size: 0,
                        is_io: false,
                        is_64,
                        prefetchable,
                    });
                }
                i += if is_64 { 2 } else { 1 };
                continue;
            }
            write32(addr, off, 0xffff_ffff);
            if is_64 {
                write32(addr, off + 4, 0xffff_ffff);
            }
            let mask_lo = read32(addr, off);
            let mask_hi = if is_64 { read32(addr, off + 4) } else { 0xffff_ffff };
            write32(addr, off, orig);
            if is_64 {
                write32(addr, off + 4, orig_hi);
            }
            let mask = (u64::from(mask_hi) << 32) | u64::from(mask_lo & !0xf);
            let size = (!mask).wrapping_add(1);
            if size > 0 && base != 0 {
                bars.push(PciBar {
                    index: i,
                    base,
                    size,
                    is_io: false,
                    is_64,
                    prefetchable,
                });
            }
            i += if is_64 { 2 } else { 1 };
        }
    }

    if !is_display {
        write16(addr, 0x04, saved_cmd);
    }
    bars
}

fn scan_bus(parent: Option<DeviceId>, seg: u16, bus: u8, bus_end: u8, visited: &mut [bool; 256]) {
    if bus > bus_end || visited[usize::from(bus)] {
        return;
    }
    visited[usize::from(bus)] = true;

    for dev in 0..32u8 {
        let addr0 = PciAddr { seg, bus, dev, func: 0 };
        let vid0 = read16(addr0, 0x00);
        if vid0 == 0xffff || vid0 == 0 {
            continue;
        }
        let hdr0 = read8(addr0, 0x0e);
        let max_func = if hdr0 & 0x80 != 0 { 8 } else { 1 };

        for func in 0..max_func {
            let addr = PciAddr { seg, bus, dev, func };
            let vendor = read16(addr, 0x00);
            if vendor == 0xffff || vendor == 0 {
                continue;
            }
            let device = read16(addr, 0x02);
            let class_rev = read32(addr, 0x08);
            let rev = (class_rev & 0xff) as u8;
            let class = class_rev >> 8;
            let hdr_type = read8(addr, 0x0e) & 0x7f;
            let sub_vendor = if hdr_type == 0 { read16(addr, 0x2c) } else { 0 };
            let sub_device = if hdr_type == 0 { read16(addr, 0x2e) } else { 0 };
            let irq_line = read8(addr, 0x3c);
            let irq_pin = read8(addr, 0x3d);

            let max_bars = match hdr_type {
                0 => 6,
                1 => 2,
                _ => 0,
            };
            let bars = probe_bars(addr, max_bars, vendor, class);
            let mut resources = Vec::new();
            for b in &bars {
                if b.is_io {
                    if let (Ok(base), Ok(len)) = (u16::try_from(b.base), u16::try_from(b.size)) {
                        resources.push(Resource::IoPort { base, len });
                    }
                } else {
                    resources.push(Resource::Mmio {
                        base: b.base,
                        len: b.size,
                        prefetchable: b.prefetchable,
                    });
                }
            }
            if let Some(msix) = find_cap(addr, 0x11) {
                let count = (read16(addr, u16::from(msix) + 2) & 0x07ff) + 1;
                resources.push(Resource::Msi { count });
            } else if find_cap(addr, 0x05).is_some() {
                resources.push(Resource::Msi { count: 1 });
            }

            let id = devmgr::add_node(
                parent,
                BusIdent::Pci {
                    seg,
                    bus,
                    dev,
                    func,
                    vendor,
                    device,
                    sub_vendor,
                    sub_device,
                    class,
                    rev,
                },
                resources,
            );
            PCI.lock().devices.insert(
                id,
                PciDevice {
                    id,
                    addr,
                    vendor,
                    device,
                    class,
                    rev,
                    bars,
                    irq_line,
                    irq_pin,
                },
            );

            // Recurse across PCI-to-PCI bridges.
            if hdr_type == 1 {
                let sec_bus = read8(addr, 0x19);
                if sec_bus > bus {
                    scan_bus(Some(id), seg, sec_bus, bus_end, visited);
                }
            }
        }
    }
}

/// Makes config space readable: records the ECAM windows from `MCFG`.
/// AML needs it before enumeration; calling it again changes nothing.
pub(crate) fn init_windows(sys: &System) {
    let mut state = PCI.lock();
    if !state.windows.is_empty() {
        return;
    }
    for e in sys.tables.mcfg() {
        state.windows.push(EcamWindow {
            seg: e.segment,
            bus_start: e.bus_start,
            bus_end: e.bus_end,
            phys: e.base,
        });
    }
}

/// Enumerates all `PCIe` segments advertised in ACPI `MCFG` and registers
/// every function in [`devmgr`].
pub(crate) fn init(acpi: Option<&System>) {
    let Some(sys) = acpi else {
        return;
    };
    let entries: Vec<McfgEntry> = sys.tables.mcfg().collect();
    if entries.is_empty() {
        return;
    }
    init_windows(sys);

    let root = devmgr::root_id();
    for e in &entries {
        let mut visited = [false; 256];
        scan_bus(root, e.segment, e.bus_start, e.bus_end, &mut visited);
    }

    let count = PCI.lock().devices.len();
    println!("pci: enumerated {count} PCIe function(s)");
}

pub(crate) mod ktests {
    use crate::port::ktest::TestResult;

    pub(crate) fn pci_ecam_discovers_devices() -> TestResult {
        let devs = super::all_devices();
        if devs.is_empty() {
            return Err("no PCIe devices discovered".into());
        }
        Ok(())
    }
}

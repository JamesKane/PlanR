//! AMD FCH Rev 41h+ watchdog timer (`amdsbwd`), `#![forbid(unsafe_code)]`.
//!
//! Present on Zen platforms (including Ryzen 9 7900X / Gigabyte X870E, exposed
//! via ACPI `WDRT` and AMD FCH LPC bridge `1022:790e`). Enables decode and a
//! 1-second tick through PM index/data ports `0xcd6`/`0xcd7`, then controls
//! `CTRL` (`+0x00`) and `COUNT` (`+0x04`) at either the ACPI MMIO block
//! (`0xfed8_0b00`) or the fixed address (`0xfeb0_0000`).

#![forbid(unsafe_code)]

use alloc::sync::Arc;

use regs::MmioSpace as _;

use crate::arch;
use crate::port::acpi::System;
use crate::port::dma::KernelMmio;
use crate::port::error::{EBADARG, Result};
use crate::port::lock::SpinLock;
use crate::port::pci;
use crate::port::watchdog::{self, Watchdog};
use crate::println;

/// PM register index/data I/O ports (AMD FCH 41h+).
const PM_INDEX: u16 = 0xcd6;
const PM_DATA: u16 = 0xcd7;

const PM_DECODE_EN0: u8 = 0x00;
const WDT_EN: u8 = 0x80;
const PM_DECODE_EN3: u8 = 0x03;
const WDT_RES_MASK: u8 = 0x03;
const WDT_RES_1S: u8 = 0x03;
const WDT_EN_MASK: u8 = 0x0c;
const PM_ISA_CTRL: u8 = 0x04;
const MMIO_EN: u8 = 0x02;

/// Watchdog register bases on AMD FCH.
const MMIO_WDT: u64 = 0xfed8_0b00;
const FIXED_WDT: u64 = 0xfeb0_0000;

/// AMD FCH LPC/ISA bridge PCI ID (`1022:790e`).
const AMD_VENDOR: u16 = 0x1022;
const FCH_LPC_DEVICE: u16 = 0x790e;

/// Watchdog register offsets & bits.
const CTRL: usize = 0x00;
const COUNT: usize = 0x04;
const RUN: u32 = 0x01;
const FIRED: u32 = 0x02;
const SHUTDOWN: u32 = 0x04;
const DISABLE: u32 = 0x08;
const RELOAD: u32 = 0x80;

fn pm_read(index: u8) -> u8 {
    arch::outb(PM_INDEX, index);
    arch::inb(PM_DATA)
}

fn pm_write(index: u8, val: u8) {
    arch::outb(PM_INDEX, index);
    arch::outb(PM_DATA, val);
}

struct FchRegs {
    mmio: KernelMmio,
}

impl FchRegs {
    fn read32(&self, off: usize) -> u32 {
        self.mmio.read32(off).unwrap_or(0)
    }

    fn write32(&self, off: usize, v: u32) {
        let _ = self.mmio.write32(off, v);
    }

    fn arm(&self, timeout_ms: u64) -> Result<u64> {
        let secs = u16::try_from(timeout_ms.div_ceil(1000).max(1)).map_err(|_| EBADARG)?;
        self.write32(COUNT, u32::from(secs));
        let ctrl = self.read32(CTRL) & !(DISABLE | SHUTDOWN);
        // FIRED is write-one-to-clear.
        self.write32(CTRL, ctrl | RUN | FIRED);
        self.pat();
        Ok(u64::from(secs) * 1000)
    }

    fn pat(&self) {
        let ctrl = self.read32(CTRL) & !FIRED;
        self.write32(CTRL, ctrl | RELOAD);
    }

    fn halt(&self) {
        let ctrl = self.read32(CTRL) & !(RUN | FIRED);
        self.write32(CTRL, ctrl);
    }

    fn remaining_ms(&self) -> Option<u64> {
        (self.read32(CTRL) & RUN != 0).then(|| u64::from(self.read32(COUNT) & 0xffff) * 1000)
    }

    fn fired(&self) -> bool {
        self.read32(CTRL) & FIRED != 0
    }
}

struct AmdSbWd {
    regs: SpinLock<FchRegs>,
}

impl Watchdog for AmdSbWd {
    fn name(&self) -> &'static str {
        "amdsbwd0"
    }

    fn arm(&self, timeout_ms: u64) -> Result<u64> {
        self.regs.lock().arm(timeout_ms)
    }

    fn try_arm(&self, timeout_ms: u64) -> Option<Result<u64>> {
        Some(self.regs.try_lock()?.arm(timeout_ms))
    }

    fn pat(&self) {
        self.regs.lock().pat();
    }

    fn disarm(&self) {
        self.regs.lock().halt();
    }

    fn remaining_ms(&self) -> Option<u64> {
        self.regs.lock().remaining_ms()
    }
}

/// Probes for an AMD FCH Rev 41h+ watchdog via ACPI `WDRT` or the FCH LPC
/// bridge (`1022:790e`), and registers it with [`watchdog`].
pub(crate) fn init(acpi: Option<&System>) {
    let wdrt = acpi.and_then(|s| s.tables.wdrt());
    let has_fch_lpc = pci::all_devices()
        .iter()
        .any(|d| d.vendor == AMD_VENDOR && d.device == FCH_LPC_DEVICE);

    if wdrt.is_none() && !has_fch_lpc {
        return;
    }

    // Enable watchdog decode & 1 s resolution via FCH PM ports if FCH is present.
    let base = if has_fch_lpc {
        pm_write(PM_DECODE_EN0, pm_read(PM_DECODE_EN0) | WDT_EN);
        let in_mmio = pm_read(PM_ISA_CTRL) & MMIO_EN != 0;
        let v = pm_read(PM_DECODE_EN3) & !WDT_RES_MASK & !WDT_EN_MASK;
        pm_write(PM_DECODE_EN3, v | WDT_RES_1S);
        if in_mmio {
            MMIO_WDT
        } else {
            wdrt.filter(|w| w.control.space == acpi::AddressSpace::SystemMemory && w.control.address != 0)
                .map_or(FIXED_WDT, |w| w.control.address)
        }
    } else if let Some(w) = wdrt
        && w.control.space == acpi::AddressSpace::SystemMemory
        && w.control.address != 0
    {
        w.control.address
    } else {
        return;
    };

    let Ok(mmio) = KernelMmio::map(None, base, 0x10) else {
        println!("amdsbwd0: failed to map MMIO at {base:#x}");
        return;
    };
    let regs = FchRegs { mmio };
    if regs.read32(CTRL) == u32::MAX {
        println!("amdsbwd0: registers at {base:#x} read 0xffffffff; skipping");
        return;
    }
    if regs.fired() {
        println!("amdsbwd0: the last reset was a watchdog expiry");
    }
    regs.halt();
    println!("amdsbwd0: AMD FCH watchdog at {base:#x}");
    watchdog::register(Arc::new(AmdSbWd {
        regs: SpinLock::new(regs),
    }));
}

//! Arm SBSA Generic Watchdog driver (`sbsa_gwdt`), `#![forbid(unsafe_code)]`.
//!
//! Discovered from ACPI `GTDT` platform timer entries (e.g. CIX Sky1 / Orange
//! Pi 6 Plus). Programs `WOR` to half the requested timeout so WS0 + WS1 reset
//! fires at the timeout. On attach, probes whether a `WRR` refresh-frame write
//! advances `WCV`; if not (CIX Sky1 quirk), pats by rewriting `WOR` directly.

#![forbid(unsafe_code)]

use alloc::sync::Arc;

use regs::MmioSpace as _;

use crate::port::acpi::System;
use crate::port::clock;
use crate::port::dma::KernelMmio;
use crate::port::error::{EBADARG, Result};
use crate::port::lock::SpinLock;
use crate::port::watchdog::{self, Watchdog};
use crate::println;

/// Control frame registers.
const WCS: usize = 0x000;
const WOR: usize = 0x008;
const WORH: usize = 0x00c;
const WCV: usize = 0x010;
const WCVH: usize = 0x014;
const W_IIDR: usize = 0xfcc;
const WCS_EN: u32 = 1;

/// Refresh frame register: any write refreshes (except on Sky1).
const WRR: usize = 0x000;

struct Gwdt {
    refresh: KernelMmio,
    control: KernelMmio,
    frequency: u64,
    wide: bool,
    refresh_by_wor: bool,
    offset: u64,
}

impl Gwdt {
    fn wcv(&self) -> u64 {
        let lo = u64::from(self.control.read32(WCV).unwrap_or(0));
        let hi = u64::from(self.control.read32(WCVH).unwrap_or(0));
        lo | (hi << 32)
    }

    #[allow(clippy::cast_possible_truncation)]
    fn set_offset(&self, ticks: u64) {
        let _ = self.control.write32(WOR, ticks as u32);
        if self.wide {
            let _ = self.control.write32(WORH, ((ticks >> 32) as u32) & 0xffff);
        }
    }

    fn new(refresh: KernelMmio, control: KernelMmio, frequency: u64) -> Self {
        let wide = ((control.read32(W_IIDR).unwrap_or(0) >> 16) & 0xf) >= 1;
        let mut g = Self {
            refresh,
            control,
            frequency: frequency.max(1),
            wide,
            refresh_by_wor: false,
            offset: 0,
        };
        // Probe whether writing WRR advances WCV (CIX Sky1 ignores WRR).
        let _ = g.control.write32(WCS, 0);
        g.set_offset(u64::from(u32::MAX));
        let _ = g.control.write32(WCS, WCS_EN);
        let before = g.wcv();
        clock::spin_until(|| false, 2_000_000);
        let _ = g.refresh.write32(WRR, 0);
        g.refresh_by_wor = g.wcv() == before;
        let _ = g.control.write32(WCS, 0);
        g
    }

    fn arm(&mut self, timeout_ms: u64) -> Result<u64> {
        let ticks = (timeout_ms / 2)
            .checked_mul(self.frequency)
            .map(|t| t / 1000)
            .filter(|&t| t > 0)
            .ok_or(EBADARG)?;
        let max = if self.wide {
            (1u64 << 48) - 1
        } else {
            u64::from(u32::MAX)
        };
        if ticks > max {
            return Err(EBADARG.into());
        }
        self.offset = ticks;
        self.set_offset(ticks);
        let _ = self.control.write32(WCS, WCS_EN);
        self.pat();
        Ok(ticks.saturating_mul(2).saturating_mul(1000) / self.frequency)
    }

    fn pat(&self) {
        if self.refresh_by_wor {
            self.set_offset(self.offset);
        } else {
            let _ = self.refresh.write32(WRR, 0);
        }
    }

    fn halt(&self) {
        let _ = self.control.write32(WCS, 0);
    }
}

struct SbsaGwdt {
    gwdt: SpinLock<Gwdt>,
}

impl Watchdog for SbsaGwdt {
    fn name(&self) -> &'static str {
        "sbsa_gwdt0"
    }

    fn arm(&self, timeout_ms: u64) -> Result<u64> {
        self.gwdt.lock().arm(timeout_ms)
    }

    fn try_arm(&self, timeout_ms: u64) -> Option<Result<u64>> {
        Some(self.gwdt.try_lock()?.arm(timeout_ms))
    }

    fn pat(&self) {
        self.gwdt.lock().pat();
    }

    fn disarm(&self) {
        self.gwdt.lock().halt();
    }
}

/// Probes ACPI `GTDT` for non-secure SBSA Generic Watchdogs and registers the
/// first usable instance with [`watchdog`].
pub(crate) fn init(acpi: Option<&System>) {
    let Some(sys) = acpi else {
        return;
    };
    let freq = clock::counter_hz();
    if freq == 0 {
        return;
    }
    for entry in sys.tables.sbsa_watchdogs() {
        if entry.secure || entry.refresh_base == 0 || entry.control_base == 0 {
            continue;
        }
        let Ok(refresh) = KernelMmio::map(None, entry.refresh_base, 0x1000) else {
            println!("sbsa_gwdt0: failed to map refresh frame at {:#x}", entry.refresh_base);
            continue;
        };
        let Ok(control) = KernelMmio::map(None, entry.control_base, 0x1000) else {
            println!("sbsa_gwdt0: failed to map control frame at {:#x}", entry.control_base);
            continue;
        };
        let gwdt = Gwdt::new(refresh, control, freq);
        println!(
            "sbsa_gwdt0: control {:#x}, refresh {:#x}, {} MHz{}{}",
            entry.control_base,
            entry.refresh_base,
            freq / 1_000_000,
            if gwdt.wide { ", 48-bit WOR" } else { "" },
            if gwdt.refresh_by_wor { ", WOR refresh" } else { "" }
        );
        watchdog::register(Arc::new(SbsaGwdt {
            gwdt: SpinLock::new(gwdt),
        }));
        return;
    }
}

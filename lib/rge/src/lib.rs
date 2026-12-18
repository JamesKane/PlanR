// SPDX-License-Identifier: BSD-2-Clause
//! Pure-Rust hardware library for Realtek `RTL8125`/`RTL8126` 2.5/5 `GbE` NICs
//! (`#![forbid(unsafe_code)]`, `#![no_std]`, zero dependencies).
//!
//! Covers:
//! - [`regs`]: register map and bit definitions.
//! - [`program`]: PHY configuration program interpreter.
//! - [`generated`]: Realtek MAC & PHY microcode/configuration tables
//!   (`RTL8125D_1`, `RTL8125D_2`, `RTL8126_1`, `RTL8126_2`).
//! - [`hw`]: OCP/CSI/EPHY register windows, reset, microcode loading, PHY
//!   setup, autonegotiation, MAC configuration, and interrupt control.
//! - [`ring`]: 32-byte TX/RX descriptor rings and multi-descriptor frame
//!   reassembly.

#![cfg_attr(not(test), no_std)]
#![forbid(unsafe_code)]

extern crate alloc;

pub mod generated;
pub mod hw;
pub mod program;
pub mod regs;
pub mod ring;

#[cfg(test)]
mod tests;

/// Realtek PCI Vendor ID (`0x10ec`).
pub const PCI_VENDOR_REALTEK: u16 = 0x10ec;
/// Realtek RTL8125 / RTL8125B / RTL8125D PCI Device ID (`0x8125`).
pub const PCI_DEVICE_RTL8125: u16 = 0x8125;
/// Killer E3000 / RTL8125 variant PCI Device ID (`0x3000`).
pub const PCI_DEVICE_RTL8125_ALT: u16 = 0x3000;
/// Realtek `RTL8126` 5 `GbE` PCI Device ID (`0x8126`).
pub const PCI_DEVICE_RTL8126: u16 = 0x8126;

/// Link speed decoded from `PHYSTAT`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LinkSpeed {
    Down,
    Mbps10,
    Mbps100,
    Mbps1000,
    Mbps2500,
    Mbps5000,
}

impl LinkSpeed {
    /// Decodes `PHYSTAT` into a [`LinkSpeed`].
    #[must_use]
    pub const fn from_phystat(st: u16) -> Self {
        if st & regs::PHYSTAT_LINK == 0 {
            return Self::Down;
        }
        if st & regs::PHYSTAT_5000MBPS != 0 {
            Self::Mbps5000
        } else if st & regs::PHYSTAT_2500MBPS != 0 {
            Self::Mbps2500
        } else if st & regs::PHYSTAT_1000MBPS != 0 {
            Self::Mbps1000
        } else if st & regs::PHYSTAT_100MBPS != 0 {
            Self::Mbps100
        } else {
            Self::Mbps10
        }
    }

    /// Link speed in Mb/s (0 if down).
    #[must_use]
    pub const fn mbps(self) -> u32 {
        match self {
            Self::Down => 0,
            Self::Mbps10 => 10,
            Self::Mbps100 => 100,
            Self::Mbps1000 => 1000,
            Self::Mbps2500 => 2500,
            Self::Mbps5000 => 5000,
        }
    }
}

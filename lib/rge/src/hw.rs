// SPDX-License-Identifier: BSD-2-Clause
//! Hardware bring-up for Realtek `RTL8125D` and `RTL8126` controllers over
//! [`Regs`]: OCP/CSI/EPHY windows, reset, MAC & PHY microcode loading, PHY
//! configuration, autonegotiation, MAC setup, and interrupt control.

use core::sync::atomic::{Ordering, fence};

use crate::generated;
use crate::program::{self, PhyTarget};
use crate::regs::{self, mii};

/// Controller revision decoded from `TXCFG & TXCFG_HWREV`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MacType {
    R25,
    R25B,
    R25D1,
    R25D2,
    R26_1,
    R26_2,
    R27,
}

impl MacType {
    /// Decodes `TXCFG`'s hardware revision field.
    #[must_use]
    pub const fn of(hwrev: u32) -> Option<Self> {
        Some(match hwrev & regs::TXCFG_HWREV {
            0x6090_0000 => Self::R25,
            0x6410_0000 => Self::R25B,
            0x6490_0000 => Self::R26_1,
            0x64a0_0000 => Self::R26_2,
            0x6880_0000 => Self::R25D1,
            0x6890_0000 => Self::R25D2,
            0x6c90_0000 => Self::R27,
            _ => return None,
        })
    }

    /// Human-readable chip name.
    #[must_use]
    pub const fn name(self) -> &'static str {
        match self {
            Self::R25 => "RTL8125",
            Self::R25B => "RTL8125B",
            Self::R25D1 => "RTL8125D_1",
            Self::R25D2 => "RTL8125D_2",
            Self::R26_1 => "RTL8126_1",
            Self::R26_2 => "RTL8126_2",
            Self::R27 => "RTL8127",
        }
    }

    /// True if full microcode and PHY bring-up is implemented for this revision.
    #[must_use]
    pub const fn supported(self) -> bool {
        matches!(self, Self::R26_1 | Self::R26_2 | Self::R25D1 | Self::R25D2)
    }

    /// True for `RTL8126` 5 `GbE` revisions.
    #[must_use]
    pub const fn is_r26(self) -> bool {
        matches!(self, Self::R26_1 | Self::R26_2)
    }

    /// True for `RTL8125D` 2.5 `GbE` revisions.
    #[must_use]
    pub const fn is_r25d(self) -> bool {
        matches!(self, Self::R25D1 | Self::R25D2)
    }
}

/// Abstract MMIO register access and microsecond delay.
pub trait Regs {
    fn read8(&self, off: usize) -> u8;
    fn read16(&self, off: usize) -> u16;
    fn read32(&self, off: usize) -> u32;
    fn write8(&self, off: usize, v: u8);
    fn write16(&self, off: usize, v: u16);
    fn write32(&self, off: usize, v: u32);
    fn delay_us(&self, us: u32);
}

impl<R: Regs + ?Sized> Regs for &R {
    fn read8(&self, off: usize) -> u8 {
        (**self).read8(off)
    }
    fn read16(&self, off: usize) -> u16 {
        (**self).read16(off)
    }
    fn read32(&self, off: usize) -> u32 {
        (**self).read32(off)
    }
    fn write8(&self, off: usize, v: u8) {
        (**self).write8(off, v);
    }
    fn write16(&self, off: usize, v: u16) {
        (**self).write16(off, v);
    }
    fn write32(&self, off: usize, v: u32) {
        (**self).write32(off, v);
    }
    fn delay_us(&self, us: u32) {
        (**self).delay_us(us);
    }
}

/// Hardware bring-up error.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum HwError {
    ResetTimeout,
    PhyResetTimeout,
}

/// Controller hardware state machine over [`Regs`].
#[derive(Debug)]
pub struct Chip<R> {
    pub regs: R,
    pub mac: MacType,
    pub mcode_version: u64,
    pub rcode_version: u16,
    /// Use per-vector `ISR_V2`/`IMR_V2` interrupt mapping on `RTL8125D`.
    pub use_vectored: bool,
}

#[allow(clippy::cast_possible_truncation)]
impl<R: Regs> Chip<R> {
    /// Creates a new chip handle for revision `mac`.
    pub fn new(regs: R, mac: MacType) -> Self {
        Self {
            regs,
            mac,
            mcode_version: 0,
            rcode_version: 0,
            use_vectored: false,
        }
    }

    fn set8(&self, off: usize, b: u8) {
        self.regs.write8(off, self.regs.read8(off) | b);
    }

    fn clr8(&self, off: usize, b: u8) {
        self.regs.write8(off, self.regs.read8(off) & !b);
    }

    fn clr16(&self, off: usize, b: u16) {
        self.regs.write16(off, self.regs.read16(off) & !b);
    }

    fn clr32(&self, off: usize, b: u32) {
        self.regs.write32(off, self.regs.read32(off) & !b);
    }

    /// Writes a MAC OCP register.
    pub fn write_mac_ocp(&self, reg: u16, val: u16) {
        let cmd = ((u32::from(reg) >> 1) << regs::OCP_ADDR_SHIFT) | u32::from(val) | regs::OCP_BUSY;
        self.regs.write32(regs::MACOCP, cmd);
    }

    /// Reads a MAC OCP register.
    pub fn read_mac_ocp(&self, reg: u16) -> u16 {
        self.regs
            .write32(regs::MACOCP, (u32::from(reg) >> 1) << regs::OCP_ADDR_SHIFT);
        (self.regs.read32(regs::MACOCP) & regs::OCP_DATA_MASK) as u16
    }

    fn mac_set(&self, reg: u16, b: u16) {
        self.write_mac_ocp(reg, self.read_mac_ocp(reg) | b);
    }

    fn mac_clr(&self, reg: u16, b: u16) {
        self.write_mac_ocp(reg, self.read_mac_ocp(reg) & !b);
    }

    fn mac_modify(&self, reg: u16, mask: u16, b: u16) {
        self.write_mac_ocp(reg, (self.read_mac_ocp(reg) & !mask) | b);
    }

    fn wait_after(&self, tries: u32, step_us: u32, mut done: impl FnMut() -> bool) -> bool {
        for _ in 0..tries {
            self.regs.delay_us(step_us);
            if done() {
                return true;
            }
        }
        false
    }

    fn wait_before(&self, tries: u32, step_us: u32, mut done: impl FnMut() -> bool) -> bool {
        for _ in 0..tries {
            if done() {
                return true;
            }
            self.regs.delay_us(step_us);
        }
        false
    }

    /// Writes a PHY OCP register.
    pub fn write_phy_ocp(&self, reg: u16, val: u16) {
        let cmd = ((u32::from(reg) >> 1) << regs::OCP_ADDR_SHIFT) | regs::OCP_BUSY | u32::from(val);
        self.regs.write32(regs::PHYOCP, cmd);
        self.wait_after(20_000, 1, || self.regs.read32(regs::PHYOCP) & regs::OCP_BUSY == 0);
    }

    /// Reads a PHY OCP register.
    pub fn read_phy_ocp(&self, reg: u16) -> u16 {
        self.regs
            .write32(regs::PHYOCP, (u32::from(reg) >> 1) << regs::OCP_ADDR_SHIFT);
        let mut v = 0;
        self.wait_after(20_000, 1, || {
            v = self.regs.read32(regs::PHYOCP);
            v & regs::OCP_BUSY != 0
        });
        (v & regs::OCP_DATA_MASK) as u16
    }

    fn phy_set(&self, reg: u16, b: u16) {
        self.write_phy_ocp(reg, self.read_phy_ocp(reg) | b);
    }

    fn phy_clr(&self, reg: u16, b: u16) {
        self.write_phy_ocp(reg, self.read_phy_ocp(reg) & !b);
    }

    const fn mii_ocp(reg: u16) -> u16 {
        let page = regs::PHYBASE + reg / 8;
        (page << 4) + ((reg % 8) << 1)
    }

    /// Writes standard MII register `reg`.
    pub fn write_mii(&self, reg: u16, val: u16) {
        self.write_phy_ocp(Self::mii_ocp(reg), val);
    }

    /// Reads standard MII register `reg`.
    pub fn read_mii(&self, reg: u16) -> u16 {
        self.read_phy_ocp(Self::mii_ocp(reg))
    }

    /// Writes a `PCIe` config register through the CSI window.
    pub fn write_csi(&self, reg: u32, val: u32) {
        self.regs.write32(regs::CSIDR, val);
        self.regs.write32(
            regs::CSIAR,
            (reg & regs::CSIAR_ADDR_MASK) | (regs::CSIAR_BYTE_EN << regs::CSIAR_BYTE_EN_SHIFT) | regs::CSIAR_BUSY,
        );
        self.wait_after(20_000, 1, || self.regs.read32(regs::CSIAR) & regs::CSIAR_BUSY == 0);
        self.regs.delay_us(20);
    }

    /// Reads a `PCIe` config register through the CSI window.
    pub fn read_csi(&self, reg: u32) -> u32 {
        self.regs.write32(
            regs::CSIAR,
            (reg & regs::CSIAR_ADDR_MASK) | (regs::CSIAR_BYTE_EN << regs::CSIAR_BYTE_EN_SHIFT),
        );
        self.wait_after(20_000, 1, || self.regs.read32(regs::CSIAR) & regs::CSIAR_BUSY != 0);
        self.regs.delay_us(20);
        self.regs.read32(regs::CSIDR)
    }

    fn switch_mcu_ram_page(&self, page: u16) {
        self.mac_modify(0xe446, 0x0003, page);
    }

    /// Stops TX/RX and soft-resets the MAC.
    pub fn reset(&self) -> Result<(), HwError> {
        self.clr32(regs::RXCFG, regs::RXCFG_FILTERS);
        self.set8(regs::PPSW, 0x08);
        self.set8(regs::CMD, regs::CMD_STOPREQ);
        self.regs.delay_us(200);
        let empty = regs::MCUCMD_RXFIFO_EMPTY | regs::MCUCMD_TXFIFO_EMPTY;
        self.wait_after(3000, 50, || self.regs.read8(regs::MCUCMD) & empty == empty);
        if self.mac != MacType::R25 {
            self.wait_after(3000, 50, || self.regs.read16(regs::IM) & 0x0103 == 0x0103);
        }
        let cmd = self.regs.read8(regs::CMD);
        self.regs.write8(regs::CMD, cmd & (regs::CMD_TXENB | regs::CMD_RXENB));
        self.regs.write8(regs::CMD, regs::CMD_RESET);
        if self.wait_after(regs::TIMEOUT, 100, || self.regs.read8(regs::CMD) & regs::CMD_RESET == 0) {
            return Ok(());
        }
        Err(HwError::ResetTimeout)
    }

    fn exit_oob(&self) -> Result<(), HwError> {
        self.write_mac_ocp(0xc0bc, 0x00ff);
        self.reset()?;
        self.clr8(regs::MCUCMD, regs::MCUCMD_IS_OOB);
        self.mac_clr(0xe8de, 0x4000);
        let twi = |this: &Self| {
            this.wait_after(10, 100, || this.regs.read16(regs::TWICMD) & 0x0200 != 0);
        };
        twi(self);
        self.write_mac_ocp(0xc0aa, 0x07d0);
        self.write_mac_ocp(0xc0a6, 0x01b5);
        self.write_mac_ocp(0xc01e, 0x5555);
        twi(self);
        if self.read_mac_ocp(0xd42c) & 0x0100 != 0 {
            self.wait_before(regs::TIMEOUT, 1000, || self.read_phy_ocp(0xa420) & 0x0007 == 2);
            self.mac_clr(0xd42c, 0x0100);
            if self.mac != MacType::R25 {
                self.phy_clr(0xa466, 0x0001);
            }
            self.phy_clr(0xa468, 0x000a);
        }
        Ok(())
    }

    /// Powers the PHY up or down.
    pub fn set_phy_power(&self, on: bool) {
        if on {
            self.set8(regs::PMCH, 0xc0);
            self.write_mii(mii::BMCR, mii::BMCR_AUTOEN);
            self.wait_before(regs::TIMEOUT, 1000, || self.read_phy_ocp(0xa420) & 0x0007 == 3);
        } else {
            self.write_mii(mii::BMCR, mii::BMCR_AUTOEN | mii::BMCR_PDOWN);
            self.clr8(regs::PMCH, 0x80);
            self.clr8(regs::PPSW, 0x40);
        }
    }

    /// Disables ASPM and clock requests.
    pub fn disable_aspm_clkreq(&self) {
        let unlock = self.regs.read8(regs::EECMD) & regs::EECMD_WRITECFG != regs::EECMD_WRITECFG;
        if unlock {
            self.set8(regs::EECMD, regs::EECMD_WRITECFG);
        }
        if self.mac.is_r26() {
            self.clr8(regs::INT_CFG0, 0x08);
        } else {
            self.clr8(regs::CFG2, regs::CFG2_CLKREQ_EN);
        }
        self.clr8(regs::CFG5, regs::CFG5_PME_STS);
        if unlock {
            self.clr8(regs::EECMD, regs::EECMD_WRITECFG);
        }
    }

    fn mac_bps(&self) -> &'static [(u16, u16)] {
        match self.mac {
            MacType::R26_1 => generated::R26_1_MAC_BPS,
            _ => generated::R26_2_MAC_BPS,
        }
    }

    /// Extracts the 64-bit version word from the last 4 entries of a MAC microcode table.
    #[must_use]
    pub fn bin_version(bps: &[(u16, u16)]) -> u64 {
        bps[bps.len().saturating_sub(4)..]
            .iter()
            .fold(0, |v, &(_, x)| (v << 16) | u64::from(x))
    }

    fn mac_config_ext_mcu(&mut self) {
        self.switch_mcu_ram_page(2);
        self.mcode_version = 0;
        for i in (0..8).step_by(2) {
            self.mcode_version = (self.mcode_version << 16) | u64::from(self.read_mac_ocp(0xf9f8 + i));
        }
        self.switch_mcu_ram_page(0);
        let bps = self.mac_bps();
        let version = Self::bin_version(bps);
        if self.mcode_version != version {
            self.switch_mcu_ram_page(0);
            if self.mac == MacType::R26_1 {
                for &(r, v) in bps {
                    self.write_mac_ocp(r, v);
                }
            } else {
                let (first, rest) = bps.split_at(bps.len().min(256));
                for &(r, v) in first {
                    self.write_mac_ocp(r, v);
                }
                self.switch_mcu_ram_page(1);
                for &(r, v) in rest {
                    self.write_mac_ocp(r, v);
                }
            }
        }
        let breakpoints: &[(u16, u16)] = match self.mac {
            MacType::R26_1 => &[
                (0xfc26, 0x8000),
                (0xfc2c, 0x2360),
                (0xfc2e, 0x14a4),
                (0xfc30, 0x415e),
                (0xfc32, 0x41e4),
                (0xfc34, 0x4280),
                (0xfc36, 0x234a),
                (0xfc48, 0x00fc),
            ],
            _ => &[
                (0xfc26, 0x8000),
                (0xfc2c, 0x14a4),
                (0xfc2e, 0x4176),
                (0xfc30, 0x41fc),
                (0xfc32, 0x4298),
                (0xfc3a, 0x234a),
                (0xfc48, 0x023c),
            ],
        };
        for &(r, v) in breakpoints {
            self.write_mac_ocp(r, v);
        }
        self.switch_mcu_ram_page(2);
        let mut v = version;
        for i in (0..8).step_by(2) {
            self.write_mac_ocp(0xf9f8 + 6 - i, v as u16);
            v >>= 16;
        }
        self.switch_mcu_ram_page(0);
    }

    fn mac_config_mcu(&mut self) {
        const PATCH: [u16; 9] = [0xe002, 0xe006, 0x4166, 0x9cf6, 0xc002, 0xb800, 0x14a4, 0xc102, 0xb900];
        const VERSION: [u16; 4] = [0x6938, 0x0a18, 0x0217, 0x0d2a];
        if self.mac == MacType::R25D2 {
            self.mac_config_mcu_d2();
            return;
        }
        for page in 0..3 {
            self.switch_mcu_ram_page(page);
            for (k, &v) in PATCH.iter().enumerate() {
                self.write_mac_ocp(0xf800 + 2 * k as u16, if page == 0 { v } else { 0 });
            }
            for reg in (0xf812..=0xf9f6).step_by(2) {
                self.write_mac_ocp(reg, 0);
            }
            for (k, &v) in VERSION.iter().enumerate() {
                self.write_mac_ocp(0xf9f8 + 2 * k as u16, if page == 2 { v } else { 0 });
            }
        }
        self.write_mac_ocp(0xfc26, 0x8000);
        self.write_mac_ocp(0xfc28, 0x14a2);
        self.write_mac_ocp(0xfc48, 0x0001);
    }

    fn mac_config_mcu_d2(&mut self) {
        const VERSION: [u16; 4] = [0x6938, 0x0a19, 0x030e, 0x0b2f];
        let bps = generated::R25D_2_MAC_BPS;
        for page in 0..3 {
            self.switch_mcu_ram_page(page);
            for &(reg, v) in bps {
                self.write_mac_ocp(reg, if page == 0 { v } else { 0 });
            }
            for reg in (0xf884..=0xf9f6).step_by(2) {
                self.write_mac_ocp(reg, 0);
            }
            for (k, &v) in VERSION.iter().enumerate() {
                self.write_mac_ocp(0xf9f8 + 2 * k as u16, if page == 2 { v } else { 0 });
            }
        }
        self.write_mac_ocp(0xfc26, 0x8000);
        self.write_mac_ocp(0xfc28, 0x2382);
        self.write_mac_ocp(0xfc48, 0x0001);
    }

    fn hw_init(&mut self) {
        self.disable_aspm_clkreq();
        self.clr8(0xf1, 0x80);
        self.mac_clr(0xd40a, 0x0010);
        self.disable_aspm_clkreq();
        self.write_mac_ocp(0xfc48, 0);
        for reg in (0xfc28..0xfc48).step_by(2) {
            self.write_mac_ocp(reg, 0);
        }
        self.regs.delay_us(3000);
        self.write_mac_ocp(0xfc26, 0);
        if self.mac.is_r26() {
            self.mac_config_ext_mcu();
        } else {
            self.mac_config_mcu();
        }
        let v = self.read_csi(0x108);
        self.write_csi(0x108, v | 0x0010_0000);
    }

    /// Masks interrupts and resets the MAC.
    pub fn hw_reset(&self) -> Result<(), HwError> {
        if self.vectored() {
            self.mask();
            let st = self.regs.read32(regs::ISR_V2);
            self.regs.write32(regs::ISR_V2, st);
        }
        self.regs.write32(regs::IMR, 0);
        let isr = self.regs.read32(regs::ISR);
        self.regs.write32(regs::ISR, isr);
        for t in [regs::TIMERINT0, regs::TIMERINT1, regs::TIMERINT2, regs::TIMERINT3] {
            self.regs.write32(t, 0);
        }
        self.reset()
    }

    /// Power-on, OOB exit, MAC microcode load, and reset.
    pub fn chip_init(&mut self) -> Result<(), HwError> {
        self.exit_oob()?;
        self.set_phy_power(true);
        self.hw_init();
        self.hw_reset()
    }

    const fn advertised(&self) -> u16 {
        if self.mac.is_r26() {
            regs::ADV_5000TFDX | regs::ADV_2500TFDX
        } else {
            regs::ADV_2500TFDX
        }
    }

    /// Resets the PHY, loads PHY microcode & config program, and disables EEE.
    pub fn phy_config(&mut self) -> Result<(), HwError> {
        let anar = self.read_mii(mii::ANAR);
        self.write_mii(
            mii::ANAR,
            anar & !(mii::ANAR_TX_FD | mii::ANAR_TX | mii::ANAR_10_FD | mii::ANAR_10),
        );
        let gtcr = self.read_mii(mii::GTCR);
        self.write_mii(mii::GTCR, gtcr & !(mii::GTCR_ADV_1000TFDX | mii::GTCR_ADV_1000THDX));
        self.phy_clr(0xa5d4, self.advertised());
        self.write_mii(mii::BMCR, mii::BMCR_RESET | mii::BMCR_AUTOEN | mii::BMCR_STARTNEG);
        if !self.wait_before(2500, 1000, || self.read_mii(mii::BMCR) & mii::BMCR_RESET == 0) {
            return Err(HwError::PhyResetTimeout);
        }
        self.write_phy_ocp(0xa436, 0x801e);
        self.rcode_version = self.read_phy_ocp(0xa438);
        let config = match self.mac {
            MacType::R26_1 => generated::R26_1_PHY_CONFIG,
            MacType::R25D1 => generated::R25D_1_PHY_CONFIG,
            MacType::R25D2 => generated::R25D_2_PHY_CONFIG,
            _ => generated::R26_2_PHY_CONFIG,
        };
        program::run(config, &mut &*self);
        self.phy_clr(0xa5b4, 0x8000);
        // Disable EEE.
        self.mac_clr(0xe040, 0x0003);
        if self.mac.is_r25d() {
            self.phy_set(0xa432, 0x0010);
        }
        self.phy_clr(0xa5d0, 0x0006);
        self.phy_clr(0xa6d4, 0x0001);
        if self.mac.is_r26() {
            self.phy_clr(0xa6d4, 0x0002);
        }
        self.phy_clr(0xa6d8, 0x0010);
        self.phy_clr(0xa428, 0x0080);
        self.phy_clr(0xa4a2, 0x0200);
        // Disable advanced EEE.
        self.mac_clr(0xe052, 0x0001);
        self.phy_clr(0xa442, 0x3000);
        self.phy_clr(0xa430, 0x8000);
        Ok(())
    }

    /// Starts or ends PHY MCU patch handshake.
    pub fn patch_phy_mcu(&self, on: bool) -> bool {
        if on {
            self.phy_set(0xb820, 0x0010);
        } else {
            self.phy_clr(0xb820, 0x0010);
        }
        self.wait_before(1000, 100, || (self.read_phy_ocp(0xb800) & 0x0040 != 0) == on)
    }

    fn load_phy_mcu(&self, version: u16) {
        if self.rcode_version == version {
            return;
        }
        self.patch_phy_mcu(true);
        match self.mac {
            MacType::R26_1 => {
                let (first, rest) = generated::R26_1_PHY_MCU.split_at(6989);
                for &(r, v) in first {
                    self.write_phy_ocp(r, v);
                }
                self.patch_phy_mcu(false);
                self.patch_phy_mcu(true);
                for &(r, v) in rest {
                    self.write_phy_ocp(r, v);
                }
            }
            MacType::R25D2 => {
                let (first, rest) = generated::R25D_2_PHY_MCU.split_at(1269);
                for &(r, v) in first {
                    self.write_phy_ocp(r, v);
                }
                self.patch_phy_mcu(false);
                self.patch_phy_mcu(true);
                for &(r, v) in rest {
                    self.write_phy_ocp(r, v);
                }
            }
            MacType::R25D1 => {
                let mcu = generated::R25D_1_PHY_MCU;
                let (first, rest) = mcu.split_at(2403);
                let (second, third) = rest.split_at(2528 - 2403);
                for (k, part) in [first, second, third].into_iter().enumerate() {
                    if k > 0 {
                        self.patch_phy_mcu(true);
                    }
                    for &(r, v) in part {
                        self.write_phy_ocp(r, v);
                    }
                    if k < 2 {
                        self.patch_phy_mcu(false);
                    }
                }
            }
            _ => {
                for &(r, v) in generated::R26_2_PHY_MCU {
                    self.write_phy_ocp(r, v);
                }
            }
        }
        self.patch_phy_mcu(false);
        self.write_phy_ocp(0xa436, 0x801e);
        self.write_phy_ocp(0xa438, version);
    }

    /// Programs the station MAC address.
    pub fn set_macaddr(&self, a: [u8; 6]) {
        self.set8(regs::EECMD, regs::EECMD_WRITECFG);
        self.regs
            .write32(regs::MAC0, u32::from_le_bytes([a[0], a[1], a[2], a[3]]));
        self.regs
            .write32(regs::MAC4, u32::from(u16::from_le_bytes([a[4], a[5]])));
        self.clr8(regs::EECMD, regs::EECMD_WRITECFG);
    }

    /// Reads the factory station MAC address from backup registers and writes it back.
    pub fn get_macaddr(&self) -> [u8; 6] {
        let lo = self.regs.read32(regs::ADDR0).to_le_bytes();
        let hi = self.regs.read16(regs::ADDR1).to_le_bytes();
        let a = [lo[0], lo[1], lo[2], lo[3], hi[0], hi[1]];
        self.set_macaddr(a);
        a
    }

    /// True if PHY link is up.
    pub fn link_up(&self) -> bool {
        self.regs.read16(regs::PHYSTAT) & regs::PHYSTAT_LINK != 0
    }

    /// Reads `PHYSTAT`.
    pub fn phystat(&self) -> u16 {
        self.regs.read16(regs::PHYSTAT)
    }

    /// Stops TX/RX, masks interrupts, and resets the controller.
    pub fn stop(&self) -> Result<(), HwError> {
        self.clr32(regs::RXCFG, regs::RXCFG_FILTERS);
        let r = self.hw_reset();
        self.mac_clr(0xc0ac, 0x1f80);
        r
    }

    /// Programs MAC operational registers for RX/TX descriptor rings at physical
    /// addresses `rx` and `tx`.
    #[allow(clippy::too_many_lines)]
    pub fn configure(&self, rx: u64, tx: u64, rx_csum: bool) {
        self.set8(regs::EECMD, regs::EECMD_WRITECFG);
        self.clr8(0xf1, 0x80);
        self.disable_aspm_clkreq();
        self.regs.write16(regs::EEE_TXIDLE_TIMER, regs::JUMBO_MTU + 14 + 32);
        self.regs.write32(regs::RXDESC_ADDR_LO, rx as u32);
        self.regs.write32(regs::RXDESC_ADDR_HI, (rx >> 32) as u32);
        self.regs.write32(regs::TXDESC_ADDR_LO, tx as u32);
        self.regs.write32(regs::TXDESC_ADDR_HI, (tx >> 32) as u32);
        let (r26, r25d) = (self.mac.is_r26(), self.mac.is_r25d());
        let rxcfg = if r25d {
            regs::RXCFG_CONFIG_8125D
        } else {
            regs::RXCFG_CONFIG_8126
        };
        self.regs.write32(regs::RXCFG, rxcfg);
        self.regs.write32(regs::TXCFG, regs::TXCFG_CONFIG);
        let v = self.read_csi(0x70c) & !0x3f00_0000;
        self.write_csi(0x70c, v | 0x2700_0000);
        if r26 {
            let v = self.read_csi(0x890) & !0x0000_0001;
            self.write_csi(0x890, v);
        } else if !r25d {
            self.regs.write16(0x0382, 0x221b);
        }
        self.regs.write8(regs::RSS_CTRL, 0);
        let v = self.regs.read16(regs::RXQUEUE_CTRL) & !0x001c;
        self.regs.write16(regs::RXQUEUE_CTRL, v);
        self.clr8(regs::CFG1, regs::CFG1_SPEED_DOWN);
        self.write_mac_ocp(0xc140, 0xffff);
        self.write_mac_ocp(0xc142, 0xffff);
        self.mac_set(0xeb58, 0x0001);
        if r26 {
            self.clr8(0xd8, 0x02);
        }
        self.mac_modify(0xe614, 0x0700, 0x0300);
        self.mac_modify(0xe63e, 0x0c00, 0);
        self.mac_modify(0xe63e, 0x0030, 0x0020);
        self.mac_clr(0xc0b4, 0x0001);
        self.mac_set(0xc0b4, 0x0001);
        self.mac_set(0xc0b4, 0x000c);
        self.mac_modify(0xeb6a, 0x00ff, 0x0033);
        self.mac_modify(0xeb50, 0x03e0, 0x0040);
        self.mac_clr(0xe056, 0x00f0);
        self.regs.write8(regs::TDFNR, 0x10);
        self.mac_clr(0xe040, 0x1000);
        self.mac_modify(0xea1c, 0x0003, 0x0001);
        self.write_mac_ocp(0xe0c0, if r25d { 0x4403 } else { 0x4000 });
        self.mac_set(0xe052, 0x0060);
        self.mac_clr(0xe052, 0x0088);
        self.mac_modify(0xd430, 0x0fff, 0x045f);
        self.set8(regs::DLLPR, regs::DLLPR_PFM_EN | regs::DLLPR_TX_10M_PS_EN);
        if !r25d {
            self.mac_clr(0xe080, 0x0002);
        }
        self.mac_clr(0xea1c, if r26 { 0x0304 } else { 0x0004 });
        self.mac_set(0xeb54, 0x0001);
        self.regs.delay_us(1);
        self.mac_clr(0xeb54, 0x0001);
        self.clr16(0x1880, 0x0030);
        self.clr8(regs::INT_CFG0, regs::INT_CFG0_EN);
        for t in [regs::TIMERINT0, regs::TIMERINT1, regs::TIMERINT2, regs::TIMERINT3] {
            self.regs.write32(t, 0);
        }
        for i in 0..if r26 { 32 } else { 64 } {
            self.regs.write32(regs::INTMITI + 4 * i, 0);
        }
        if self.vectored() {
            let v = (self.regs.read8(regs::INT_CFG0)
                & !(regs::INT_CFG0_TIMEOUT_BYPASS
                    | regs::INT_CFG0_MITIGATION_BYPASS
                    | regs::INT_CFG0_MSIX_ENTRY_NUM_MODE))
                | regs::INT_CFG0_EN;
            self.regs.write8(regs::INT_CFG0, v);
            self.regs.write16(regs::INT_CFG1, 0);
            self.regs.write32(regs::INTMITI, regs::INTMITI_R25D);
        }
        if r26 {
            self.clr8(
                regs::INT_CFG0,
                regs::INT_CFG0_TIMEOUT_BYPASS | regs::INT_CFG0_RDU_BYPASS_8126 | regs::INT_CFG0_MITIGATION_BYPASS,
            );
            self.regs.write16(regs::INT_CFG1, 0);
        }
        self.mac_set(0xc0ac, 0x1f80);
        self.write_mac_ocp(0xe098, 0xc302);
        self.mac_clr(0xe032, 0x0003);
        let v = self.read_csi(0x98) & !0x0000_ff00;
        self.write_csi(0x98, v);
        if r25d {
            self.mac_modify(0xe092, 0x00ff, 0x0008);
        } else {
            self.mac_clr(0xe092, 0x00ff);
        }
        self.clr32(regs::RXCFG, regs::RXCFG_VLANSTRIP);
        let c = self.regs.read16(regs::CPLUSCMD);
        let c = if rx_csum {
            c | regs::CPLUSCMD_RXCSUM
        } else {
            c & !regs::CPLUSCMD_RXCSUM
        };
        self.regs.write16(regs::CPLUSCMD, c);
        let _ = self.regs.read16(regs::CPLUSCMD);
        self.regs.write16(regs::RXMAXSIZE, regs::JUMBO_FRAMELEN);
        self.clr8(regs::PPSW, 0x08);
        self.regs.delay_us(2000);
    }

    /// Sets the RX filter (unicast, broadcast, multicast hash, optional promiscuous).
    pub fn set_filter(&self, promisc: bool, hash: [u32; 2]) {
        let mut rx = self.regs.read32(regs::RXCFG) & !(regs::RXCFG_ALLPHYS | regs::RXCFG_MULTI);
        rx |= regs::RXCFG_INDIV | regs::RXCFG_BROAD | regs::RXCFG_MULTI;
        if promisc {
            rx |= regs::RXCFG_ALLPHYS;
        }
        self.regs.write32(regs::RXCFG, rx);
        self.regs.write32(regs::MAR0, hash[1].swap_bytes());
        self.regs.write32(regs::MAR4, hash[0].swap_bytes());
    }

    /// Advertises all speeds and restarts PHY autonegotiation.
    pub fn autoneg(&self) {
        self.phy_clr(0xa428, 0x0200);
        self.phy_clr(0xa5ea, 0x0001);
        if self.mac.is_r26() {
            self.phy_clr(0xa5ea, 0x0007);
        }
        let speeds = self.advertised();
        let adv = (self.read_phy_ocp(0xa5d4) & !speeds) | speeds;
        let anar = mii::ANAR_TX_FD | mii::ANAR_TX | mii::ANAR_10_FD | mii::ANAR_10;
        self.write_mii(mii::ANAR, anar | mii::ANAR_PAUSE_ASYM | mii::ANAR_PAUSE_SYM);
        self.write_mii(mii::GTCR, mii::GTCR_ADV_1000TFDX | mii::GTCR_ADV_1000THDX);
        self.write_phy_ocp(0xa5d4, adv);
        self.write_mii(mii::BMCR, mii::BMCR_RESET | mii::BMCR_AUTOEN | mii::BMCR_STARTNEG);
    }

    /// Enables TX/RX, restarts autonegotiation, and unmasks interrupts.
    pub fn start(&self) {
        self.disable_aspm_clkreq();
        self.clr8(regs::EECMD, regs::EECMD_WRITECFG);
        self.regs.delay_us(10);
        self.autoneg();
        self.regs.write8(regs::CMD, regs::CMD_TXENB | regs::CMD_RXENB);
        self.regs.write16(regs::IM, 0);
        self.regs.write32(regs::TIMERINT0, 0);
        self.unmask();
    }

    /// True if using the per-vector interrupt mapping on `RTL8125D`.
    #[must_use]
    pub const fn vectored(&self) -> bool {
        self.mac.is_r25d() && self.use_vectored
    }

    /// True if the device still responds on `PCIe` (not `0xffff_ffff`).
    pub fn responding(&self) -> bool {
        self.regs.read32(regs::TXCFG) != u32::MAX
    }

    /// Masks controller interrupts.
    pub fn mask(&self) {
        if self.vectored() {
            self.regs.write32(regs::IMR_V2_CLEAR, u32::MAX);
            self.regs.write32(regs::IMR_V4_L2_CLEAR, u32::MAX);
        } else {
            self.regs.write32(regs::IMR, 0);
        }
    }

    /// Unmasks controller interrupts.
    pub fn unmask(&self) {
        if self.vectored() {
            self.regs.write32(regs::IMR_V2_SET, regs::V5_INTRS);
        } else {
            self.regs.write32(regs::IMR, regs::INTRS);
        }
    }

    /// Reads and acknowledges pending interrupts.
    pub fn ack(&self) -> u32 {
        if self.vectored() {
            let st = self.regs.read32(regs::ISR_V2);
            if st == u32::MAX {
                return st;
            }
            if st != 0 {
                self.regs.write32(regs::ISR_V2, st);
            }
            return v5_status(st);
        }
        let st = self.regs.read32(regs::ISR);
        if st != 0 {
            self.regs.write32(regs::ISR, st);
        }
        st
    }

    /// Rings the TX doorbell (`TXSTART`).
    pub fn kick_tx(&self) {
        fence(Ordering::SeqCst);
        self.regs.write16(regs::TXSTART, regs::TXSTART_START);
    }
}

impl<R: Regs> PhyTarget for &Chip<R> {
    fn read_phy_ocp(&mut self, reg: u16) -> u16 {
        Chip::read_phy_ocp(self, reg)
    }
    fn write_phy_ocp(&mut self, reg: u16, val: u16) {
        Chip::write_phy_ocp(self, reg, val);
    }
    fn patch_phy_mcu(&mut self, on: bool) {
        Chip::patch_phy_mcu(self, on);
    }
    fn load_phy_mcu(&mut self, version: u16) {
        Chip::load_phy_mcu(self, version);
    }
}

/// Maps `RTL8125D` per-vector `ISR_V2` status bits to single-vector `ISR` bits.
#[must_use]
pub const fn v5_status(st: u32) -> u32 {
    let mut out = 0;
    if st & regs::V5_RXQ0 != 0 {
        out |= regs::ISR_RX_OK;
    }
    if st & regs::V5_TXQ0 != 0 {
        out |= regs::ISR_TX_OK;
    }
    if st & regs::V5_LINKCHG != 0 {
        out |= regs::ISR_LINKCHG;
    }
    out
}

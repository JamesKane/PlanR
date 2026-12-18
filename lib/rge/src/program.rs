// SPDX-License-Identifier: BSD-2-Clause
//! Realtek PHY register program interpreter ([`crate::generated`]).

/// One step of a PHY configuration program.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Op {
    /// Writes a PHY OCP register.
    Write(u16, u16),
    /// Sets bits of a PHY OCP register.
    Set(u16, u16),
    /// Clears bits of a PHY OCP register.
    Clear(u16, u16),
    /// Clears the mask, then sets the bits.
    Modify(u16, u16, u16),
    /// Starts (`true`) or ends patching the PHY's microcontroller.
    PatchMcu(bool),
    /// Loads the PHY microcode, unless the PHY already runs this version.
    LoadMcu(u16),
}

/// Target hardware for replaying a PHY register program.
pub trait PhyTarget {
    fn read_phy_ocp(&mut self, reg: u16) -> u16;
    fn write_phy_ocp(&mut self, reg: u16, val: u16);
    fn patch_phy_mcu(&mut self, on: bool);
    fn load_phy_mcu(&mut self, version: u16);
}

/// Replays `ops` on `target`.
pub fn run(ops: &[Op], target: &mut impl PhyTarget) {
    for &op in ops {
        match op {
            Op::Write(reg, val) => target.write_phy_ocp(reg, val),
            Op::Set(reg, bits) => {
                let cur = target.read_phy_ocp(reg);
                target.write_phy_ocp(reg, cur | bits);
            }
            Op::Clear(reg, bits) => {
                let cur = target.read_phy_ocp(reg);
                target.write_phy_ocp(reg, cur & !bits);
            }
            Op::Modify(reg, mask, bits) => {
                let cur = target.read_phy_ocp(reg);
                target.write_phy_ocp(reg, (cur & !mask) | bits);
            }
            Op::PatchMcu(on) => target.patch_phy_mcu(on),
            Op::LoadMcu(ver) => target.load_phy_mcu(ver),
        }
    }
}

// SPDX-License-Identifier: BSD-2-Clause
//! Host unit tests modeling `RTL8125D_1` (X870E) and `RTL8126_2` (Orange Pi 6 Plus)
//! register protocols and TX/RX descriptor rings.

#![allow(clippy::cast_possible_truncation)]

use alloc::collections::BTreeMap;
use alloc::vec::Vec;
use core::cell::RefCell;

use crate::LinkSpeed;
use crate::generated;
use crate::hw::{Chip, MacType, Regs};
use crate::regs::{self, mii};
use crate::ring::{self, Assembled, Assembler, AtomicBarriers, DESCS, RxRing, SLOT, TxRing, WORDS, Words};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Ev {
    Mac(u16, u16),
    Phy(u16, u16),
    Csi(u32, u32),
}

#[derive(Default)]
struct State {
    bytes: BTreeMap<usize, u8>,
    mac: BTreeMap<u16, u16>,
    phy: BTreeMap<u16, u16>,
    ind: BTreeMap<u16, u16>,
    ind_addr: u16,
    csi: BTreeMap<u32, u32>,
    mac_latch: u16,
    phy_latch: u16,
    csi_latch: u32,
    log: Vec<Ev>,
    resets: u32,
}

#[derive(Default)]
struct Model(RefCell<State>);

impl State {
    fn get(&self, off: usize, n: usize) -> u32 {
        (0..n).fold(0, |v, i| {
            v | (u32::from(self.bytes.get(&(off + i)).copied().unwrap_or(0)) << (8 * i))
        })
    }

    fn put(&mut self, off: usize, n: usize, v: u32) {
        for (i, b) in v.to_le_bytes().into_iter().take(n).enumerate() {
            self.bytes.insert(off + i, b);
        }
    }

    fn phy_read(&self, reg: u16) -> u16 {
        match reg {
            0xa420 => 3,
            0xb800 => {
                if self.phy.get(&0xb820).copied().unwrap_or(0) & 0x10 != 0 {
                    0x40
                } else {
                    0
                }
            }
            0xa438 => self.ind.get(&self.ind_addr).copied().unwrap_or(0),
            r => self.phy.get(&r).copied().unwrap_or(0),
        }
    }

    fn phy_write(&mut self, reg: u16, val: u16) {
        self.log.push(Ev::Phy(reg, val));
        match reg {
            0xa436 => self.ind_addr = val,
            0xa438 => {
                self.ind.insert(self.ind_addr, val);
                self.ind_addr = self.ind_addr.wrapping_add(1);
            }
            0xa400 => {
                self.phy.insert(reg, val & !mii::BMCR_RESET);
            }
            r => {
                self.phy.insert(r, val);
            }
        }
    }
}

impl Regs for Model {
    fn read8(&self, off: usize) -> u8 {
        let s = self.0.borrow();
        match off {
            regs::MCUCMD => regs::MCUCMD_RXFIFO_EMPTY | regs::MCUCMD_TXFIFO_EMPTY,
            _ => s.get(off, 1) as u8,
        }
    }

    fn read16(&self, off: usize) -> u16 {
        let s = self.0.borrow();
        match off {
            regs::IM => 0x0103,
            regs::TWICMD => 0x0200,
            _ => s.get(off, 2) as u16,
        }
    }

    fn read32(&self, off: usize) -> u32 {
        let s = self.0.borrow();
        match off {
            regs::MACOCP => u32::from(s.mac.get(&s.mac_latch).copied().unwrap_or(0)),
            regs::PHYOCP => regs::OCP_BUSY | u32::from(s.phy_read(s.phy_latch)),
            regs::CSIAR => regs::CSIAR_BUSY,
            regs::CSIDR => s.csi.get(&s.csi_latch).copied().unwrap_or(0),
            _ => s.get(off, 4),
        }
    }

    fn write8(&self, off: usize, v: u8) {
        let mut s = self.0.borrow_mut();
        if off == regs::CMD && v & regs::CMD_RESET != 0 {
            s.resets += 1;
        }
        let v = if off == regs::CMD { v & !regs::CMD_RESET } else { v };
        s.put(off, 1, u32::from(v));
    }

    fn write16(&self, off: usize, v: u16) {
        self.0.borrow_mut().put(off, 2, u32::from(v));
    }

    fn write32(&self, off: usize, v: u32) {
        let mut s = self.0.borrow_mut();
        let addr = (((v >> regs::OCP_ADDR_SHIFT) & 0x7fff) << 1) as u16;
        match off {
            regs::MACOCP if v & regs::OCP_BUSY != 0 => {
                s.mac.insert(addr, v as u16);
                s.log.push(Ev::Mac(addr, v as u16));
            }
            regs::MACOCP => s.mac_latch = addr,
            regs::PHYOCP if v & regs::OCP_BUSY != 0 => s.phy_write(addr, v as u16),
            regs::PHYOCP => s.phy_latch = addr,
            regs::CSIAR => {
                let reg = v & regs::CSIAR_ADDR_MASK;
                if v & regs::CSIAR_BUSY != 0 {
                    let d = s.get(regs::CSIDR, 4);
                    s.csi.insert(reg, d);
                    s.log.push(Ev::Csi(reg, d));
                } else {
                    s.csi_latch = reg;
                }
            }
            _ => s.put(off, 4, v),
        }
    }

    fn delay_us(&self, _: u32) {}
}

struct FakeWords(RefCell<Vec<u32>>);

impl FakeWords {
    fn new() -> Self {
        Self(RefCell::new(alloc::vec![0u32; DESCS * WORDS]))
    }
}

impl Words for FakeWords {
    fn get(&self, d: usize, w: usize) -> u32 {
        self.0.borrow()[d * WORDS + w]
    }
    fn set(&self, d: usize, w: usize, v: u32) {
        self.0.borrow_mut()[d * WORDS + w] = v;
    }
}

#[test]
fn identifies_x870e_and_opi6p_revisions() {
    assert_eq!(MacType::of(0x6880_0000), Some(MacType::R25D1));
    assert_eq!(MacType::of(0x6880_0000).unwrap().name(), "RTL8125D_1");
    assert_eq!(MacType::of(0x64a0_0000), Some(MacType::R26_2));
    assert_eq!(MacType::of(0x64a0_0000).unwrap().name(), "RTL8126_2");
    assert!(MacType::R25D1.supported() && MacType::R26_2.supported());
    assert_eq!(
        LinkSpeed::from_phystat(regs::PHYSTAT_LINK | regs::PHYSTAT_2500MBPS).mbps(),
        2500
    );
    assert_eq!(
        LinkSpeed::from_phystat(regs::PHYSTAT_LINK | regs::PHYSTAT_5000MBPS).mbps(),
        5000
    );
    assert_eq!(LinkSpeed::from_phystat(0), LinkSpeed::Down);
}

#[test]
fn bringup_rtl8125d_1_x870e() {
    let mut chip = Chip::new(Model::default(), MacType::R25D1);
    chip.regs.0.borrow_mut().put(regs::ADDR0, 4, 0x4433_2211);
    chip.regs.0.borrow_mut().put(regs::ADDR1, 2, 0x6655);
    chip.chip_init().unwrap();
    let mac = chip.get_macaddr();
    assert_eq!(mac, [0x11, 0x22, 0x33, 0x44, 0x55, 0x66]);
    chip.phy_config().unwrap();
    chip.configure(0x1000_0000, 0x2000_0000, false);
    chip.set_filter(false, [0xffff_ffff, 0xffff_ffff]);
    chip.start();
    assert_eq!(chip.regs.read32(regs::RXDESC_ADDR_LO), 0x1000_0000);
    assert_eq!(chip.regs.read32(regs::TXDESC_ADDR_LO), 0x2000_0000);
    assert_eq!(chip.regs.read8(regs::CMD), regs::CMD_TXENB | regs::CMD_RXENB);
    assert_eq!(chip.regs.read32(regs::IMR), regs::INTRS);
}

#[test]
fn bringup_rtl8126_2_opi6p() {
    let mut chip = Chip::new(Model::default(), MacType::R26_2);
    chip.chip_init().unwrap();
    let written: Vec<(u16, u16)> = chip
        .regs
        .0
        .borrow()
        .log
        .iter()
        .filter_map(|e| match *e {
            Ev::Mac(r, v) if (0xf800..0xfa00).contains(&r) => Some((r, v)),
            _ => None,
        })
        .collect();
    assert_eq!(&written[..generated::R26_2_MAC_BPS.len()], generated::R26_2_MAC_BPS);
    chip.phy_config().unwrap();
    chip.configure(0x3000_0000, 0x4000_0000, false);
    chip.set_filter(false, [0xffff_ffff, 0xffff_ffff]);
    chip.start();
    assert_eq!(chip.regs.read32(regs::RXCFG) & 0xffff_ff00, regs::RXCFG_CONFIG_8126);
    assert_eq!(chip.regs.read8(regs::CMD), regs::CMD_TXENB | regs::CMD_RXENB);
}

#[test]
fn tx_and_rx_rings_round_trip() {
    let mem = FakeWords::new();
    let b = AtomicBarriers;
    let mut tx = TxRing::new();
    tx.init(&mem);
    assert_eq!(tx.free(), DESCS - 1);
    let idx = tx.push(&mem, &b, &[(0x1_0000, 64)]).unwrap();
    assert_eq!(idx, 0);
    assert_eq!(tx.in_flight(), 1);
    assert_eq!(tx.reap(&mem, &b), None);
    // Simulate NIC clearing OWN bit.
    let cmd = mem.get(0, ring::tx::CMDSTS);
    mem.set(0, ring::tx::CMDSTS, cmd & !ring::tx::OWN);
    assert_eq!(tx.reap(&mem, &b), Some((0, true)));
    assert_eq!(tx.in_flight(), 0);

    let rx_mem = FakeWords::new();
    let mut rx = RxRing::new();
    rx.fill(&rx_mem, &b, |i| 0x2000_0000 + (i * SLOT) as u64);
    assert!(rx.ready(&rx_mem).is_none());
    // Simulate NIC returning a 64-byte frame (60 payload + 4 CRC).
    rx_mem.set(0, ring::rx::CMDSTS, ring::rx::SOF | ring::rx::EOF | 64);
    let piece = rx.take(&rx_mem, &b).unwrap();
    assert_eq!(piece.slot, 0);
    assert_eq!(piece.len, 64);
    let mut asm = Assembler::default();
    let payload = alloc::vec![0xabu8; 64];
    match asm.add(&piece, &payload) {
        Assembled::Frame(f) => assert_eq!(f.len(), 60),
        other => panic!("expected frame, got {other:?}"),
    }
}

// SPDX-License-Identifier: BSD-2-Clause
//! Realtek `RTL8125`/`RTL8126` 32-byte TX and RX descriptor rings and frame
//! reassembly (`#![forbid(unsafe_code)]`).

use alloc::collections::VecDeque;
use alloc::vec::Vec;
use core::sync::atomic::{Ordering, fence};

/// Descriptors in each ring (32 bytes each -> 32 KiB per ring).
pub const DESCS: usize = 1024;
/// 32-bit words per descriptor.
pub const WORDS: usize = 8;
/// Receive/transmit slot buffer size in bytes.
pub const SLOT: usize = 2048;
/// Maximum DMA segments per transmitted frame.
pub const TX_SEGS: usize = 32;
/// Minimum Ethernet payload+header length (controller does NOT pad short frames).
pub const MIN_FRAME: usize = 60;
/// Trailing Ethernet FCS/CRC bytes stripped on receive.
pub const CRC_LEN: usize = 4;

/// TX descriptor constants.
pub mod tx {
    pub const OWN: u32 = 0x8000_0000;
    pub const EOR: u32 = 0x4000_0000;
    pub const SOF: u32 = 0x2000_0000;
    pub const EOF: u32 = 0x1000_0000;
    pub const TXERR: u32 = 0x0080_0000;

    pub const CMDSTS: usize = 0;
    pub const EXTSTS: usize = 1;
    pub const ADDR: usize = 2;
}

/// RX descriptor constants.
pub mod rx {
    pub const OWN: u32 = 0x8000_0000;
    pub const EOR: u32 = 0x4000_0000;
    pub const SOF: u32 = 0x0200_0000;
    pub const EOF: u32 = 0x0100_0000;
    pub const RXERRSUM: u32 = 0x0010_0000;
    pub const FRAGLEN: u32 = 0x0000_3fff;

    pub const ADDR: usize = 4;
    pub const EXTSTS: usize = 6;
    pub const CMDSTS: usize = 7;
}

/// Word-level access to a descriptor ring in DMA memory or host test memory.
pub trait Words {
    fn get(&self, d: usize, w: usize) -> u32;
    fn set(&self, d: usize, w: usize, v: u32);
}

/// Memory-ordering barriers for descriptor ownership hand-off.
pub trait Barriers {
    fn write(&self);
    fn read(&self);
}

/// Portable atomic fence barriers.
#[derive(Clone, Copy, Debug, Default)]
pub struct AtomicBarriers;

impl Barriers for AtomicBarriers {
    fn write(&self) {
        fence(Ordering::Release);
    }
    fn read(&self) {
        fence(Ordering::Acquire);
    }
}

/// One received descriptor fragment.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RxPiece {
    pub slot: usize,
    pub len: usize,
    pub first: bool,
    pub last: bool,
    pub error: bool,
    pub ext: u32,
}

/// Receive ring state.
#[derive(Debug, Default)]
pub struct RxRing {
    next: usize,
}

impl RxRing {
    #[must_use]
    pub const fn new() -> Self {
        Self { next: 0 }
    }

    /// Hands descriptor `d` (with physical buffer address `bus`) back to the NIC.
    pub fn post(m: &impl Words, b: &impl Barriers, d: usize, bus: u64) {
        #[allow(clippy::cast_possible_truncation)]
        {
            m.set(d, rx::ADDR, bus as u32);
            m.set(d, rx::ADDR + 1, (bus >> 32) as u32);
        }
        m.set(d, rx::EXTSTS, 0);
        let eor = if d == DESCS - 1 { rx::EOR } else { 0 };
        #[allow(clippy::cast_possible_truncation)]
        let len = SLOT as u32;
        b.write();
        m.set(d, rx::CMDSTS, len | eor | rx::OWN);
    }

    /// Posts all [`DESCS`] descriptors.
    pub fn fill(&mut self, m: &impl Words, b: &impl Barriers, bus: impl Fn(usize) -> u64) {
        self.next = 0;
        for d in 0..DESCS {
            Self::post(m, b, d, bus(d));
        }
    }

    /// Returns the head descriptor index if the NIC has returned it.
    pub fn ready(&self, m: &impl Words) -> Option<usize> {
        (m.get(self.next, rx::CMDSTS) & rx::OWN == 0).then_some(self.next)
    }

    /// Takes the next completed RX descriptor, if any.
    pub fn take(&mut self, m: &impl Words, b: &impl Barriers) -> Option<RxPiece> {
        let d = self.next;
        let cmd = m.get(d, rx::CMDSTS);
        if cmd & rx::OWN != 0 {
            return None;
        }
        b.read();
        self.next = (d + 1) % DESCS;
        let len = (cmd & rx::FRAGLEN) as usize;
        Some(RxPiece {
            slot: d,
            len: len.min(SLOT),
            first: cmd & rx::SOF != 0,
            last: cmd & rx::EOF != 0,
            error: cmd & rx::RXERRSUM != 0 || len > SLOT,
            ext: m.get(d, rx::EXTSTS),
        })
    }
}

/// Reassembles multi-descriptor Ethernet frames and strips the 4-byte FCS.
#[derive(Debug, Default)]
pub struct Assembler {
    partial: Option<(Vec<u8>, bool)>,
}

/// Result of feeding one [`RxPiece`] into [`Assembler`].
#[derive(Debug, PartialEq, Eq)]
pub enum Assembled {
    More,
    Frame(Vec<u8>),
    Dropped,
}

impl Assembler {
    pub fn add(&mut self, p: &RxPiece, data: &[u8]) -> Assembled {
        let mut dropped = false;
        if p.first {
            dropped = self.partial.take().is_some();
            self.partial = Some((Vec::with_capacity(p.len), false));
        }
        let Some((buf, bad)) = &mut self.partial else {
            return Assembled::Dropped;
        };
        buf.extend_from_slice(data);
        *bad |= p.error;
        if !p.last {
            return if dropped { Assembled::Dropped } else { Assembled::More };
        }
        let (mut buf, bad) = self.partial.take().unwrap_or_default();
        if bad || buf.len() < CRC_LEN {
            return Assembled::Dropped;
        }
        buf.truncate(buf.len() - CRC_LEN);
        Assembled::Frame(buf)
    }

    pub fn clear(&mut self) {
        self.partial = None;
    }
}

/// Transmit ring state.
#[derive(Debug, Default)]
pub struct TxRing {
    next: usize,
    used: usize,
    in_flight: VecDeque<(usize, usize)>,
}

/// Error returned by [`TxRing::push`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TxFull {
    Full,
    BadShape,
}

impl TxRing {
    #[must_use]
    pub const fn new() -> Self {
        Self {
            next: 0,
            used: 0,
            in_flight: VecDeque::new(),
        }
    }

    /// Initializes the TX descriptor ring.
    pub fn init(&mut self, m: &impl Words) {
        for d in 0..DESCS {
            for w in 0..WORDS {
                m.set(d, w, 0);
            }
        }
        m.set(DESCS - 1, tx::CMDSTS, tx::EOR);
        self.next = 0;
        self.used = 0;
        self.in_flight.clear();
    }

    /// Free descriptors remaining (leaving 1 sentinel slot unused).
    #[must_use]
    pub fn free(&self) -> usize {
        DESCS - 1 - self.used
    }

    /// Next descriptor index to be allocated.
    #[must_use]
    pub fn next(&self) -> usize {
        self.next
    }

    /// Number of frames currently in flight.
    #[must_use]
    pub fn in_flight(&self) -> usize {
        self.in_flight.len()
    }

    /// Index of the oldest in-flight frame's first descriptor, if any.
    #[must_use]
    pub fn oldest(&self) -> Option<usize> {
        self.in_flight.front().map(|f| f.0)
    }

    /// Enqueues a frame of `(phys, len)` segments, handing the first descriptor
    /// to the hardware last.
    pub fn push(&mut self, m: &impl Words, b: &impl Barriers, segs: &[(u64, u32)]) -> Result<usize, TxFull> {
        if segs.is_empty() || segs.len() > TX_SEGS {
            return Err(TxFull::BadShape);
        }
        if segs.len() > self.free() {
            return Err(TxFull::Full);
        }
        let first = self.next;
        let n = segs.len();
        let write = |d: usize, (bus, len): (u64, u32), cmd: u32| {
            #[allow(clippy::cast_possible_truncation)]
            {
                m.set(d, tx::ADDR, bus as u32);
                m.set(d, tx::ADDR + 1, (bus >> 32) as u32);
            }
            m.set(d, tx::EXTSTS, 0);
            let eor = if d == DESCS - 1 { tx::EOR } else { 0 };
            b.write();
            m.set(d, tx::CMDSTS, cmd | eor | (len & 0xffff));
        };
        let mut last = first;
        for (k, &seg) in segs.iter().enumerate().skip(1) {
            last = (first + k) % DESCS;
            let eof = if k == n - 1 { tx::EOF } else { 0 };
            write(last, seg, tx::OWN | eof);
        }
        let eof = if n == 1 { tx::EOF } else { 0 };
        write(first, segs[0], tx::SOF | eof);
        b.write();
        let cmd = m.get(first, tx::CMDSTS);
        m.set(first, tx::CMDSTS, cmd | tx::OWN);
        self.next = (first + n) % DESCS;
        self.used += n;
        self.in_flight.push_back((first, last));
        Ok(first)
    }

    /// Reaps the oldest completed TX frame, returning `(first_desc, ok)`.
    pub fn reap(&mut self, m: &impl Words, b: &impl Barriers) -> Option<(usize, bool)> {
        let &(first, last) = self.in_flight.front()?;
        let cmd = m.get(last, tx::CMDSTS);
        if cmd & tx::OWN != 0 {
            return None;
        }
        b.read();
        self.in_flight.pop_front();
        let n = (last + DESCS - first) % DESCS + 1;
        self.used -= n;
        Some((first, cmd & tx::TXERR == 0))
    }
}

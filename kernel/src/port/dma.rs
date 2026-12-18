//! DMA broker and vetted kernel MMIO windows ([DRIVER-MODEL.md §4.7]).
//!
//! Leaf drivers (`#![forbid(unsafe_code)]`) access device registers exclusively
//! through [`KernelMmio`] (implementing [`regs::MmioSpace`]) and allocate
//! page-aligned DMA memory through [`DmaBuf`]. Every grant is tracked in the
//! device manager's verifier ledger and released on drop.

use core::sync::atomic::{Ordering, fence};

use bootinfo::phys_to_virt;
use devtree::DeviceId;
use regs::{MmioSpace, RegError, check_access};

use crate::arch;
use crate::port::devmgr;
use crate::port::error::{ENOMEM, Result};
use crate::port::mm::{self, MapKind};

/// Vetted kernel MMIO window implementing [`regs::MmioSpace`].
#[derive(Debug)]
pub(crate) struct KernelMmio {
    va: u64,
    len: usize,
    owner: Option<DeviceId>,
}

impl KernelMmio {
    /// Maps physical MMIO region `[phys, phys + len)` as uncached `Device`
    /// memory and records the grant for `owner` in the verifier ledger.
    #[allow(dead_code)]
    pub(crate) fn map(owner: Option<DeviceId>, phys: u64, len: usize) -> Result<Self> {
        if len == 0 {
            return Err("zero-length mmio mapping".into());
        }
        let va = mm::map_phys(phys, len as u64, MapKind::Device).ok_or("mmio map failed")?;
        if let Some(id) = owner {
            devmgr::ledger_add_mmio(id);
        }
        Ok(Self { va, len, owner })
    }

    /// Creates a sub-window inside an existing mapped MMIO region (e.g. a
    /// PCI capability inside a BAR), without double-counting the ledger.
    #[allow(dead_code)]
    pub(crate) fn sub(&self, offset: usize, len: usize) -> Result<Self> {
        let end = offset.checked_add(len).ok_or("mmio sub-window overflow")?;
        if end > self.len {
            return Err("mmio sub-window out of bounds".into());
        }
        Ok(Self {
            va: self.va + offset as u64,
            len,
            owner: None,
        })
    }

    /// Base virtual address of this mapped window.
    #[allow(dead_code)]
    pub(crate) fn va(&self) -> u64 {
        self.va
    }
}

impl Drop for KernelMmio {
    fn drop(&mut self) {
        if let Some(id) = self.owner {
            devmgr::ledger_sub_mmio(id);
        }
    }
}

impl MmioSpace for KernelMmio {
    fn len(&self) -> usize {
        self.len
    }

    fn read8(&self, offset: usize) -> core::result::Result<u8, RegError> {
        check_access(offset, 1, self.len)?;
        // SAFETY: `offset` is bounds-checked within our mapped Device MMIO window.
        let v = unsafe { ((self.va + offset as u64) as *const u8).read_volatile() };
        fence(Ordering::Acquire);
        Ok(v)
    }

    fn read16(&self, offset: usize) -> core::result::Result<u16, RegError> {
        check_access(offset, 2, self.len)?;
        // SAFETY: bounds- and alignment-checked within our mapped MMIO window.
        let v = unsafe { ((self.va + offset as u64) as *const u16).read_volatile() };
        fence(Ordering::Acquire);
        Ok(v)
    }

    fn read32(&self, offset: usize) -> core::result::Result<u32, RegError> {
        check_access(offset, 4, self.len)?;
        // SAFETY: bounds- and alignment-checked within our mapped MMIO window.
        let v = unsafe { ((self.va + offset as u64) as *const u32).read_volatile() };
        fence(Ordering::Acquire);
        Ok(v)
    }

    fn read64(&self, offset: usize) -> core::result::Result<u64, RegError> {
        check_access(offset, 8, self.len)?;
        // SAFETY: bounds- and alignment-checked within our mapped MMIO window.
        let v = unsafe { ((self.va + offset as u64) as *const u64).read_volatile() };
        fence(Ordering::Acquire);
        Ok(v)
    }

    fn write8(&self, offset: usize, val: u8) -> core::result::Result<(), RegError> {
        check_access(offset, 1, self.len)?;
        fence(Ordering::Release);
        // SAFETY: bounds-checked within our mapped MMIO window.
        unsafe { ((self.va + offset as u64) as *mut u8).write_volatile(val) };
        Ok(())
    }

    fn write16(&self, offset: usize, val: u16) -> core::result::Result<(), RegError> {
        check_access(offset, 2, self.len)?;
        fence(Ordering::Release);
        // SAFETY: bounds- and alignment-checked within our mapped MMIO window.
        unsafe { ((self.va + offset as u64) as *mut u16).write_volatile(val) };
        Ok(())
    }

    fn write32(&self, offset: usize, val: u32) -> core::result::Result<(), RegError> {
        check_access(offset, 4, self.len)?;
        fence(Ordering::Release);
        // SAFETY: bounds- and alignment-checked within our mapped MMIO window.
        unsafe { ((self.va + offset as u64) as *mut u32).write_volatile(val) };
        Ok(())
    }

    fn write64(&self, offset: usize, val: u64) -> core::result::Result<(), RegError> {
        check_access(offset, 8, self.len)?;
        fence(Ordering::Release);
        // SAFETY: bounds- and alignment-checked within our mapped MMIO window.
        unsafe { ((self.va + offset as u64) as *mut u64).write_volatile(val) };
        Ok(())
    }
}

/// Contiguous, page-aligned physical DMA buffer backed by buddy frames.
#[derive(Debug)]
pub(crate) struct DmaBuf {
    phys: u64,
    virt: u64,
    order: usize,
    len: usize,
    owner: Option<DeviceId>,
}

/// 4 GiB physical address boundary for 32-bit DMA rings and untranslated
/// physical `PCIe` DMA (avoids CIX Sky1's `0x80_0000_0000` high-RAM hang prior
/// to `SMMUv3` in P9).
pub(crate) const DMA_LIMIT_4G: u64 = 1u64 << 32;
/// 64 GiB fallback limit when no usable RAM remains below 4 GiB (still strictly
/// below Sky1's `0x80_0000_0000` bank).
const DMA_LIMIT_FALLBACK: u64 = 1u64 << 36;

impl DmaBuf {
    /// Allocates at least `bytes` of zeroed, physically contiguous,
    /// page-aligned DMA memory strictly below `max_phys` and records the grant
    /// for `owner`.
    pub(crate) fn alloc_below(owner: Option<DeviceId>, bytes: usize, max_phys: u64) -> Result<Self> {
        const PAGE_SZ: usize = 4096;
        let pages = bytes.max(1).div_ceil(PAGE_SZ);
        let order = pages.next_power_of_two().trailing_zeros() as usize;
        let phys = mm::alloc_frames_below(order, max_phys).ok_or(ENOMEM)?;
        let virt = phys_to_virt(phys);
        if let Some(id) = owner {
            devmgr::ledger_add_dma(id);
        }
        Ok(Self {
            phys,
            virt,
            order,
            len: PAGE_SZ << order,
            owner,
        })
    }

    /// Allocates at least `bytes` of zeroed, physically contiguous,
    /// page-aligned DMA memory (preferring `< 4 GiB`, falling back to `< 64 GiB`)
    /// and records the grant for `owner`.
    pub(crate) fn alloc(owner: Option<DeviceId>, bytes: usize) -> Result<Self> {
        Self::alloc_below(owner, bytes, DMA_LIMIT_4G).or_else(|_| Self::alloc_below(owner, bytes, DMA_LIMIT_FALLBACK))
    }

    /// Physical (DMA) base address of this buffer.
    pub(crate) fn phys(&self) -> u64 {
        self.phys
    }

    /// Allocated capacity in bytes (a power-of-two multiple of `PAGE`).
    pub(crate) fn len(&self) -> usize {
        self.len
    }

    /// Borrows the DMA buffer as an immutable byte slice.
    pub(crate) fn as_slice(&self) -> &[u8] {
        // SAFETY: `self.virt..self.virt + self.len` is uniquely owned by `self`.
        unsafe { core::slice::from_raw_parts(self.virt as *const u8, self.len) }
    }

    /// Borrows the DMA buffer as a mutable byte slice.
    pub(crate) fn as_mut_slice(&mut self) -> &mut [u8] {
        // SAFETY: `self.virt..self.virt + self.len` is uniquely owned by `self`.
        unsafe { core::slice::from_raw_parts_mut(self.virt as *mut u8, self.len) }
    }

    /// Cleans CPU caches and issues a barrier so the device observes CPU writes.
    pub(crate) fn sync_for_device(&self) {
        fence(Ordering::Release);
        arch::dma_clean_range(self.virt, self.len);
    }

    /// Invalidates CPU caches and issues a barrier so the CPU observes device writes.
    pub(crate) fn sync_for_cpu(&self) {
        arch::dma_invalidate_range(self.virt, self.len);
        fence(Ordering::Acquire);
    }

    #[allow(dead_code)]
    pub(crate) fn write_u32(&mut self, offset: usize, val: u32) {
        self.as_mut_slice()[offset..offset + 4].copy_from_slice(&val.to_le_bytes());
    }

    #[allow(dead_code)]
    pub(crate) fn read_u32(&self, offset: usize) -> u32 {
        u32::from_le_bytes(self.as_slice()[offset..offset + 4].try_into().unwrap())
    }

    #[allow(dead_code)]
    pub(crate) fn write_u64(&mut self, offset: usize, val: u64) {
        self.as_mut_slice()[offset..offset + 8].copy_from_slice(&val.to_le_bytes());
    }

    #[allow(dead_code)]
    pub(crate) fn read_u64(&self, offset: usize) -> u64 {
        u64::from_le_bytes(self.as_slice()[offset..offset + 8].try_into().unwrap())
    }
}

impl Drop for DmaBuf {
    fn drop(&mut self) {
        if cfg!(debug_assertions) {
            // Verifier mode: poison freed DMA buffers before returning frames.
            self.as_mut_slice().fill(0xa5);
        }
        if let Some(id) = self.owner {
            devmgr::ledger_sub_dma(id);
        }
        // SAFETY: `self` exclusively owns these frames from `mm::alloc_frames`.
        unsafe { mm::free_frames(self.phys, self.order) };
    }
}

pub(crate) mod ktests {
    use super::DmaBuf;
    use crate::port::ktest::TestResult;
    use crate::port::mm::{self, PAGE};

    pub(crate) fn dma_alloc_sync_and_free() -> TestResult {
        let before = mm::frame_counts().0;
        {
            let mut buf = DmaBuf::alloc(None, 6000).map_err(|_| "dma alloc failed")?;
            if buf.phys() % PAGE != 0 || buf.len() != 8192 {
                return Err("dma buffer not 8 KiB page-aligned".into());
            }
            if buf.phys().saturating_add(buf.len() as u64) > super::DMA_LIMIT_4G {
                return Err("dma buffer exceeded 4 GiB limit".into());
            }
            if buf.as_slice().iter().any(|&b| b != 0) {
                return Err("dma buffer not zeroed".into());
            }
            buf.write_u64(64, 0x1122_3344_5566_7788);
            buf.sync_for_device();
            buf.sync_for_cpu();
            if buf.read_u64(64) != 0x1122_3344_5566_7788 {
                return Err("dma readback mismatch".into());
            }
        }
        let after = mm::frame_counts().0;
        if after != before {
            return Err("dma frames leaked on drop".into());
        }
        Ok(())
    }
}

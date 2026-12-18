//! Arena free-extent allocator and 9front-compatible allocation log.

use alloc::collections::BTreeMap;
use alloc::format;
use alloc::string::String;
use alloc::vec::Vec;

use crate::format::{
    ArenaMeta, BLKSZ, BLKSZ_U64, Bptr, LOG_ALLOC, LOG_ALLOC1, LOG_FREE, LOG_FREE1, LOG_SYNC, LOGSLOP, LOGSPC, LogBlock,
    TLOG,
};
use crate::hash::blkhash;
use crate::io::{BlockIo, GefsError};

/// One allocation arena on disk (`h0` at `hd_addr`, `h1` at `hd_addr + BLKSZ`,
/// data blocks starting at `hd_addr + 2 * BLKSZ`).
#[derive(Debug, Clone)]
pub struct Arena {
    pub hd_addr: u64,
    pub size: u64,
    pub used: u64,
    pub loghd: Bptr,
    pub logtl_addr: u64,
    pub logtl: LogBlock,
    pub logtl_dirty: bool,
    /// True when `logtl` is exactly what the committed superblock replays: it
    /// must never be modified on disk. New entries start a fresh block that is
    /// linked from it (`link`), tagged with the generation that created it.
    pub tail_committed: bool,
    /// The committed tail with its new link, written (header only) at flush.
    pub link: Option<(u64, LogBlock)>,
    /// Log blocks started since the last commit (not on the committed chain).
    pub fresh: Vec<u64>,
    /// Generation of the sync being built (`qgen + 1`); tags new links.
    pub cur_gen: i64,
    pub nlog: usize,
    /// Coalesced free extents: `start_byte_offset -> byte_length` (all `BLKSZ`-aligned).
    pub free: BTreeMap<u64, u64>,
    /// Old log blocks that the committed superblock still references. They
    /// are freed only after the next superblock commit (`release_deferred`).
    pub deferred_free: Vec<u64>,
}

impl Arena {
    /// Initializes a brand-new arena on disk (matching 9front `ream.c:initarena`).
    pub fn init<B: BlockIo>(io: &mut B, hd_addr: u64, asz: u64) -> Result<(Self, Bptr), GefsError> {
        let log_addr = hd_addr + 2 * BLKSZ_U64;
        let allocatable = asz.checked_sub(2 * BLKSZ_U64).ok_or(GefsError::DiskTooSmall)?;
        if allocatable < 2 * BLKSZ_U64 {
            return Err(GefsError::DiskTooSmall);
        }

        let mut payload = Vec::with_capacity(40);
        // LogFree(log_addr, asz - 2*BLKSZ)
        payload.extend_from_slice(&(log_addr | LOG_FREE).to_be_bytes());
        payload.extend_from_slice(&allocatable.to_be_bytes());
        // LogAlloc(log_addr, BLKSZ)
        payload.extend_from_slice(&(log_addr | LOG_ALLOC).to_be_bytes());
        payload.extend_from_slice(&BLKSZ_U64.to_be_bytes());
        // LogSync(0)
        payload.extend_from_slice(&LOG_SYNC.to_be_bytes());

        let log_blk = LogBlock {
            ty: TLOG,
            logp: Bptr::ZERO,
            payload,
        };
        let raw_log = log_blk.pack()?;
        io.write_block(log_addr, &raw_log)?;
        let log_hash = blkhash(&raw_log);
        let loghd = Bptr {
            #[allow(clippy::cast_possible_wrap)]
            addr: log_addr as i64,
            hash: log_hash,
            bgen: -1,
        };

        let meta = ArenaMeta {
            loghd,
            #[allow(clippy::cast_possible_wrap)]
            size: asz as i64,
            #[allow(clippy::cast_possible_wrap)]
            used: BLKSZ_U64 as i64,
        };
        let raw_hdr = meta.pack_block();
        io.write_block(hd_addr, &raw_hdr)?;
        io.write_block(hd_addr + BLKSZ_U64, &raw_hdr)?;
        let hdr_bp = Bptr {
            #[allow(clippy::cast_possible_wrap)]
            addr: hd_addr as i64,
            hash: blkhash(&raw_hdr),
            bgen: -1,
        };

        let mut free = BTreeMap::new();
        free.insert(log_addr + BLKSZ_U64, allocatable - BLKSZ_U64);

        Ok((
            Self {
                hd_addr,
                size: asz,
                used: 3 * BLKSZ_U64,
                loghd,
                logtl_addr: log_addr,
                logtl: log_blk,
                logtl_dirty: false,
                tail_committed: false,
                link: None,
                fresh: Vec::new(),
                cur_gen: 1,
                nlog: 1,
                free,
                deferred_free: Vec::new(),
            },
            hdr_bp,
        ))
    }

    /// Loads an arena header (`h0` with fallback to `h1`) and replays its
    /// allocation log up to `qgen` (matching 9front `load.c` + `blk.c:loadlog`).
    pub fn load<B: BlockIo>(io: &mut B, bp: Bptr, qgen: i64) -> Result<Self, GefsError> {
        let hd_addr = u64::try_from(bp.addr).map_err(|_| GefsError::Corrupt(String::from("negative arena addr")))?;
        let mut h0 = [0u8; BLKSZ];
        let mut h1 = [0u8; BLKSZ];
        io.read_block(hd_addr, &mut h0)?;
        io.read_block(hd_addr + BLKSZ_U64, &mut h1)?;

        let meta = ArenaMeta::unpack_block(&h0, Some(bp.hash))
            .or_else(|_| ArenaMeta::unpack_block(&h1, Some(bp.hash)))
            .or_else(|_| ArenaMeta::unpack_block(&h0, None))
            .or_else(|_| ArenaMeta::unpack_block(&h1, None))?;

        let size = u64::try_from(meta.size).map_err(|_| GefsError::Corrupt(String::from("negative arena size")))?;
        let mut arena = Self {
            hd_addr,
            size,
            used: size,
            loghd: meta.loghd,
            logtl_addr: 0,
            logtl: LogBlock {
                ty: TLOG,
                logp: Bptr::ZERO,
                payload: Vec::new(),
            },
            logtl_dirty: false,
            tail_committed: false,
            link: None,
            fresh: Vec::new(),
            cur_gen: qgen + 1,
            nlog: 0,
            free: BTreeMap::new(),
            deferred_free: Vec::new(),
        };
        arena.replay_log(io, meta.loghd, qgen)?;
        Ok(arena)
    }

    fn replay_log<B: BlockIo>(&mut self, io: &mut B, mut bp: Bptr, qgen: i64) -> Result<(), GefsError> {
        let mut raw = [0u8; BLKSZ];
        loop {
            let addr = u64::try_from(bp.addr).map_err(|_| GefsError::Corrupt(String::from("negative log addr")))?;
            io.read_block(addr, &mut raw)?;
            let mut blk = LogBlock::unpack(&raw, TLOG)?;
            self.nlog += 1;

            let mut i = 0usize;
            while i < blk.payload.len() {
                if i + 8 > blk.payload.len() {
                    return Err(GefsError::Corrupt(String::from("truncated log entry")));
                }
                let ent = u64::from_be_bytes(blk.payload[i..i + 8].try_into().expect("8"));
                let op = ent & 0xff;
                let off = ent & !0xff;
                let step = if op >= LOG_ALLOC { 16 } else { 8 };
                if i + step > blk.payload.len() {
                    return Err(GefsError::Corrupt(String::from("truncated 2-wide log entry")));
                }
                match op {
                    LOG_SYNC => {
                        #[allow(clippy::cast_possible_wrap)]
                        let g = (ent >> 8) as i64;
                        if g >= qgen {
                            self.logtl_addr = addr;
                            blk.logp = Bptr::ZERO;
                            if i + step == blk.payload.len() {
                                // The barrier closes the block: keep it all.
                                self.tail_committed = true;
                            } else {
                                // Older images appended in place past the
                                // barrier: cut it off at the next write.
                                blk.payload.truncate(i);
                                self.logtl_dirty = true;
                            }
                            self.logtl = blk;
                            return Ok(());
                        }
                    }
                    LOG_ALLOC | LOG_ALLOC1 => {
                        let len = if op >= LOG_ALLOC {
                            u64::from_be_bytes(blk.payload[i + 8..i + 16].try_into().expect("8"))
                        } else {
                            BLKSZ_U64
                        };
                        self.grab_range(off, len).map_err(|e| {
                            GefsError::Corrupt(format!(
                                "{e}: log block {} at {addr:#x}, byte {i} of {}",
                                self.nlog,
                                blk.payload.len()
                            ))
                        })?;
                        self.used = self.used.saturating_add(len);
                    }
                    LOG_FREE | LOG_FREE1 => {
                        let len = if op >= LOG_FREE {
                            u64::from_be_bytes(blk.payload[i + 8..i + 16].try_into().expect("8"))
                        } else {
                            BLKSZ_U64
                        };
                        self.free_range(off, len);
                        self.used = self.used.saturating_sub(len);
                    }
                    _ => {
                        return Err(GefsError::Corrupt(format!("unknown log op {op}")));
                    }
                }
                i += step;
            }

            // A link made by a sync newer than `qgen` leads to entries that
            // were never committed: it is not part of this state.
            if blk.logp.is_nil() || blk.logp.bgen > qgen {
                blk.logp = Bptr::ZERO;
                self.logtl_addr = addr;
                self.logtl = blk;
                self.tail_committed = true;
                return Ok(());
            }
            bp = blk.logp;
        }
    }

    /// Returns `true` if `addr` lies inside this arena's address range.
    #[must_use]
    pub const fn contains(&self, addr: u64) -> bool {
        addr >= self.hd_addr && addr < self.hd_addr + self.size + 2 * BLKSZ_U64
    }

    /// Returns `true` if block `addr` is currently free.
    #[must_use]
    pub fn is_free(&self, addr: u64) -> bool {
        if let Some((&start, &len)) = self.free.range(..=addr).next_back() {
            addr >= start && addr + BLKSZ_U64 <= start + len
        } else {
            false
        }
    }

    /// Total free bytes in this arena.
    #[must_use]
    pub fn free_bytes(&self) -> u64 {
        self.free.values().sum()
    }

    /// Adds `[off, off + len)` to the coalesced free-extent map.
    pub fn free_range(&mut self, mut off: u64, mut len: u64) {
        debug_assert!(len.is_multiple_of(BLKSZ_U64));
        if len == 0 {
            return;
        }
        // Merge with preceding contiguous range.
        if let Some((&prev_off, &prev_len)) = self.free.range(..off).next_back()
            && prev_off + prev_len == off
        {
            self.free.remove(&prev_off);
            off = prev_off;
            len += prev_len;
        }
        // Merge with following contiguous range.
        let end = off + len;
        if let Some(&next_len) = self.free.get(&end) {
            self.free.remove(&end);
            len += next_len;
        }
        self.free.insert(off, len);
    }

    /// Removes `[off, off + len)` from the coalesced free-extent map.
    pub fn grab_range(&mut self, off: u64, len: u64) -> Result<(), GefsError> {
        debug_assert!(len.is_multiple_of(BLKSZ_U64));
        let Some((&r_off, &r_len)) = self.free.range(..=off).next_back() else {
            return Err(GefsError::Corrupt(format!("grab_range missing extent for {off:#x}")));
        };
        if off + len > r_off + r_len {
            return Err(GefsError::Corrupt(format!(
                "grab_range {off:#x}+{len:#x} outside {r_off:#x}+{r_len:#x}"
            )));
        }
        self.free.remove(&r_off);
        if off > r_off {
            self.free.insert(r_off, off - r_off);
        }
        let tail_start = off + len;
        let r_end = r_off + r_len;
        if tail_start < r_end {
            self.free.insert(tail_start, r_end - tail_start);
        }
        Ok(())
    }

    fn take_one_free(&mut self) -> Option<u64> {
        let (&off, &len) = self.free.iter().next()?;
        self.free.remove(&off);
        if len > BLKSZ_U64 {
            self.free.insert(off + BLKSZ_U64, len - BLKSZ_U64);
        }
        self.used = self.used.saturating_add(BLKSZ_U64);
        Some(off)
    }

    /// Starts a new tail block linked from the current one. The current tail
    /// is rewritten only when it is not committed; a committed tail is left
    /// alone on disk until `flush` writes its link (header bytes only, the
    /// payload and its hash do not change).
    fn start_block<B: BlockIo>(&mut self, io: &mut B) -> Result<(), GefsError> {
        let next_addr = self.take_one_free().ok_or(GefsError::NoSpace)?;
        // The new block opens with its own allocation record, so the block it
        // is linked from need not change.
        let new_blk = LogBlock {
            ty: TLOG,
            logp: Bptr::ZERO,
            payload: (next_addr | LOG_ALLOC1).to_be_bytes().to_vec(),
        };
        let link = Bptr {
            #[allow(clippy::cast_possible_wrap)]
            addr: next_addr as i64,
            hash: u64::MAX,
            bgen: self.cur_gen,
        };
        let mut old = self.logtl.clone();
        old.logp = link;
        if self.tail_committed {
            self.link = Some((self.logtl_addr, old));
        } else {
            let raw_old = match old.pack() {
                Ok(r) => r,
                Err(e) => {
                    self.give_back(next_addr);
                    return Err(e);
                }
            };
            if let Err(e) = io.write_block(self.logtl_addr, &raw_old) {
                self.give_back(next_addr);
                return Err(e);
            }
            if self.logtl_addr.cast_signed() == self.loghd.addr {
                self.loghd.hash = blkhash(&raw_old);
            }
        }
        self.logtl_addr = next_addr;
        self.logtl = new_blk;
        self.logtl_dirty = true;
        self.tail_committed = false;
        self.nlog += 1;
        self.fresh.push(next_addr);
        Ok(())
    }

    fn give_back(&mut self, addr: u64) {
        self.free_range(addr, BLKSZ_U64);
        self.used = self.used.saturating_sub(BLKSZ_U64);
    }

    /// Called once the superblock naming this log is durable.
    pub fn mark_committed(&mut self, qgen: i64) {
        self.tail_committed = !self.logtl_dirty && self.link.is_none();
        self.cur_gen = qgen + 1;
        self.fresh.clear();
    }

    fn append_log<B: BlockIo>(&mut self, io: &mut B, op: u64, off: u64, len: u64) -> Result<(), GefsError> {
        if self.tail_committed || self.logtl.payload.len() >= LOGSPC - LOGSLOP {
            self.start_block(io)?;
        }

        let actual_op = if op == LOG_ALLOC && len == BLKSZ_U64 {
            LOG_ALLOC1
        } else if op == LOG_FREE && len == BLKSZ_U64 {
            LOG_FREE1
        } else {
            op
        };
        self.logtl.payload.extend_from_slice(&(off | actual_op).to_be_bytes());
        if actual_op >= LOG_ALLOC {
            self.logtl.payload.extend_from_slice(&len.to_be_bytes());
        }
        self.logtl_dirty = true;
        Ok(())
    }

    /// Allocates one 16 KiB block from this arena and records it in the log.
    pub fn alloc_blk<B: BlockIo>(&mut self, io: &mut B) -> Result<u64, GefsError> {
        let addr = self.take_one_free().ok_or(GefsError::NoSpace)?;
        self.append_log(io, LOG_ALLOC, addr, BLKSZ_U64)?;
        Ok(addr)
    }

    /// Frees one 16 KiB block back to this arena and records it in the log.
    pub fn free_blk<B: BlockIo>(&mut self, io: &mut B, addr: u64) -> Result<(), GefsError> {
        if self.is_free(addr) {
            return Err(GefsError::Corrupt(format!("double free of block {addr:#x}")));
        }
        // Log first: logging may chain on a new log block taken from the free
        // list, and it must not take this very block before its FREE entry.
        self.append_log(io, LOG_FREE, addr, BLKSZ_U64)?;
        self.free_range(addr, BLKSZ_U64);
        self.used = self.used.saturating_sub(BLKSZ_U64);
        Ok(())
    }

    /// Appends a `LogSync(qgen)` commit barrier to the allocation log.
    pub fn log_barrier<B: BlockIo>(&mut self, io: &mut B, qgen: i64) -> Result<(), GefsError> {
        #[allow(clippy::cast_sign_loss)]
        let shifted = (qgen as u64) << 8;
        self.append_log(io, LOG_SYNC, shifted, 0)
    }

    /// Flushes the tail log block and dual arena headers (`h0`, `h1`) to disk.
    pub fn flush<B: BlockIo>(&mut self, io: &mut B) -> Result<Bptr, GefsError> {
        if self.logtl_dirty {
            let raw = self.logtl.pack()?;
            io.write_block(self.logtl_addr, &raw)?;
            if self.logtl_addr.cast_signed() == self.loghd.addr {
                self.loghd.hash = blkhash(&raw);
            }
            self.logtl_dirty = false;
        }
        if let Some((addr, blk)) = &self.link {
            let raw = blk.pack()?;
            io.write_block(*addr, &raw)?;
            if addr.cast_signed() == self.loghd.addr {
                self.loghd.hash = blkhash(&raw);
            }
            self.link = None;
        }
        let meta = ArenaMeta {
            loghd: self.loghd,
            #[allow(clippy::cast_possible_wrap)]
            size: self.size as i64,
            #[allow(clippy::cast_possible_wrap)]
            used: self.used as i64,
        };
        let raw_hdr = meta.pack_block();
        io.write_block(self.hd_addr, &raw_hdr)?;
        io.write_block(self.hd_addr + BLKSZ_U64, &raw_hdr)?;
        Ok(Bptr {
            #[allow(clippy::cast_possible_wrap)]
            addr: self.hd_addr as i64,
            hash: blkhash(&raw_hdr),
            bgen: -1,
        })
    }

    /// Compacts a long allocation log chain into a fresh minimal log chain
    /// describing the current free extents.
    ///
    /// The old chain is left intact on disk: the committed superblock still
    /// refers to it. Its blocks are queued in `deferred_free` and released by
    /// `release_deferred` once the new superblock is durable. On error the
    /// arena is left unchanged.
    pub fn compress_log<B: BlockIo>(&mut self, io: &mut B) -> Result<(), GefsError> {
        if self.nlog <= 1 {
            return Ok(());
        }
        let mut work = self.clone();
        let mut old_logs = Vec::new();
        let mut cur = work.loghd;
        let mut raw = [0u8; BLKSZ];
        // Only the committed part of the chain is on disk by its links.
        let mut left = work.nlog - work.fresh.len().min(work.nlog);
        while !cur.is_nil() && left > 0 {
            left -= 1;
            let addr = u64::try_from(cur.addr).map_err(|_| GefsError::Corrupt(String::from("bad log addr")))?;
            old_logs.push(addr);
            io.read_block(addr, &mut raw)?;
            let lb = LogBlock::unpack(&raw, TLOG)?;
            cur = lb.logp;
        }

        // The old log blocks stay allocated, so the new head cannot land on one.
        let new_hd = work.take_one_free().ok_or(GefsError::NoSpace)?;
        let snapshot_free: Vec<(u64, u64)> = work.free.iter().map(|(&k, &v)| (k, v)).collect();
        work.loghd = Bptr {
            #[allow(clippy::cast_possible_wrap)]
            addr: new_hd as i64,
            hash: u64::MAX,
            bgen: -1,
        };
        work.logtl_addr = new_hd;
        work.logtl = LogBlock {
            ty: TLOG,
            logp: Bptr::ZERO,
            payload: Vec::new(),
        };
        work.nlog = 1;
        work.tail_committed = false;
        work.link = None;
        for (off, len) in snapshot_free {
            work.append_log(io, LOG_FREE, off, len)?;
        }
        work.logtl_dirty = true;
        old_logs.append(&mut work.fresh);
        work.deferred_free.extend(old_logs);
        *self = work;
        Ok(())
    }

    /// Frees the blocks of log chains replaced since the last commit. Call
    /// only after the superblock that no longer references them is durable.
    pub fn release_deferred<B: BlockIo>(&mut self, io: &mut B) -> Result<(), GefsError> {
        while let Some(&addr) = self.deferred_free.last() {
            self.free_blk(io, addr)?;
            self.deferred_free.pop();
        }
        Ok(())
    }
}

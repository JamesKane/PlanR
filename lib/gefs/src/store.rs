//! `GefsStore`: block cache, arena manager, dual superblock commit (`sync`),
//! `ream`, `load`, and `check` verifier matching 9front's `gefs`.

use alloc::collections::{BTreeMap, BTreeSet};
use alloc::format;
use alloc::string::String;
use alloc::vec::Vec;

use crate::arena::Arena;
use crate::format::{
    BLKSZ, BLKSZ_U64, BUFSPC, Bptr, KDAT, KENT, KLABEL, KSNAP, Kvp, LMUT, LeafNode, Msg, NREAMQID, OINSERT, PivotNode,
    QADMROOT, QADMUSER, QCTL, QMAINROOT, QSTATUS, Superblock, TDAT, TLEAF, TLOG, TPIVOT, TreeMeta, Xdir, pack_dat_key,
    pack_dkey, pack_label_key, pack_label_val, pack_snap_key, pack_up_key, unpack_label_val,
};
use crate::hash::blkhash;
use crate::io::{BlockIo, GefsError};
use crate::tree::{self, TreeStore};

const DMDIR: u32 = 0x8000_0000;
const QTDIR: u8 = 0x80;
const QTFILE: u8 = 0x00;

/// Summary produced by [`GefsStore::check`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CheckReport {
    pub arenas: usize,
    pub snapshots: usize,
    pub meta_blocks: usize,
    pub data_blocks: usize,
    pub free_bytes: u64,
    pub total_bytes: u64,
}

/// Core `gefs` storage engine over any 16 KiB [`BlockIo`].
#[derive(Debug)]
pub struct GefsStore<B: BlockIo> {
    pub io: B,
    pub sb: Superblock,
    pub sb1_addr: u64,
    pub arenas: Vec<Arena>,
    pub snap_tree: TreeMeta,
    cache: BTreeMap<u64, [u8; BLKSZ]>,
    dirty: BTreeSet<u64>,
    alloc_rr: usize,
    /// An arena's log is compacted at a sync when it has more blocks than this.
    pub log_compress_at: usize,
    /// Blocks retired from older generations that may belong to snapshots.
    pub dead_blocks: BTreeMap<i64, Vec<Bptr>>,
    /// Blocks replaced during the current tree update: `(tree gen, block)`.
    retired: Vec<(i64, Bptr)>,
    /// Blocks the current tree update allocated.
    txn_allocs: Vec<u64>,
    /// The current tree update is on a tree nobody cloned.
    txn_exclusive: bool,
    /// The current tree update is on the snapshot tree, which is never
    /// shared: every block it replaces is garbage once committed.
    reclaim_all: bool,
    /// Committed blocks no longer reachable from the live roots. They are
    /// freed once a superblock that does not name them is durable.
    pending_free: Vec<u64>,
}

impl<B: BlockIo> GefsStore<B> {
    /// Formats a brand-new `gefs` file system on `io` (matching 9front's
    /// `ream.c`, creating `empty`, `adm`, and `main` snapshots plus `adm/users`).
    pub fn ream(mut io: B, ream_user: &str) -> Result<Self, GefsError> {
        let total = io.len();
        if total < 4 * 1024 * 1024 {
            return Err(GefsError::DiskTooSmall);
        }
        let usable = total - (total % BLKSZ_U64) - 2 * BLKSZ_U64;
        let sb1_addr = usable + BLKSZ_U64;

        // Match 9front's 8..=32 arenas for >=128 MiB disks; scale cleanly for smaller test/QEMU disks.
        let narena: usize = if total >= 128 * 1024 * 1024 + BLKSZ_U64 {
            let calc = usize::try_from(usable.div_ceil(4096u64 << 30)).unwrap_or(8);
            calc.clamp(8, 32)
        } else {
            let max_fit = usize::try_from(usable / (16 * BLKSZ_U64)).unwrap_or(1);
            max_fit.clamp(1, 8)
        };

        let mut asz = usable / (narena as u64);
        asz = asz - (asz % BLKSZ_U64) - 2 * BLKSZ_U64;
        if asz < 6 * BLKSZ_U64 {
            return Err(GefsError::DiskTooSmall);
        }

        let mut arenas = Vec::with_capacity(narena);
        let mut arenabp = Vec::with_capacity(narena);
        let mut off = BLKSZ_U64;
        for _ in 0..narena {
            let (a, bp) = Arena::init(&mut io, off, asz)?;
            arenas.push(a);
            arenabp.push(bp);
            off += asz + 2 * BLKSZ_U64;
        }

        let sb = Superblock {
            #[allow(clippy::cast_possible_truncation)]
            blksz: BLKSZ as u32,
            #[allow(clippy::cast_possible_truncation)]
            bufspc: BUFSPC as u32,
            snap_ht: 1,
            snap_bp: Bptr::ZERO,
            snapdl_hd: Bptr::ZERO,
            snapdl_tl: Bptr::ZERO,
            flag: 0,
            nextqid: NREAMQID,
            nextgen: 3,
            qgen: 0,
            arenabp,
        };
        let snap_tree = TreeMeta {
            nref: 0,
            nlbl: 0,
            ht: 1,
            flag: 0,
            tgen: 0,
            pred: -1,
            succ: -1,
            base: -1,
            bp: Bptr::ZERO,
        };

        let mut store = Self {
            io,
            sb,
            sb1_addr,
            arenas,
            snap_tree,
            cache: BTreeMap::new(),
            dirty: BTreeSet::new(),
            alloc_rr: 0,
            log_compress_at: 16,
            dead_blocks: BTreeMap::new(),
            retired: Vec::new(),
            txn_allocs: Vec::new(),
            txn_exclusive: false,
            reclaim_all: false,
            pending_free: Vec::new(),
        };

        // 1. Main / empty root leaf.
        let mut main_kvs = vec_main_root_kvs();
        main_kvs.sort_by(|a, b| a.k.cmp(&b.k));
        let main_leaf = LeafNode { kvs: main_kvs }.pack()?;
        let mb_bp = store.alloc_write(0, &main_leaf)?;

        // 2. adm/users data block.
        let utab = format!("-1:adm::{ream_user}\n0:none::\n1:{ream_user}:{ream_user}:\n");
        let mut ublk = [0u8; BLKSZ];
        ublk[..utab.len()].copy_from_slice(utab.as_bytes());
        let ub_bp = store.alloc_write(0, &ublk)?;

        // 3. adm root leaf.
        let mut adm_kvs = vec_adm_root_kvs(ub_bp, utab.len() as u64);
        adm_kvs.sort_by(|a, b| a.k.cmp(&b.k));
        let adm_leaf = LeafNode { kvs: adm_kvs }.pack()?;
        let ab_bp = store.alloc_write(0, &adm_leaf)?;

        // 4. Snapshot root leaf (empty=0, adm=1, main=2).
        let mut snap_kvs = vec_init_snap_kvs(mb_bp, ab_bp);
        snap_kvs.sort_by(|a, b| a.k.cmp(&b.k));
        let snap_leaf = LeafNode { kvs: snap_kvs }.pack()?;
        let tb_bp = store.alloc_write(0, &snap_leaf)?;

        store.sb.snap_bp = tb_bp;
        store.sb.snap_ht = 1;
        store.snap_tree.bp = tb_bp;
        store.snap_tree.ht = 1;

        store.sync()?;
        Ok(store)
    }

    /// Loads an existing `gefs` volume from `io` (falling back to backup
    /// superblock `sb1` if primary `sb0` is corrupt).
    pub fn load(mut io: B) -> Result<Self, GefsError> {
        let total = io.len();
        if total < 4 * BLKSZ_U64 {
            return Err(GefsError::DiskTooSmall);
        }
        let sb1_addr = total - (total % BLKSZ_U64) - BLKSZ_U64;
        let mut sb0_raw = [0u8; BLKSZ];
        let mut sb1_raw = [0u8; BLKSZ];
        io.read_block(0, &mut sb0_raw)?;
        io.read_block(sb1_addr, &mut sb1_raw)?;

        // The primary goes first: a sync writes it before the backup, so the
        // backup is never newer. Trusting the higher `qgen` instead would let
        // a stale backup (left at the end of a partition larger than the image
        // flashed onto it) override a freshly written volume. The backup is
        // the fallback when the primary or its arenas are damaged.
        let candidates: Vec<Superblock> = [&sb0_raw, &sb1_raw]
            .into_iter()
            .filter_map(|raw| Superblock::unpack(raw).ok())
            .collect();
        let mut loaded = None;
        let mut last_err = GefsError::Corrupt(String::from("no valid superblock"));
        for cand in candidates {
            let mut arenas = Vec::with_capacity(cand.arenabp.len());
            let mut failed = None;
            for &abp in &cand.arenabp {
                match Arena::load(&mut io, abp, cand.qgen) {
                    Ok(a) => arenas.push(a),
                    Err(e) => {
                        failed = Some(e);
                        break;
                    }
                }
            }
            match failed {
                None => {
                    loaded = Some((cand, arenas));
                    break;
                }
                Some(e) => last_err = e,
            }
        }
        let Some((sb, arenas)) = loaded else {
            return Err(last_err);
        };

        let snap_tree = TreeMeta {
            nref: 0,
            nlbl: 0,
            ht: sb.snap_ht,
            flag: 0,
            tgen: -1,
            pred: -1,
            succ: -1,
            base: -1,
            bp: sb.snap_bp,
        };

        Ok(Self {
            io,
            sb,
            sb1_addr,
            arenas,
            snap_tree,
            cache: BTreeMap::new(),
            dirty: BTreeSet::new(),
            alloc_rr: 0,
            log_compress_at: 16,
            dead_blocks: BTreeMap::new(),
            retired: Vec::new(),
            txn_allocs: Vec::new(),
            txn_exclusive: false,
            reclaim_all: false,
            pending_free: Vec::new(),
        })
    }

    /// Allocates a new unique `qid.path`.
    pub fn alloc_qid(&mut self) -> u64 {
        #[allow(clippy::cast_sign_loss)]
        let q = self.sb.nextqid as u64;
        self.sb.nextqid += 1;
        q
    }

    /// Allocates a new unique snapshot generation ID.
    pub fn alloc_gen(&mut self) -> i64 {
        let g = self.sb.nextgen;
        self.sb.nextgen += 1;
        g
    }

    /// Looks up a snapshot by label (`"main"`, `"adm"`, `"empty"`, or any user
    /// snapshot), returning `(TreeMeta, label_flags)`.
    pub fn open_snap(&mut self, label: &str) -> Result<(TreeMeta, u32), GefsError> {
        let lkey = pack_label_key(label);
        let lval = tree::lookup(self, &self.snap_tree.clone(), &lkey)?.ok_or(GefsError::NotFound)?;
        let (tgen, flag) = unpack_label_val(&lval)?;
        let t = self.open_tree(tgen)?;
        Ok((t, flag))
    }

    /// Looks up a snapshot tree descriptor by generation ID.
    pub fn open_tree(&mut self, tgen: i64) -> Result<TreeMeta, GefsError> {
        let skey = pack_snap_key(tgen);
        let sval = tree::lookup(self, &self.snap_tree.clone(), &skey)?.ok_or(GefsError::NotFound)?;
        TreeMeta::unpack(&sval)
    }

    /// Persists an updated [`TreeMeta`] into the snapshot tree (`Ksnap`).
    pub fn save_tree(&mut self, t: &TreeMeta) -> Result<(), GefsError> {
        let skey = pack_snap_key(t.tgen).to_vec();
        let sval = t.pack().to_vec();
        let mut st = self.snap_tree;
        st.tgen = self.sb.nextgen;
        self.upsert_snap_tree(
            &mut st,
            alloc::vec![Msg {
                op: OINSERT,
                k: skey,
                v: sval,
            }],
        )?;
        self.snap_tree = st;
        self.sb.snap_bp = st.bp;
        self.sb.snap_ht = st.ht;
        Ok(())
    }

    /// Lists all `(label, gen, flags)` entries in the snapshot tree.
    pub fn list_labels(&mut self) -> Result<Vec<(String, i64, u32)>, GefsError> {
        let st = self.snap_tree;
        let kvs = tree::scan_prefix(self, &st, &[KLABEL])?;
        let mut out = Vec::with_capacity(kvs.len());
        for (k, v) in kvs {
            let name = core::str::from_utf8(&k[1..]).map_err(|_| GefsError::Corrupt(String::from("non-utf8 label")))?;
            let (tgen, flag) = unpack_label_val(&v)?;
            out.push((String::from(name), tgen, flag));
        }
        Ok(out)
    }

    /// Creates a new O(1) snapshot labeled `new_label` cloned from `old_label`.
    /// If `mutable` is `true`, sets [`LMUT`].
    pub fn snapshot(&mut self, old_label: &str, new_label: &str, mutable: bool) -> Result<TreeMeta, GefsError> {
        if new_label.is_empty() || new_label.contains('/') {
            return Err(GefsError::InvalidArg(String::from("bad snapshot name")));
        }
        if self.open_snap(new_label).is_ok() {
            return Err(GefsError::AlreadyExists);
        }
        let (mut old_tree, _) = self.open_snap(old_label)?;
        let new_gen = self.alloc_gen();
        let new_tree = TreeMeta {
            nref: 0,
            nlbl: 1,
            ht: old_tree.ht,
            flag: 0,
            tgen: new_gen,
            pred: old_tree.tgen,
            succ: -1,
            base: old_tree.tgen,
            bp: old_tree.bp,
        };
        old_tree.nref += 1;

        let mut msgs = alloc::vec![
            Msg {
                op: OINSERT,
                k: pack_snap_key(old_tree.tgen).to_vec(),
                v: old_tree.pack().to_vec(),
            },
            Msg {
                op: OINSERT,
                k: pack_snap_key(new_gen).to_vec(),
                v: new_tree.pack().to_vec(),
            },
            Msg {
                op: OINSERT,
                k: pack_label_key(new_label),
                v: pack_label_val(new_gen, if mutable { LMUT } else { 0 }).to_vec(),
            },
        ];
        let mut st = self.snap_tree;
        st.tgen = self.sb.nextgen;
        self.upsert_snap_tree(&mut st, core::mem::take(&mut msgs))?;
        self.snap_tree = st;
        self.sb.snap_bp = st.bp;
        self.sb.snap_ht = st.ht;
        Ok(new_tree)
    }

    /// Deletes a snapshot label (`adm`, `empty`, and `main` are protected).
    pub fn delete_label(&mut self, label: &str) -> Result<(), GefsError> {
        if matches!(label, "adm" | "empty" | "main") {
            return Err(GefsError::InvalidArg(String::from("cannot delete system snapshot")));
        }
        let (mut t, _) = self.open_snap(label)?;
        t.nlbl = (t.nlbl - 1).max(0);
        let mut msgs = alloc::vec![
            Msg {
                op: crate::format::ODELETE,
                k: pack_label_key(label),
                v: Vec::new(),
            },
            Msg {
                op: OINSERT,
                k: pack_snap_key(t.tgen).to_vec(),
                v: t.pack().to_vec(),
            },
        ];
        let mut st = self.snap_tree;
        st.tgen = self.sb.nextgen;
        self.upsert_snap_tree(&mut st, core::mem::take(&mut msgs))?;
        self.snap_tree = st;
        self.sb.snap_bp = st.bp;
        self.sb.snap_ht = st.ht;
        Ok(())
    }

    fn upsert_snap_tree(&mut self, st: &mut TreeMeta, msgs: Vec<Msg>) -> Result<(), GefsError> {
        self.reclaim_all = true;
        let res = tree::upsert(self, st, msgs);
        self.reclaim_all = false;
        res
    }

    /// Commits all dirty blocks, arena logs/headers, and dual superblocks to
    /// durable storage atomically.
    pub fn sync(&mut self) -> Result<(), GefsError> {
        // 1. Write all dirty cached blocks before advancing arena logs/superblock.
        let dirty_addrs: Vec<u64> = self.dirty.iter().copied().collect();
        for addr in dirty_addrs {
            if let Some(blk) = self.cache.get(&addr) {
                self.io.write_block(addr, blk)?;
            }
        }
        // Data and tree blocks must be on media before anything points at them.
        self.io.flush()?;
        self.dirty.clear();

        // 2. Bump qgen, append LogSync(qgen) barrier to every arena, flush arenas.
        self.sb.qgen += 1;
        let qgen = self.sb.qgen;
        let mut new_arenabp = Vec::with_capacity(self.arenas.len());
        for a in &mut self.arenas {
            if a.nlog > self.log_compress_at {
                a.compress_log(&mut self.io)?;
            }
            // An arena nothing was logged to keeps its committed tail as is.
            if !a.tail_committed {
                a.log_barrier(&mut self.io, qgen)?;
            }
            let abp = a.flush(&mut self.io)?;
            new_arenabp.push(abp);
        }
        // Arena logs and headers before the superblock that names them.
        self.io.flush()?;
        self.sb.arenabp = new_arenabp;
        self.sb.snap_bp = self.snap_tree.bp;
        self.sb.snap_ht = self.snap_tree.ht;

        // 3. Flush primary and backup superblocks.
        let sb_raw = self.sb.pack();
        // One copy is made durable before the other is touched, so a torn
        // write can damage at most one of them.
        self.io.write_block(0, &sb_raw)?;
        self.io.flush()?;
        self.io.write_block(self.sb1_addr, &sb_raw)?;
        self.io.flush()?;

        for a in &mut self.arenas {
            a.mark_committed(qgen);
        }

        // The superblock no longer references replaced log chains: free them.
        // Blocks replaced since the last commit are now unreachable.
        let pending = core::mem::take(&mut self.pending_free);
        for (i, &addr) in pending.iter().enumerate() {
            let freed = match self.arenas.iter_mut().find(|a| a.contains(addr)) {
                Some(a) => a.free_blk(&mut self.io, addr),
                None => Ok(()),
            };
            if freed.is_err() {
                self.pending_free.extend_from_slice(&pending[i..]);
                break;
            }
        }
        // Best effort: the commit is already durable, and anything left in
        // `deferred_free` is retried at the next sync.
        for a in &mut self.arenas {
            if a.release_deferred(&mut self.io).is_err() {
                break;
            }
        }

        // Bound cache size (~4 MiB = 256 blocks) so long-running servers stay lean.
        if self.cache.len() > 256 {
            self.cache.clear();
        }
        Ok(())
    }

    /// Mark-and-sweep: frees every allocated block that no tree, log chain or
    /// header refers to. This gives back what snapshot deletion, the lack of a
    /// deadlist, and crashes leave behind. Returns the number of blocks freed.
    ///
    /// Nothing is freed unless every live tree was read and verified first.
    pub fn gc(&mut self) -> Result<u64, GefsError> {
        // Commit and release everything pending, so the log matches the disk.
        self.sync()?;
        if !self.pending_free.is_empty() || self.arenas.iter().any(|a| !a.deferred_free.is_empty()) {
            return Err(GefsError::InvalidArg(String::from(
                "gc: blocks still pending release; retry",
            )));
        }

        // A tree that no label names (its label was deleted) is garbage: every
        // tree that still matters holds its own complete root. Drop those
        // entries first so the walk below does not keep their blocks alive.
        let st = self.snap_tree;
        let mut dead_keys = Vec::new();
        for (k, v) in tree::scan_prefix(self, &st, &[KSNAP])? {
            if TreeMeta::unpack(&v)?.nlbl <= 0 {
                dead_keys.push(k);
            }
        }
        if !dead_keys.is_empty() {
            let msgs = dead_keys
                .into_iter()
                .map(|k| Msg {
                    op: crate::format::ODELETE,
                    k,
                    v: Vec::new(),
                })
                .collect();
            let mut st = self.snap_tree;
            st.tgen = self.sb.nextgen;
            self.upsert_snap_tree(&mut st, msgs)?;
            self.snap_tree = st;
            self.sb.snap_bp = st.bp;
            self.sb.snap_ht = st.ht;
            self.sync()?;
        }

        // Mark: the snapshot tree and every tree it lists.
        let mut live: BTreeSet<u64> = BTreeSet::new();
        let mut data: BTreeSet<u64> = BTreeSet::new();
        let st = self.snap_tree;
        self.check_btree(st.bp, st.ht, None, None, &mut live, &mut data)?;
        let snaps = tree::scan_prefix(self, &st, &[KSNAP])?;
        for (_, v) in &snaps {
            let t = TreeMeta::unpack(v)?;
            self.check_btree(t.bp, t.ht, None, None, &mut live, &mut data)?;
        }
        live.extend(data);

        // Each arena's log chain (the committed part) is live too.
        for a in &self.arenas {
            let mut cur = a.loghd;
            let mut raw = [0u8; BLKSZ];
            // Blocks started since the last commit are not linked on disk yet.
            let mut left = a.nlog - a.fresh.len().min(a.nlog);
            while !cur.is_nil() && left > 0 {
                left -= 1;
                let addr = u64::try_from(cur.addr).map_err(|_| GefsError::Corrupt(String::from("bad log addr")))?;
                live.insert(addr);
                self.io.read_block(addr, &mut raw)?;
                cur = crate::format::LogBlock::unpack(&raw, TLOG)?.logp;
            }
            live.insert(a.logtl_addr);
            live.extend(a.fresh.iter().copied());
        }

        // Sweep: whatever is allocated and unmarked goes back.
        let mut freed = 0u64;
        for i in 0..self.arenas.len() {
            let (start, end) = {
                let a = &self.arenas[i];
                (a.hd_addr + 2 * BLKSZ_U64, a.hd_addr + a.size)
            };
            let mut addr = start;
            while addr + BLKSZ_U64 <= end {
                // Log blocks that freeing itself starts are live, too.
                if !live.contains(&addr) && !self.arenas[i].is_free(addr) && !self.arenas[i].fresh.contains(&addr) {
                    self.cache.remove(&addr);
                    self.arenas[i].free_blk(&mut self.io, addr)?;
                    freed += 1;
                }
                addr += BLKSZ_U64;
            }
        }
        self.dead_blocks.clear();
        self.sync()?;
        Ok(freed)
    }

    /// Returns `(total_bytes, used_bytes, free_bytes)` across all arenas.
    #[must_use]
    pub fn space_stats(&self) -> (u64, u64, u64) {
        let total: u64 = self.arenas.iter().map(|a| a.size).sum();
        let free: u64 = self.arenas.iter().map(Arena::free_bytes).sum();
        let used = total.saturating_sub(free);
        (total, used, free)
    }

    fn alloc_block_addr(&mut self) -> Result<u64, GefsError> {
        let n = self.arenas.len();
        for tries in 0..n {
            let idx = (self.alloc_rr + tries) % n;
            if let Ok(addr) = self.arenas[idx].alloc_blk(&mut self.io) {
                self.alloc_rr = (idx + 1) % n;
                return Ok(addr);
            }
        }
        Err(GefsError::NoSpace)
    }

    fn is_free(&self, addr: u64) -> bool {
        self.arenas.iter().any(|a| a.contains(addr) && a.is_free(addr))
    }

    /// Reads raw 16 KiB data block and verifies its `MetroHash64`.
    pub fn read_data_block(&mut self, bp: Bptr) -> Result<[u8; BLKSZ], GefsError> {
        self.read_checked(bp)
    }

    /// Allocates and writes a raw 16 KiB `Tdat` data block.
    pub fn write_data_block(&mut self, bgen: i64, data: &[u8; BLKSZ]) -> Result<Bptr, GefsError> {
        self.alloc_write(bgen, data)
    }

    /// Full filesystem consistency verifier (equivalent to 9front `gefs -c`):
    /// verifies superblocks, arena headers & logs, snapshot tree, every
    /// snapshot B-epsilon tree (sorted keys, separator bounds, `blkfill`,
    /// `MetroHash64` hashes), and every referenced data block.
    pub fn check(&mut self) -> Result<CheckReport, GefsError> {
        // 1. Verify primary & backup superblocks on disk.
        let mut sb0 = [0u8; BLKSZ];
        let mut sb1 = [0u8; BLKSZ];
        self.io.read_block(0, &mut sb0)?;
        self.io.read_block(self.sb1_addr, &mut sb1)?;
        let p0 = Superblock::unpack(&sb0)?;
        let p1 = Superblock::unpack(&sb1)?;
        if p0 != p1 {
            return Err(GefsError::Corrupt(String::from(
                "primary and backup superblocks differ",
            )));
        }

        let mut meta_seen = BTreeSet::new();
        let mut data_seen = BTreeSet::new();

        // 2. Verify snapshot tree itself.
        let st = self.snap_tree;
        self.check_btree(st.bp, st.ht, None, None, &mut meta_seen, &mut data_seen)?;

        // 3. Verify every snapshot tree stored under Ksnap.
        let snaps = tree::scan_prefix(self, &st, &[KSNAP])?;
        for (_, v) in &snaps {
            let t = TreeMeta::unpack(v)?;
            if t.ht == 0 || t.bp.is_nil() {
                return Err(GefsError::Corrupt(format!("empty snapshot tree gen {}", t.tgen)));
            }
            self.check_btree(t.bp, t.ht, None, None, &mut meta_seen, &mut data_seen)?;
        }

        // 4. Verify all arena logs are readable & no live block is marked free.
        for a in &self.arenas {
            let mut cur = a.loghd;
            let mut raw = [0u8; BLKSZ];
            // Only the committed part of the chain: blocks chained on after the
            // last commit are not part of this state and may be free.
            // Blocks started since the last commit are not linked on disk yet.
            let mut left = a.nlog - a.fresh.len().min(a.nlog);
            while !cur.is_nil() && left > 0 {
                left -= 1;
                let addr = u64::try_from(cur.addr).map_err(|_| GefsError::Corrupt(String::from("bad log addr")))?;
                if a.is_free(addr) {
                    return Err(GefsError::Corrupt(format!("arena log block {addr:#x} marked free")));
                }
                self.io.read_block(addr, &mut raw)?;
                let lb = crate::format::LogBlock::unpack(&raw, TLOG)?;
                cur = lb.logp;
            }
            for &addr in &a.fresh {
                if a.is_free(addr) {
                    return Err(GefsError::Corrupt(format!("arena log block {addr:#x} marked free")));
                }
            }
        }

        let (total_bytes, _, free_bytes) = self.space_stats();
        Ok(CheckReport {
            arenas: self.arenas.len(),
            snapshots: snaps.len(),
            meta_blocks: meta_seen.len(),
            data_blocks: data_seen.len(),
            free_bytes,
            total_bytes,
        })
    }

    fn check_btree(
        &mut self,
        bp: Bptr,
        ht: u32,
        lo: Option<&[u8]>,
        hi: Option<&[u8]>,
        meta_seen: &mut BTreeSet<u64>,
        data_seen: &mut BTreeSet<u64>,
    ) -> Result<u16, GefsError> {
        if ht == 0 {
            return Err(GefsError::Corrupt(String::from("btree height underflow")));
        }
        let addr = u64::try_from(bp.addr).map_err(|_| GefsError::Corrupt(String::from("negative block addr")))?;
        if self.is_free(addr) {
            return Err(GefsError::Corrupt(format!(
                "live metadata block {addr:#x} is marked free"
            )));
        }
        let raw = self.read_checked(bp)?;
        meta_seen.insert(addr);
        let ty = u16::from_be_bytes([raw[0], raw[1]]);

        if ht == 1 {
            if ty != TLEAF {
                return Err(GefsError::Corrupt(format!("expected Tleaf at height 1, got {ty}")));
            }
            let leaf = LeafNode::unpack(&raw)?;
            for (i, kv) in leaf.kvs.iter().enumerate() {
                if let Some(l) = lo
                    && kv.k.as_slice() < l
                {
                    return Err(GefsError::Corrupt(String::from("leaf key below lo bound")));
                }
                if let Some(h) = hi
                    && kv.k.as_slice() >= h
                {
                    return Err(GefsError::Corrupt(String::from("leaf key >= hi bound")));
                }
                if i > 0 && leaf.kvs[i - 1].k >= kv.k {
                    return Err(GefsError::Corrupt(String::from("leaf keys out of order or duplicate")));
                }
                // Verify referenced Kdat data blocks.
                if kv.k.first() == Some(&KDAT) && kv.v.len() == 24 {
                    let dbp = Bptr::unpack(&kv.v)?;
                    let daddr =
                        u64::try_from(dbp.addr).map_err(|_| GefsError::Corrupt(String::from("bad data addr")))?;
                    if self.is_free(daddr) {
                        return Err(GefsError::Corrupt(format!("live data block {daddr:#x} is marked free")));
                    }
                    if data_seen.insert(daddr) {
                        let _ = self.read_checked(dbp)?;
                    }
                }
            }
            #[allow(clippy::cast_possible_truncation)]
            return Ok(leaf.fill() as u16);
        }

        if ty != TPIVOT {
            return Err(GefsError::Corrupt(format!("expected Tpivot at height {ht}, got {ty}")));
        }
        let piv = PivotNode::unpack(&raw)?;
        if piv.pivots.is_empty() {
            return Err(GefsError::Corrupt(String::from("empty pivot node")));
        }
        for (i, pe) in piv.pivots.iter().enumerate() {
            if let Some(l) = lo
                && pe.k.as_slice() < l
            {
                return Err(GefsError::Corrupt(String::from("pivot key below lo bound")));
            }
            if let Some(h) = hi
                && pe.k.as_slice() >= h
            {
                return Err(GefsError::Corrupt(String::from("pivot key >= hi bound")));
            }
            if i > 0 && piv.pivots[i - 1].k >= pe.k {
                return Err(GefsError::Corrupt(String::from("pivot keys out of order or duplicate")));
            }
            let child_lo = Some(pe.k.as_slice());
            let child_hi = if i + 1 < piv.pivots.len() {
                Some(piv.pivots[i + 1].k.as_slice())
            } else {
                hi
            };
            let child_fill = self.check_btree(pe.bp, ht - 1, child_lo, child_hi, meta_seen, data_seen)?;
            if child_fill != pe.fill {
                return Err(GefsError::Corrupt(format!(
                    "pivot child fill mismatch: stored {} != actual {child_fill}",
                    pe.fill
                )));
            }
        }
        for (i, m) in piv.msgs.iter().enumerate() {
            if i > 0 && piv.msgs[i - 1].k > m.k {
                return Err(GefsError::Corrupt(String::from("pivot msgs out of order")));
            }
            // A data pointer can still be sitting in a buffered message.
            if m.op == OINSERT && m.k.first() == Some(&KDAT) && m.v.len() == 24 {
                let dbp = Bptr::unpack(&m.v)?;
                let daddr = u64::try_from(dbp.addr).map_err(|_| GefsError::Corrupt(String::from("bad data addr")))?;
                if data_seen.insert(daddr) {
                    let _ = self.read_checked(dbp)?;
                }
            }
            if let Some(h) = hi
                && m.k.as_slice() >= h
            {
                return Err(GefsError::Corrupt(String::from("pivot msg >= hi bound")));
            }
        }
        #[allow(clippy::cast_possible_truncation)]
        Ok(piv.fill() as u16)
    }
}

impl<B: BlockIo> TreeStore for GefsStore<B> {
    fn read_checked(&mut self, bp: Bptr) -> Result<[u8; BLKSZ], GefsError> {
        let addr = u64::try_from(bp.addr).map_err(|_| GefsError::Corrupt(String::from("negative read addr")))?;
        if let Some(blk) = self.cache.get(&addr) {
            let ck = blkhash(blk);
            if ck != bp.hash {
                return Err(GefsError::Corrupt(format!(
                    "cached block {addr:#x} hash {ck:#x} != {:#x}",
                    bp.hash
                )));
            }
            return Ok(*blk);
        }
        let mut blk = [0u8; BLKSZ];
        self.io.read_block(addr, &mut blk)?;
        let ck = blkhash(&blk);
        if ck != bp.hash {
            return Err(GefsError::Corrupt(format!(
                "block {addr:#x} hash mismatch {ck:#x} != {:#x}",
                bp.hash
            )));
        }
        self.cache.insert(addr, blk);
        Ok(blk)
    }

    fn alloc_write(&mut self, bgen: i64, blk: &[u8; BLKSZ]) -> Result<Bptr, GefsError> {
        let addr = self.alloc_block_addr()?;
        let hash = blkhash(blk);
        self.cache.insert(addr, *blk);
        self.dirty.insert(addr);
        self.txn_allocs.push(addr);
        Ok(Bptr {
            #[allow(clippy::cast_possible_wrap)]
            addr: addr as i64,
            hash,
            bgen,
        })
    }

    fn begin_txn(&mut self, exclusive: bool) {
        self.retired.clear();
        self.txn_allocs.clear();
        self.txn_exclusive = exclusive;
    }

    fn end_txn(&mut self, ok: bool) {
        let allocs = core::mem::take(&mut self.txn_allocs);
        let retired = core::mem::take(&mut self.retired);
        if !ok {
            // The new tree was never installed: give back what it took.
            for addr in allocs {
                if self.dirty.remove(&addr) {
                    self.cache.remove(&addr);
                    if let Some(a) = self.arenas.iter_mut().find(|a| a.contains(addr)) {
                        // Failing to log the free only leaks the block.
                        let _ = a.free_blk(&mut self.io, addr);
                    }
                }
            }
            return;
        }
        for (tree_gen, bp) in retired {
            let _ = self.reclaim(tree_gen, bp);
        }
    }

    fn retire_block(&mut self, tree_gen: i64, bp: Bptr) -> Result<(), GefsError> {
        if !bp.is_nil() {
            self.retired.push((tree_gen, bp));
        }
        Ok(())
    }
}

impl<B: BlockIo> GefsStore<B> {
    /// Gives back a data block that a committed-in-memory update of `tree`
    /// no longer references. Safe to call only after that update succeeded.
    pub fn retire_data_block(&mut self, tree: &TreeMeta, bp: Bptr) {
        if bp.is_nil() {
            return;
        }
        self.txn_exclusive = tree.nref == 0;
        self.reclaim_all = false;
        // A failure to log the free only leaks the block.
        let _ = self.reclaim(tree.tgen, bp);
    }

    /// Disposes of a block a successful tree update replaced.
    fn reclaim(&mut self, tree_gen: i64, bp: Bptr) -> Result<(), GefsError> {
        let addr = u64::try_from(bp.addr).map_err(|_| GefsError::Corrupt(String::from("negative retire addr")))?;
        if bp.bgen == tree_gen && self.dirty.contains(&addr) {
            // Written since the last commit: no committed root names it.
            self.dirty.remove(&addr);
            self.cache.remove(&addr);
            if let Some(a) = self.arenas.iter_mut().find(|a| a.contains(addr)) {
                a.free_blk(&mut self.io, addr)?;
            }
        } else if self.reclaim_all || (self.txn_exclusive && bp.bgen == tree_gen) {
            // Named only by the last committed root: free it after the next commit.
            self.cache.remove(&addr);
            self.pending_free.push(addr);
        } else {
            // May belong to a snapshot; deadlist reclamation does not exist yet.
            self.dead_blocks.entry(tree_gen).or_default().push(bp);
        }
        Ok(())
    }
}

fn vec_main_root_kvs() -> Vec<Kvp> {
    let root_dir = Xdir::new(QMAINROOT, "", QTDIR, DMDIR | 0o775, 0);
    alloc::vec![
        Kvp {
            k: pack_dkey(-1, Some("")),
            v: root_dir.pack_val().to_vec(),
        },
        Kvp {
            k: pack_up_key(QMAINROOT).to_vec(),
            v: pack_dkey(-1, Some("")),
        },
    ]
}

fn vec_adm_root_kvs(users_bp: Bptr, users_len: u64) -> Vec<Kvp> {
    let ctl = Xdir::new(QCTL, "ctl", QTFILE, 0o664, 0);
    let users = Xdir::new(QADMUSER, "users", QTFILE, 0o664, users_len);
    let status = Xdir::new(QSTATUS, "status", QTFILE, 0o664, 0);
    let adm_root = Xdir::new(QADMROOT, "", QTDIR, DMDIR | 0o775, 0);
    alloc::vec![
        Kvp {
            k: pack_dat_key(QADMUSER, 0).to_vec(),
            v: users_bp.pack().to_vec(),
        },
        Kvp {
            k: pack_dkey(QADMROOT.cast_signed(), Some("ctl")),
            v: ctl.pack_val().to_vec(),
        },
        Kvp {
            k: pack_dkey(QADMROOT.cast_signed(), Some("users")),
            v: users.pack_val().to_vec(),
        },
        Kvp {
            k: pack_dkey(QADMROOT.cast_signed(), Some("status")),
            v: status.pack_val().to_vec(),
        },
        Kvp {
            k: pack_dkey(-1, Some("")),
            v: adm_root.pack_val().to_vec(),
        },
        Kvp {
            k: pack_up_key(QADMROOT).to_vec(),
            v: pack_dkey(-1, Some("")),
        },
    ]
}

fn vec_init_snap_kvs(main_bp: Bptr, adm_bp: Bptr) -> Vec<Kvp> {
    let empty_t = TreeMeta {
        nref: 2,
        nlbl: 1,
        ht: 1,
        flag: 0,
        tgen: 0,
        pred: -1,
        succ: -1,
        base: -1,
        bp: main_bp,
    };
    let adm_t = TreeMeta {
        nref: 0,
        nlbl: 1,
        ht: 1,
        flag: 0,
        tgen: 1,
        pred: -1,
        succ: -1,
        base: 0,
        bp: adm_bp,
    };
    let main_t = TreeMeta {
        nref: 0,
        nlbl: 1,
        ht: 1,
        flag: 0,
        tgen: 2,
        pred: -1,
        succ: -1,
        base: 0,
        bp: main_bp,
    };
    alloc::vec![
        Kvp {
            k: pack_label_key("adm"),
            v: pack_label_val(1, LMUT).to_vec(),
        },
        Kvp {
            k: pack_label_key("empty"),
            v: pack_label_val(0, 0).to_vec(),
        },
        Kvp {
            k: pack_label_key("main"),
            v: pack_label_val(2, LMUT).to_vec(),
        },
        Kvp {
            k: pack_snap_key(0).to_vec(),
            v: empty_t.pack().to_vec(),
        },
        Kvp {
            k: pack_snap_key(1).to_vec(),
            v: adm_t.pack().to_vec(),
        },
        Kvp {
            k: pack_snap_key(2).to_vec(),
            v: main_t.pack().to_vec(),
        },
    ]
}

// Keep TDAT referenced for callers checking block types.
#[allow(dead_code)]
const _TDAT_USED: u16 = TDAT;
#[allow(dead_code)]
const _KENT_USED: u8 = KENT;

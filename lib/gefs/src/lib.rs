//! Clean-room Rust rewrite of 9front's `gefs` `CoW` B-epsilon file system
//! ([ADR 0011](../../docs/adr/0011-gefs-disk-fs.md)), byte-for-byte on-disk
//! compatible with 9front `gefs`.

#![no_std]

extern crate alloc;

pub mod arena;
pub mod format;
pub mod fs;
pub mod hash;
pub mod io;
pub mod store;
pub mod tree;

pub use format::{BLKSZ, BLKSZ_U64, Bptr, LMUT, Msg, ODELETE, OINSERT, OWSTAT, Superblock, TreeMeta, Xdir};
pub use fs::{GefsFs, NodeKind, UserTable};
pub use io::{BlockIo, GefsError, MemBlockIo};
pub use store::{CheckReport, GefsStore};

#[cfg(test)]
mod tests {
    use alloc::collections::BTreeMap;
    use alloc::format;
    use alloc::vec;
    use alloc::vec::Vec;

    use crate::format::{KDAT, KENT, QADMROOT, QADMUSER, pack_dat_key, pack_dkey};
    use crate::tree::{lookup, scan_prefix, upsert};

    use super::*;

    #[test]
    fn ream_load_and_check_clean() {
        let mem = MemBlockIo::new(16 * 1024 * 1024);
        let mut store = GefsStore::ream(mem, "glenda").unwrap();
        let rep = store.check().unwrap();
        assert_eq!(rep.snapshots, 3);
        assert!(rep.arenas >= 1);

        // Reload from raw bytes and verify adm/users & main root.
        let raw = store.io.data;
        let mut store2 = GefsStore::load(MemBlockIo::from_vec(raw)).unwrap();
        let rep2 = store2.check().unwrap();
        assert_eq!(rep2.snapshots, 3);

        let (adm, aflag) = store2.open_snap("adm").unwrap();
        assert_eq!(aflag, LMUT);
        let users_kv = lookup(&mut store2, &adm, &pack_dkey(QADMROOT.cast_signed(), Some("users")))
            .unwrap()
            .unwrap();
        let xdir = Xdir::unpack_kv(&pack_dkey(QADMROOT.cast_signed(), Some("users")), &users_kv).unwrap();
        let bp_bytes = lookup(&mut store2, &adm, &pack_dat_key(QADMUSER, 0)).unwrap().unwrap();
        let ubp = Bptr::unpack(&bp_bytes).unwrap();
        let ublk = store2.read_data_block(ubp).unwrap();
        let text = core::str::from_utf8(&ublk[..usize::try_from(xdir.length).unwrap()]).unwrap();
        assert!(text.contains("1:glenda:glenda:"));

        let labels = store2.list_labels().unwrap();
        let names: Vec<&str> = labels.iter().map(|(n, _, _)| n.as_str()).collect();
        assert_eq!(names, vec!["adm", "empty", "main"]);
    }

    #[test]
    fn b_epsilon_multi_level_splits_scans_and_snapshots() {
        let mem = MemBlockIo::new(32 * 1024 * 1024);
        let mut store = GefsStore::ream(mem, "eve").unwrap();
        let (mut main_t, _) = store.open_snap("main").unwrap();

        // Insert 1200 keys across multiple batches so leaves AND pivots split
        // and height grows >= 2, exercising B-epsilon buffering & flushes.
        let mut oracle = BTreeMap::new();
        for batch in 0..12u32 {
            let mut msgs = Vec::new();
            for j in 0..100u32 {
                let id = batch * 100 + j;
                let k = pack_dkey(10, Some(&format!("file-{id:04}-payload-entry")));
                let v = format!("value-{id:04}-{}", "x".repeat(48)).into_bytes();
                oracle.insert(k.clone(), v.clone());
                msgs.push(Msg { op: OINSERT, k, v });
            }
            upsert(&mut store, &mut main_t, msgs).unwrap();
        }
        assert!(main_t.ht >= 2, "expected height >= 2, got {}", main_t.ht);
        store.save_tree(&main_t).unwrap();
        store.sync().unwrap();

        // Take an O(1) read-only snapshot "snap1" before mutating main.
        let snap1 = store.snapshot("main", "snap1", false).unwrap();

        // Delete 200 keys and overwrite 200 keys in main.
        let mut muts = Vec::new();
        for id in 0..200u32 {
            let k = pack_dkey(10, Some(&format!("file-{id:04}-payload-entry")));
            oracle.remove(&k);
            muts.push(Msg {
                op: ODELETE,
                k,
                v: Vec::new(),
            });
        }
        for id in 200..400u32 {
            let k = pack_dkey(10, Some(&format!("file-{id:04}-payload-entry")));
            let v = format!("updated-{id:04}").into_bytes();
            oracle.insert(k.clone(), v.clone());
            muts.push(Msg { op: OINSERT, k, v });
        }
        upsert(&mut store, &mut main_t, muts).unwrap();
        store.save_tree(&main_t).unwrap();
        store.sync().unwrap();

        // Reload and verify BOTH main (mutated) and snap1 (original 1200 keys)!
        let raw = store.io.data;
        let mut store2 = GefsStore::load(MemBlockIo::from_vec(raw)).unwrap();
        let rep = store2.check().unwrap();
        assert_eq!(rep.snapshots, 4);

        let (main2, _) = store2.open_snap("main").unwrap();
        let pfx = pack_dkey(10, None);
        let scanned = scan_prefix(&mut store2, &main2, &pfx).unwrap();
        assert_eq!(scanned.len(), oracle.len());
        for (k, v) in scanned {
            assert_eq!(oracle.get(&k), Some(&v));
        }

        // Verify snap1 still has file-0000 untouched!
        let (s1, _) = store2.open_snap("snap1").unwrap();
        assert_eq!(s1.tgen, snap1.tgen);
        let k0 = pack_dkey(10, Some("file-0000-payload-entry"));
        assert!(lookup(&mut store2, &s1, &k0).unwrap().is_some());
        assert!(lookup(&mut store2, &main2, &k0).unwrap().is_none());
    }

    #[test]
    fn crash_recovery_corrupt_primary_sb_and_uncommitted_tail() {
        let mem = MemBlockIo::new(16 * 1024 * 1024);
        let mut store = GefsStore::ream(mem, "eve").unwrap();
        let (mut main_t, _) = store.open_snap("main").unwrap();

        let k_ok = pack_dkey(0, Some("committed.txt"));
        upsert(
            &mut store,
            &mut main_t,
            vec![Msg {
                op: OINSERT,
                k: k_ok.clone(),
                v: b"durable".to_vec(),
            }],
        )
        .unwrap();
        store.save_tree(&main_t).unwrap();
        store.sync().unwrap();

        // Simulate crash mid-transaction: allocate & mutate without calling sync(),
        // then also corrupt primary superblock sb0 so backup sb1 must recover!
        let k_uncommitted = pack_dkey(0, Some("uncommitted.txt"));
        upsert(
            &mut store,
            &mut main_t,
            vec![Msg {
                op: OINSERT,
                k: k_uncommitted.clone(),
                v: b"lost".to_vec(),
            }],
        )
        .unwrap();
        let mut raw = store.io.data;
        raw[0] ^= 0xff; // corrupt primary superblock sb0

        let mut recovered = GefsStore::load(MemBlockIo::from_vec(raw)).unwrap();
        let (m, _) = recovered.open_snap("main").unwrap();
        assert_eq!(lookup(&mut recovered, &m, &k_ok).unwrap(), Some(b"durable".to_vec()));
        assert_eq!(lookup(&mut recovered, &m, &k_uncommitted).unwrap(), None);
        // Re-sync repairs sb0, and check() passes clean!
        recovered.sync().unwrap();
        recovered.check().unwrap();
    }

    /// A [`MemBlockIo`] that starts failing writes after `budget` of them.
    struct FailIo {
        mem: MemBlockIo,
        budget: usize,
    }

    impl BlockIo for FailIo {
        fn len(&self) -> u64 {
            self.mem.len()
        }

        fn read_block(&mut self, addr: u64, buf: &mut [u8; BLKSZ]) -> Result<(), GefsError> {
            self.mem.read_block(addr, buf)
        }

        fn write_block(&mut self, addr: u64, buf: &[u8; BLKSZ]) -> Result<(), GefsError> {
            if self.budget == 0 {
                return Err(GefsError::Io);
            }
            self.budget -= 1;
            self.mem.write_block(addr, buf)
        }
    }

    /// A [`MemBlockIo`] whose `budget`-th write lands only in part: the first
    /// `keep` bytes are new and the rest stay as they were. Later writes fail.
    struct TornIo {
        mem: MemBlockIo,
        budget: usize,
        keep: usize,
        torn: bool,
    }

    impl BlockIo for TornIo {
        fn len(&self) -> u64 {
            self.mem.len()
        }

        fn read_block(&mut self, addr: u64, buf: &mut [u8; BLKSZ]) -> Result<(), GefsError> {
            self.mem.read_block(addr, buf)
        }

        fn write_block(&mut self, addr: u64, buf: &[u8; BLKSZ]) -> Result<(), GefsError> {
            if self.torn {
                return Err(GefsError::Io);
            }
            if self.budget == 0 {
                self.torn = true;
                let mut cur = [0u8; BLKSZ];
                self.mem.read_block(addr, &mut cur)?;
                cur[..self.keep].copy_from_slice(&buf[..self.keep]);
                self.mem.write_block(addr, &cur)?;
                return Err(GefsError::Io);
            }
            self.budget -= 1;
            self.mem.write_block(addr, buf)
        }
    }

    /// A torn write (any 512-byte prefix of the block made it) at any point of
    /// a sync must leave the last committed state intact and loadable.
    #[test]
    fn torn_writes_never_damage_the_committed_log() {
        let mut store = GefsStore::ream(MemBlockIo::new(8 * 1024 * 1024), "eve").unwrap();
        let (mut main_t, _) = store.open_snap("main").unwrap();
        let mut probes = 0u32;
        for step in 0..40u32 {
            let k = pack_dkey(7, Some(&format!("f{step}")));
            let ins = |step: u32, name: &str| Msg {
                op: OINSERT,
                k: pack_dkey(7, Some(name)),
                v: vec![u8::try_from(step & 0xff).unwrap(); 64],
            };
            upsert(&mut store, &mut main_t, vec![ins(step, &format!("f{step}"))]).unwrap();
            store.save_tree(&main_t).unwrap();
            // The crash probe: tear every write of this sync, in turn.
            for budget in 0..40 {
                for keep in [64usize, 512, 4096] {
                    let mut probe = GefsStore::load(TornIo {
                        mem: MemBlockIo::from_vec(store.io.data.clone()),
                        budget: usize::MAX,
                        keep,
                        torn: false,
                    })
                    .unwrap();
                    probe.io.budget = budget;
                    let (mut pt, _) = probe.open_snap("main").unwrap();
                    upsert(&mut probe, &mut pt, vec![ins(step, "crash")]).unwrap();
                    probe.save_tree(&pt).unwrap();
                    let _ = probe.sync();
                    probes += 1;
                    let mut after = GefsStore::load(MemBlockIo::from_vec(probe.io.mem.data.clone()))
                        .unwrap_or_else(|e| panic!("step {step} budget {budget} keep {keep}: reload: {e}"));
                    let (m, _) = after.open_snap("main").unwrap();
                    // Everything committed before this sync is still there.
                    if step > 0 {
                        let prev = pack_dkey(7, Some(&format!("f{}", step - 1)));
                        assert!(
                            lookup(&mut after, &m, &prev).unwrap().is_some(),
                            "step {step} budget {budget} keep {keep}: committed data lost"
                        );
                    }
                    after
                        .sync()
                        .unwrap_or_else(|e| panic!("step {step} budget {budget} keep {keep}: resync: {e}"));
                    after
                        .check()
                        .unwrap_or_else(|e| panic!("step {step} budget {budget} keep {keep}: {e}"));
                }
            }
            let _ = k;
            store.sync().unwrap();
        }
        assert!(probes > 0);
    }

    #[test]
    fn log_compaction_is_crash_safe_at_every_write() {
        let mut store = GefsStore::ream(
            FailIo {
                mem: MemBlockIo::new(16 * 1024 * 1024),
                budget: usize::MAX,
            },
            "eve",
        )
        .unwrap();
        store.log_compress_at = 1;
        let (mut main_t, _) = store.open_snap("main").unwrap();
        let mut compactions = 0;
        for step in 0..1500u32 {
            let k = pack_dkey(7, Some(&format!("f{}", step % 40)));
            upsert(
                &mut store,
                &mut main_t,
                vec![Msg {
                    op: OINSERT,
                    k,
                    v: vec![u8::try_from(step & 0xff).unwrap(); 64],
                }],
            )
            .unwrap();
            store.save_tree(&main_t).unwrap();
            let compacting = store.arenas.iter().any(|a| a.nlog > store.log_compress_at);
            if compacting {
                compactions += 1;
                // Crash at every possible write point of this sync: the disk
                // must still load as the previous committed state and check clean.
                for budget in 0..40 {
                    let mut probe = GefsStore::load(FailIo {
                        mem: MemBlockIo::from_vec(store.io.mem.data.clone()),
                        budget: usize::MAX,
                    })
                    .unwrap();
                    probe.log_compress_at = 1;
                    probe.io.budget = budget;
                    let (mut pt, _) = probe.open_snap("main").unwrap();
                    upsert(
                        &mut probe,
                        &mut pt,
                        vec![Msg {
                            op: OINSERT,
                            k: pack_dkey(7, Some("crash")),
                            v: vec![1; 8],
                        }],
                    )
                    .unwrap();
                    probe.save_tree(&pt).unwrap();
                    let synced = probe.sync();
                    let mut after = GefsStore::load(FailIo {
                        mem: MemBlockIo::from_vec(probe.io.mem.data.clone()),
                        budget: usize::MAX,
                    })
                    .unwrap();
                    // A crash between the two superblock writes leaves them
                    // different; the next sync repairs that.
                    after
                        .sync()
                        .unwrap_or_else(|e| panic!("step {step} budget {budget}: resync: {e}"));
                    after
                        .check()
                        .unwrap_or_else(|e| panic!("step {step} budget {budget} sync {synced:?}: {e}"));
                }
            }
            store.sync().unwrap();
        }
        assert!(compactions > 0, "log never grew long enough to compact");
        store.check().unwrap();
    }

    #[test]
    fn gc_gives_back_blocks_of_deleted_snapshots_and_keeps_the_rest() {
        let mut fs = GefsFs::ream(MemBlockIo::new(16 * 1024 * 1024), "eve").unwrap();
        let root = fs.attach("main").unwrap();
        let f = fs.create(&root, "data", 0o644, "eve").unwrap();
        let big: Vec<u8> = (0..200_000u32).map(|i| u8::try_from(i % 251).unwrap()).collect();
        fs.write(&f, 0, &big, "eve").unwrap();
        fs.store.sync().unwrap();
        let free_before_snap = fs.store.space_stats().2;

        // A snapshot pins the old blocks; rewriting the file then leaks them
        // for good (no deadlist), even after the snapshot is deleted.
        fs.exec_ctl("snap main s1\n").unwrap();
        let root = fs.attach("main").unwrap();
        let f = fs.walk(&root, "data").unwrap();
        let other: Vec<u8> = (0..200_000u32).map(|i| u8::try_from((i * 7) % 253).unwrap()).collect();
        fs.write(&f, 0, &other, "eve").unwrap();
        fs.exec_ctl("sync\n").unwrap();
        fs.exec_ctl("snap -d s1\n").unwrap();
        let free_leaky = fs.store.space_stats().2;
        assert!(free_leaky < free_before_snap, "the rewrite should have consumed space");

        let freed = fs.store.gc().unwrap();
        assert!(freed > 0, "gc found nothing to free");
        let free_after = fs.store.space_stats().2;
        assert!(free_after > free_leaky);
        fs.store.check().unwrap();

        // The live file is intact, also after a reload from the raw disk.
        let raw = fs.store.io.data.clone();
        let mut again = GefsFs::load(MemBlockIo::from_vec(raw)).unwrap();
        again.store.check().unwrap();
        let root = again.attach("main").unwrap();
        let f = again.walk(&root, "data").unwrap();
        let mut got = vec![0u8; other.len()];
        let n = again.read(&f, 0, &mut got).unwrap();
        assert_eq!(&got[..n], &other[..]);

        // A second gc has nothing left to do.
        assert_eq!(fs.store.gc().unwrap(), 0);
    }

    /// A stale backup superblock with a higher `qgen` (left over at the end of
    /// a partition when a smaller image was flashed over an older volume) must
    /// not win over the primary.
    #[test]
    fn stale_backup_superblock_does_not_override_the_primary() {
        let mut old = GefsStore::ream(MemBlockIo::new(8 * 1024 * 1024), "eve").unwrap();
        for _ in 0..10 {
            old.sync().unwrap();
        }
        let old_sb1 = old.sb1_addr;
        let mut stale = [0u8; BLKSZ];
        old.io.read_block(old_sb1, &mut stale).unwrap();

        let fresh = GefsStore::ream(MemBlockIo::new(8 * 1024 * 1024), "eve").unwrap();
        let mut img = fresh.io;
        assert!(img.write_block(old_sb1, &stale).is_ok());
        let mut loaded = GefsStore::load(img).unwrap();
        assert_eq!(loaded.sb.qgen, 1, "loaded the stale backup instead of the primary");
        // The first sync rewrites the backup, and the volume checks clean.
        loaded.sync().unwrap();
        loaded.check().unwrap();
    }

    #[test]
    fn deterministic_fuzz_upsert_delete_sync_check() {
        let mem = MemBlockIo::new(16 * 1024 * 1024);
        let mut store = GefsStore::ream(mem, "eve").unwrap();
        let (mut main_t, _) = store.open_snap("main").unwrap();
        let mut oracle: BTreeMap<Vec<u8>, Vec<u8>> = BTreeMap::new();

        let mut rng = 0x1234_5678_9abc_def0u64;
        let mut next_u64 = || {
            rng ^= rng << 13;
            rng ^= rng >> 7;
            rng ^= rng << 17;
            rng
        };

        for step in 0..300u32 {
            let mut msgs = Vec::new();
            for _ in 0..8 {
                let r = next_u64();
                let key_id = (r % 250) as u32;
                let k = pack_dkey(42, Some(&format!("k{key_id:03}")));
                if r.trailing_zeros() >= 2 {
                    oracle.remove(&k);
                    msgs.push(Msg {
                        op: ODELETE,
                        k,
                        v: Vec::new(),
                    });
                } else {
                    let vlen = usize::try_from((r >> 8) % 96 + 4).unwrap();
                    let byte = u8::try_from((r >> 16) & 0xff).unwrap();
                    let v = vec![byte; vlen];
                    oracle.insert(k.clone(), v.clone());
                    msgs.push(Msg { op: OINSERT, k, v });
                }
            }
            upsert(&mut store, &mut main_t, msgs).unwrap();
            if step % 60 == 59 {
                store.save_tree(&main_t).unwrap();
                store.sync().unwrap();
                store.check().unwrap();
            }
        }
        store.save_tree(&main_t).unwrap();
        store.sync().unwrap();
        store.check().unwrap();

        let pfx = pack_dkey(42, None);
        let got = scan_prefix(&mut store, &main_t, &pfx).unwrap();
        assert_eq!(got.len(), oracle.len());
        for (k, v) in got {
            assert_eq!(oracle.get(&k), Some(&v));
        }

        // Exercise KDAT data-block reference verification in check().
        let mut dblk = [0u8; BLKSZ];
        dblk[0..11].copy_from_slice(b"hello gefs!");
        let dbp = store.write_data_block(main_t.tgen, &dblk).unwrap();
        let dk = pack_dat_key(99, 0).to_vec();
        assert_eq!(dk[0], KDAT);
        assert_eq!(pfx[0], KENT);
        upsert(
            &mut store,
            &mut main_t,
            vec![Msg {
                op: OINSERT,
                k: dk,
                v: dbp.pack().to_vec(),
            }],
        )
        .unwrap();
        store.save_tree(&main_t).unwrap();
        store.sync().unwrap();
        let rep = store.check().unwrap();
        assert_eq!(rep.data_blocks, 2); // adm/users + our test data block
    }
}

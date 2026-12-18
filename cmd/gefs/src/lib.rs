//! `gefs` 9P2000 file system server over [`gefs::GefsFs`].

#![cfg_attr(not(test), no_std)]

extern crate alloc;

use alloc::format;
use alloc::string::String;

use abi::{Dir, QTDIR, QTFILE, Qid};
use gefs::{BlockIo, GefsError, GefsFs, NodeKind, Xdir};
use ninep::srv::{Fs, Result as SrvResult, Stat};
use ninep::{ORDWR, OTRUNC, OWRITE};

const NSEC: i64 = 1_000_000_000;

#[allow(clippy::needless_pass_by_value)]
fn map_err(e: GefsError) -> ninep::srv::Ename {
    format!("{e}").into()
}

/// Fid handle inside [`Gefs9p`].
#[derive(Debug, Clone)]
pub struct GefsFile {
    node: NodeKind,
    qid: Qid,
    /// The directory it was found in: removing a file needs write access to it.
    parent: Option<NodeKind>,
}

/// 9P2000 server adapter over [`GefsFs`].
#[derive(Debug)]
pub struct Gefs9p<B: BlockIo> {
    pub fs: GefsFs<B>,
    pub dirty: bool,
    /// Bytes written since the last sync.
    unsynced: u64,
    /// A commit failed where it could not be reported (a clunk).
    pub sync_failed: bool,
}

/// Most data left unsynced before a write forces a commit. It bounds both
/// what a power cut can lose from a long-open file and the block cache.
const SYNC_AFTER_BYTES: u64 = 1 << 20;

impl<B: BlockIo> Gefs9p<B> {
    #[must_use]
    pub const fn new(fs: GefsFs<B>) -> Self {
        Self {
            fs,
            dirty: false,
            unsynced: 0,
            sync_failed: false,
        }
    }

    pub fn sync_if_dirty(&mut self) -> Result<(), GefsError> {
        if self.dirty {
            self.fs.store.sync()?;
            self.dirty = false;
            self.unsynced = 0;
        }
        Ok(())
    }

    /// Plan 9 permission check: `want` is 4 (read), 2 (write) or 1 (execute,
    /// or search for a directory), possibly several. The owner's, the group's
    /// and everyone's bits all count. A user the table does not know is `none`.
    fn allowed(&self, x: &Xdir, uname: &str, want: u32) -> bool {
        let users = &self.fs.users;
        let uid = users.name_to_uid(uname);
        let mut p = x.mode & 7;
        if users.in_group(uid, x.gid) {
            p |= (x.mode >> 3) & 7;
        }
        if uid == x.uid {
            p |= (x.mode >> 6) & 7;
        }
        p & want == want
    }

    /// Fails with "permission denied" unless `node` allows `want` to `uname`.
    /// The virtual `/dump` root has no stored permissions: it is read-only
    /// and open to everyone.
    fn check(&mut self, node: &NodeKind, uname: &str, want: u32) -> SrvResult<()> {
        if matches!(node, NodeKind::DumpRoot) {
            return if want & 2 == 0 {
                Ok(())
            } else {
                Err("permission denied".into())
            };
        }
        let x = self.fs.stat_node(node).map_err(map_err)?;
        if self.allowed(&x, uname, want) {
            Ok(())
        } else {
            Err("permission denied".into())
        }
    }

    fn xdir_to_stat(&self, x: &Xdir) -> Stat {
        let sec = |ns: i64| -> u32 {
            if ns <= 0 {
                0
            } else {
                u32::try_from(ns / NSEC).unwrap_or(u32::MAX)
            }
        };
        Stat {
            qid: Qid {
                path: x.qpath,
                vers: x.qvers,
                ty: x.qtype,
            },
            mode: x.mode,
            atime: sec(x.atime),
            mtime: sec(x.mtime),
            length: x.length,
            name: if x.name.is_empty() {
                String::from("/")
            } else {
                x.name.clone()
            },
            uid: String::from(self.fs.users.uid_to_name(x.uid)),
            gid: String::from(self.fs.users.uid_to_name(x.gid)),
            muid: String::from(self.fs.users.uid_to_name(x.muid)),
        }
    }
}

impl<B: BlockIo> Fs for Gefs9p<B> {
    type File = GefsFile;

    fn attach(&mut self, uname: &str, aname: &str) -> SrvResult<GefsFile> {
        let node = self.fs.attach(aname).map_err(map_err)?;
        let x = self.fs.stat_node(&node).map_err(map_err)?;
        // The administrative tree is for its group (the users table's `adm`).
        if aname == "adm" {
            let uid = self.fs.users.name_to_uid(uname);
            if !self.fs.users.in_group(uid, x.gid) {
                return Err("permission denied".into());
            }
        }
        Ok(GefsFile {
            node,
            parent: None,
            qid: Qid {
                path: x.qpath,
                vers: x.qvers,
                ty: QTDIR,
            },
        })
    }

    fn qid(&self, f: &GefsFile) -> Qid {
        f.qid
    }

    fn walk(&mut self, dir: &GefsFile, name: &str, uname: &str) -> SrvResult<GefsFile> {
        self.check(&dir.node, uname, 1)?;
        let next = self.fs.walk(&dir.node, name).map_err(map_err)?;
        let x = self.fs.stat_node(&next).map_err(map_err)?;
        Ok(GefsFile {
            node: next,
            parent: Some(dir.node.clone()),
            qid: Qid {
                path: x.qpath,
                vers: x.qvers,
                ty: x.qtype,
            },
        })
    }

    fn open(&mut self, f: &GefsFile, mode: u8, uname: &str) -> SrvResult<()> {
        let access = mode & 3;
        let wants_write = access == OWRITE || access == ORDWR || (mode & OTRUNC) != 0;
        let want = match access {
            OWRITE => 2,
            ORDWR => 6,
            3 => 1, // OEXEC
            _ => 4,
        } | if (mode & OTRUNC) != 0 { 2 } else { 0 };
        self.check(&f.node, uname, want)?;
        if wants_write {
            match &f.node {
                NodeKind::DumpRoot => return Err("read-only file system".into()),
                NodeKind::Entry { mutable, .. } if !mutable => return Err("read-only file system".into()),
                NodeKind::Entry { .. } => {}
            }
            if (mode & OTRUNC) != 0 {
                self.fs.truncate(&f.node, 0, uname).map_err(map_err)?;
                self.dirty = true;
            }
        }
        Ok(())
    }

    fn create(&mut self, dir: &GefsFile, name: &str, perm: u32, _mode: u8, uname: &str) -> SrvResult<GefsFile> {
        self.check(&dir.node, uname, 2)?;
        let node = self.fs.create(&dir.node, name, perm, uname).map_err(map_err)?;
        self.dirty = true;
        if (perm & abi::DMDIR) != 0 {
            self.sync_if_dirty().map_err(map_err)?;
        }
        let x = self.fs.stat_node(&node).map_err(map_err)?;
        Ok(GefsFile {
            node,
            parent: Some(dir.node.clone()),
            qid: Qid {
                path: x.qpath,
                vers: x.qvers,
                ty: if (perm & abi::DMDIR) != 0 { QTDIR } else { QTFILE },
            },
        })
    }

    fn read(&mut self, f: &GefsFile, offset: u64, buf: &mut [u8]) -> SrvResult<usize> {
        self.fs.read(&f.node, offset, buf).map_err(map_err)
    }

    fn dirent(&mut self, dir: &GefsFile, index: usize) -> Option<Stat> {
        let entries = self.fs.list_dir(&dir.node).ok()?;
        let x = entries.get(index)?;
        Some(self.xdir_to_stat(x))
    }

    fn write(&mut self, f: &GefsFile, offset: u64, data: &[u8], uname: &str) -> SrvResult<usize> {
        if self.sync_failed {
            // An earlier clunk could not commit: tell the writer instead of
            // piling more data on a disk that is not taking it.
            self.sync_if_dirty().map_err(map_err)?;
            self.sync_failed = false;
        }
        let n = self.fs.write(&f.node, offset, data, uname).map_err(map_err)?;
        self.dirty = true;
        self.unsynced = self.unsynced.saturating_add(n as u64);
        if self.unsynced >= SYNC_AFTER_BYTES {
            self.sync_if_dirty().map_err(map_err)?;
        }
        Ok(n)
    }

    fn stat(&mut self, f: &GefsFile) -> SrvResult<Stat> {
        let x = self.fs.stat_node(&f.node).map_err(map_err)?;
        Ok(self.xdir_to_stat(&x))
    }

    fn wstat(&mut self, f: &GefsFile, d: &Dir<'_>, uname: &str) -> SrvResult<()> {
        let new_name = (!d.name.is_empty()).then_some(d.name);
        let new_mode = (d.mode != u32::MAX).then_some(d.mode);
        let new_len = (d.length != u64::MAX).then_some(d.length);
        let access_time = (d.atime != u32::MAX).then_some(i64::from(d.atime) * NSEC);
        let mod_time = (d.mtime != u32::MAX).then_some(i64::from(d.mtime) * NSEC);
        // As in Plan 9: a rename needs write access to the directory, a new
        // length to the file, and a new mode or time ownership of it.
        if !matches!(f.node, NodeKind::DumpRoot) {
            let x = self.fs.stat_node(&f.node).map_err(map_err)?;
            if new_name.is_some()
                && let Some(parent) = &f.parent
            {
                self.check(parent, uname, 2)?;
            }
            if new_len.is_some() && !self.allowed(&x, uname, 2) {
                return Err("permission denied".into());
            }
            let owner = self.fs.users.name_to_uid(uname) == x.uid;
            if (new_mode.is_some() || access_time.is_some() || mod_time.is_some()) && !owner {
                return Err("permission denied".into());
            }
        }
        let _ = self
            .fs
            .wstat(&f.node, new_name, new_mode, new_len, access_time, mod_time, uname)
            .map_err(map_err)?;
        self.dirty = true;
        self.sync_if_dirty().map_err(map_err)?;
        Ok(())
    }

    fn remove(&mut self, f: &GefsFile, uname: &str) -> SrvResult<()> {
        match &f.parent {
            Some(parent) => self.check(parent, uname, 2)?,
            None => return Err("permission denied".into()),
        }
        self.fs.remove(&f.node).map_err(map_err)?;
        self.dirty = true;
        self.sync_if_dirty().map_err(map_err)?;
        Ok(())
    }

    fn clunk(&mut self, _f: &GefsFile, mode: Option<u8>) {
        if let Some(m) = mode {
            let access = m & 3;
            if (access == OWRITE || access == ORDWR || (m & OTRUNC) != 0) && self.sync_if_dirty().is_err() {
                // Clunk cannot fail. `dirty` stays set, so the next write,
                // clunk or `sync` retries the commit and reports its error.
                self.sync_failed = true;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use alloc::vec;
    use alloc::vec::Vec;
    use core::cell::RefCell;

    use gefs::MemBlockIo;
    use ninep::client::Client;
    use ninep::srv::{Srv, Transport};

    use super::*;

    struct Pipe<'a, F: Fs> {
        srv: &'a RefCell<Srv<F>>,
        out: Vec<u8>,
    }

    impl<F: Fs> Transport for Pipe<'_, F> {
        fn read(&mut self, buf: &mut [u8]) -> SrvResult<usize> {
            let n = buf.len().min(self.out.len());
            buf[..n].copy_from_slice(&self.out[..n]);
            self.out.drain(..n);
            Ok(n)
        }

        fn write(&mut self, buf: &[u8]) -> SrvResult<usize> {
            let mut reply = vec![0u8; 32768];
            let n = self
                .srv
                .borrow_mut()
                .handle(buf, &mut reply)
                .map_err(|_| "9P handle error")?;
            self.out.extend_from_slice(&reply[..n]);
            Ok(buf.len())
        }
    }

    #[test]
    fn ninep_client_files_snapshots_adm_dump_and_remount() {
        let mem = MemBlockIo::new(16 * 1024 * 1024);
        let gfs = GefsFs::ream(mem, "eve").unwrap();
        let srv = RefCell::new(Srv::new(Gefs9p::new(gfs), 16384));
        let mut cli = Client::new(
            Pipe {
                srv: &srv,
                out: Vec::new(),
            },
            16384,
        );
        cli.version().unwrap();

        // 1. Attach main, create a directory & a multi-block 40 KiB file.
        let (main_root, _) = cli.attach(None, "eve", "main").unwrap();
        let d = cli.clone_fid(main_root).unwrap();
        cli.create(d, "src", abi::DMDIR | 0o755, ninep::OREAD).unwrap();
        cli.clunk(d).unwrap();

        let (f, _) = cli.walk(main_root, &["src"]).unwrap();
        cli.create(f, "data.bin", 0o644, ninep::ORDWR).unwrap();
        let big: Vec<u8> = (0..40_000u32).map(|i| ((i * 29) & 0xff) as u8).collect();
        let mut off = 0usize;
        while off < big.len() {
            let take = (big.len() - off).min(8192);
            let n = cli.write(f, off as u64, &big[off..off + take]).unwrap();
            assert_eq!(n, take);
            off += take;
        }
        cli.clunk(f).unwrap();

        // 2. Attach adm, inspect status, take snapshot "s1" via adm/ctl.
        let (adm_root, _) = cli.attach(None, "eve", "adm").unwrap();
        let (st_fid, _) = cli.walk(adm_root, &["status"]).unwrap();
        cli.open(st_fid, ninep::OREAD).unwrap();
        let mut sbuf = [0u8; 512];
        let sn = cli.read(st_fid, 0, &mut sbuf).unwrap();
        let status_txt = core::str::from_utf8(&sbuf[..sn]).unwrap();
        assert!(status_txt.contains("gefs9.00"));
        cli.clunk(st_fid).unwrap();

        let (ctl_fid, _) = cli.walk(adm_root, &["ctl"]).unwrap();
        cli.open(ctl_fid, ninep::OWRITE).unwrap();
        cli.write(ctl_fid, 0, b"snap main s1\nsync\n").unwrap();
        cli.clunk(ctl_fid).unwrap();

        // 3. Overwrite data.bin in main with short string.
        let (f2, _) = cli.walk_path(main_root, "src/data.bin").unwrap();
        cli.open(f2, ninep::OWRITE | ninep::OTRUNC).unwrap();
        cli.write(f2, 0, b"mutated").unwrap();
        cli.clunk(f2).unwrap();

        // 4. Attach dump, verify /dump/s1/src/data.bin still has the original 40 KiB!
        let (dump_root, _) = cli.attach(None, "eve", "dump").unwrap();
        let (snap_f, _) = cli.walk_path(dump_root, "s1/src/data.bin").unwrap();
        cli.open(snap_f, ninep::OREAD).unwrap();
        let mut got = Vec::new();
        let mut rbuf = vec![0u8; 8192];
        loop {
            let n = cli.read(snap_f, got.len() as u64, &mut rbuf).unwrap();
            if n == 0 {
                break;
            }
            got.extend_from_slice(&rbuf[..n]);
        }
        assert_eq!(got, big);
        cli.clunk(snap_f).unwrap();

        // Snapshot tree must reject writes.
        let (ro_f, _) = cli.walk_path(dump_root, "s1/src/data.bin").unwrap();
        assert!(cli.open(ro_f, ninep::OWRITE).is_err());
        cli.clunk(ro_f).unwrap();

        cli.clunk(dump_root).unwrap();
        cli.clunk(adm_root).unwrap();
        cli.clunk(main_root).unwrap();
        drop(cli);

        // 5. Remount raw disk image from scratch & verify check() + persistence!
        let raw = srv.into_inner().fs.fs.store.io.data;
        let mut gfs2 = GefsFs::load(MemBlockIo::from_vec(raw)).unwrap();
        let rep = gfs2.store.check().unwrap();
        assert_eq!(rep.snapshots, 4);
        let mroot = gfs2.attach("main").unwrap();
        let src_dir = gfs2.walk(&mroot, "src").unwrap();
        let df = gfs2.walk(&src_dir, "data.bin").unwrap();
        let mut small = [0u8; 32];
        let n = gfs2.read(&df, 0, &mut small).unwrap();
        assert_eq!(&small[..n], b"mutated");
    }

    /// Overwriting a file over and over must not eat the disk: replaced tree
    /// and data blocks are given back once the next commit makes that safe.
    #[test]
    fn permissions_follow_owner_group_and_other_bits() {
        let mem = MemBlockIo::new(16 * 1024 * 1024);
        let gfs = GefsFs::ream(mem, "eve").unwrap();
        let srv = RefCell::new(Srv::new(Gefs9p::new(gfs), 16384));
        let mut cli = Client::new(
            Pipe {
                srv: &srv,
                out: Vec::new(),
            },
            16384,
        );
        cli.version().unwrap();
        let (eve, _) = cli.attach(None, "eve", "main").unwrap();
        for (name, perm) in [("secret", 0o600u32), ("shared", 0o644)] {
            let f = cli.clone_fid(eve).unwrap();
            cli.create(f, name, perm, ninep::OWRITE).unwrap();
            cli.write(f, 0, b"data").unwrap();
            cli.clunk(f).unwrap();
        }

        // A user the table does not know is `none`: other bits only.
        let (nobody, _) = cli.attach(None, "mallory", "main").unwrap();
        let (f, _) = cli.walk(nobody, &["secret"]).unwrap();
        assert!(cli.open(f, ninep::OREAD).is_err(), "read of a 0600 file");
        let (f, _) = cli.walk(nobody, &["shared"]).unwrap();
        assert!(cli.open(f, ninep::OWRITE).is_err(), "write of a 0644 file");
        assert!(cli.open(f, ninep::OWRITE | ninep::OTRUNC).is_err());
        let (f, _) = cli.walk(nobody, &["shared"]).unwrap();
        cli.open(f, ninep::OREAD).expect("read of a 0644 file");
        let f = cli.clone_fid(nobody).unwrap();
        assert!(cli.create(f, "mine", 0o644, ninep::OWRITE).is_err(), "create in /");
        let (f, _) = cli.walk(nobody, &["shared"]).unwrap();
        assert!(cli.remove(f).is_err(), "remove from /");
        // Only the owner changes the mode.
        let (f, _) = cli.walk(nobody, &["shared"]).unwrap();
        let mut d = abi::Dir::DONT_TOUCH;
        d.mode = 0o666;
        assert!(cli.wstat(f, &d).is_err(), "chmod by a stranger");
        // The administrative tree is for the adm group.
        assert!(cli.attach(None, "mallory", "adm").is_err(), "attach adm");
        cli.attach(None, "eve", "adm").expect("eve is in adm");

        // The owner still can do all of it.
        let (f, _) = cli.walk(eve, &["secret"]).unwrap();
        cli.open(f, ninep::OREAD).unwrap();
        let (f, _) = cli.walk(eve, &["shared"]).unwrap();
        cli.remove(f).unwrap();
    }

    #[test]
    fn rewriting_a_file_reclaims_blocks() {
        let mem = MemBlockIo::new(16 * 1024 * 1024);
        let gfs = GefsFs::ream(mem, "eve").unwrap();
        let srv = RefCell::new(Srv::new(Gefs9p::new(gfs), 16384));
        let mut cli = Client::new(
            Pipe {
                srv: &srv,
                out: Vec::new(),
            },
            16384,
        );
        cli.version().unwrap();
        let (root, _) = cli.attach(None, "eve", "main").unwrap();
        let f = cli.clone_fid(root).unwrap();
        cli.create(f, "log", 0o644, ninep::ORDWR).unwrap();
        cli.clunk(f).unwrap();

        // 400 saves of 64 KiB would need ~50 MiB if nothing were reclaimed.
        let mut free_after_first = 0;
        for round in 0..400u32 {
            let payload = vec![u8::try_from(round & 0xff).unwrap(); 64 * 1024];
            let (f, _) = cli.walk(root, &["log"]).unwrap();
            cli.open(f, ninep::OWRITE | ninep::OTRUNC).unwrap();
            let mut off = 0;
            while off < payload.len() {
                off += cli.write(f, off as u64, &payload[off..off + 8192]).unwrap();
            }
            cli.clunk(f).unwrap();
            let free = srv.borrow().fs.fs.store.space_stats().2;
            {
                let raw = srv.borrow().fs.fs.store.io.data.clone();
                if let Err(e) = GefsFs::load(MemBlockIo::from_vec(raw)) {
                    panic!("round {round}: committed image does not reload: {e}");
                }
            }
            if round == 3 {
                free_after_first = free;
            }
            if round > 3 {
                // Each arena may hold a short log chain (one block per sync
                // that touched it) until compaction: that is the slack.
                let st = srv.borrow();
                let st = &st.fs.fs.store;
                let slack = (st.arenas.len() as u64) * (st.log_compress_at as u64 + 2) * 16384;
                assert!(
                    free + slack >= free_after_first,
                    "round {round}: free {free} fell far below {free_after_first}"
                );
            }
        }
        let (f, _) = cli.walk(root, &["log"]).unwrap();
        cli.open(f, ninep::OREAD).unwrap();
        let mut got = vec![0u8; 8192];
        let n = cli.read(f, 0, &mut got).unwrap();
        assert_eq!(&got[..n], &vec![143u8; n][..]);
        cli.clunk(f).unwrap();
        cli.clunk(root).unwrap();
        drop(cli);
        let raw = srv.into_inner().fs.fs.store.io.data;
        let mut again = GefsFs::load(MemBlockIo::from_vec(raw)).unwrap();
        again.store.check().unwrap();
    }
}

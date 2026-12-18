//! High-level `gefs` filesystem layer: `adm/users` parser, `adm/{ctl,status}`,
//! `dump` virtual snapshot directory, file/directory CRUD, and tree population.

use alloc::collections::BTreeMap;
use alloc::format;
use alloc::string::String;
use alloc::vec;
use alloc::vec::Vec;
use core::fmt::Write as _;

use crate::format::{
    BLKSZ, BLKSZ_U64, Bptr, LMUT, Msg, ODELETE, OINSERT, QADMROOT, QADMUSER, QCTL, QDUMP, QSTATUS, TreeMeta, Xdir,
    pack_dat_key, pack_dkey, pack_up_key,
};
use crate::io::{BlockIo, GefsError};
use crate::store::GefsStore;
use crate::tree::{lookup, scan_prefix, upsert};

pub const DMDIR: u32 = 0x8000_0000;
pub const QTDIR: u8 = 0x80;
pub const QTFILE: u8 = 0x00;

/// Parsed Plan 9 `/adm/users` table (`id:name:leader:members`).
#[derive(Debug, Clone)]
pub struct UserTable {
    by_id: BTreeMap<i32, String>,
    by_name: BTreeMap<String, i32>,
    /// Members of each group: its leader and the names listed after it.
    groups: BTreeMap<i32, alloc::collections::BTreeSet<i32>>,
}

impl Default for UserTable {
    fn default() -> Self {
        Self::parse("-1:adm::eve\n0:none::\n1:eve:eve:\n")
    }
}

impl UserTable {
    /// Parses a Plan 9 `adm/users` text file.
    #[must_use]
    pub fn parse(text: &str) -> Self {
        let mut by_id = BTreeMap::new();
        let mut by_name = BTreeMap::new();
        let mut lists: Vec<(i32, String, String)> = Vec::new();
        for line in text.lines() {
            let line = line.trim();
            if line.is_empty() || line.starts_with('#') {
                continue;
            }
            let mut parts = line.split(':');
            let (Some(id_s), Some(name)) = (parts.next(), parts.next()) else {
                continue;
            };
            let leader = parts.next().unwrap_or("");
            let members = parts.next().unwrap_or("");
            if let Ok(id) = id_s.parse::<i32>()
                && !name.is_empty()
            {
                by_id.insert(id, String::from(name));
                by_name.insert(String::from(name), id);
                lists.push((id, String::from(leader), String::from(members)));
            }
        }
        let mut groups: BTreeMap<i32, alloc::collections::BTreeSet<i32>> = BTreeMap::new();
        for (gid, leader, members) in lists {
            let set = groups.entry(gid).or_default();
            for n in core::iter::once(leader.as_str()).chain(members.split(',')) {
                if let Some(&uid) = by_name.get(n.trim()) {
                    set.insert(uid);
                }
            }
        }
        Self { by_id, by_name, groups }
    }

    /// True if `uid` belongs to group `gid`: it is that id itself (every user
    /// is in the group of its own name), or the group's leader or a member.
    #[must_use]
    pub fn in_group(&self, uid: i32, gid: i32) -> bool {
        uid == gid || self.groups.get(&gid).is_some_and(|g| g.contains(&uid))
    }

    #[must_use]
    pub fn uid_to_name(&self, uid: i32) -> &str {
        self.by_id.get(&uid).map_or("none", String::as_str)
    }

    #[must_use]
    pub fn name_to_uid(&self, name: &str) -> i32 {
        self.by_name.get(name).copied().unwrap_or(0)
    }
}

/// Identifies a file or directory inside a mounted `gefs` tree.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum NodeKind {
    /// Virtual `/dump` root directory listing all snapshots.
    DumpRoot,
    /// Real file or directory inside snapshot `snap_label`.
    Entry {
        snap: String,
        mutable: bool,
        parent_qpath: i64,
        name: String,
        qpath: u64,
        is_dir: bool,
    },
}

/// High-level stateful `gefs` filesystem wrapping [`GefsStore`].
#[derive(Debug)]
pub struct GefsFs<B: BlockIo> {
    pub store: GefsStore<B>,
    pub users: UserTable,
    pub halted: bool,
}

impl<B: BlockIo> GefsFs<B> {
    /// Wraps an already loaded or reamed [`GefsStore`] and loads `adm/users`.
    pub fn new(store: GefsStore<B>) -> Result<Self, GefsError> {
        let mut fs = Self {
            store,
            users: UserTable::default(),
            halted: false,
        };
        let _ = fs.reload_users();
        Ok(fs)
    }

    /// Formats `io` with `ream_user` and opens a [`GefsFs`].
    pub fn ream(io: B, ream_user: &str) -> Result<Self, GefsError> {
        Self::new(GefsStore::ream(io, ream_user)?)
    }

    /// Loads an existing `gefs` volume from `io`.
    pub fn load(io: B) -> Result<Self, GefsError> {
        Self::new(GefsStore::load(io)?)
    }

    /// Reloads the user table from `adm/users`.
    pub fn reload_users(&mut self) -> Result<(), GefsError> {
        let (adm, _) = self.store.open_snap("adm")?;
        let key = pack_dkey(QADMROOT.cast_signed(), Some("users"));
        let Some(val) = lookup(&mut self.store, &adm, &key)? else {
            return Ok(());
        };
        let xdir = Xdir::unpack_kv(&key, &val)?;
        let len = usize::try_from(xdir.length).unwrap_or(0);
        let mut buf = vec![0u8; len];
        let n = self.read_file_bytes(&adm, QADMUSER, xdir.length, 0, &mut buf)?;
        if let Ok(s) = core::str::from_utf8(&buf[..n]) {
            self.users = UserTable::parse(s);
        }
        Ok(())
    }

    /// Attaches to tree `aname` (`""` / `"main"`, `"adm"`, `"dump"`, `"empty"`,
    /// or any snapshot label).
    pub fn attach(&mut self, aname: &str) -> Result<NodeKind, GefsError> {
        let label = if aname.is_empty() { "main" } else { aname };
        if label == "dump" {
            return Ok(NodeKind::DumpRoot);
        }
        let (tree, flag) = self.store.open_snap(label)?;
        let rkey = pack_dkey(-1, Some(""));
        let rval = lookup(&mut self.store, &tree, &rkey)?.ok_or(GefsError::NotFound)?;
        let xdir = Xdir::unpack_kv(&rkey, &rval)?;
        Ok(NodeKind::Entry {
            snap: String::from(label),
            mutable: (flag & LMUT) != 0,
            parent_qpath: -1,
            name: String::new(),
            qpath: xdir.qpath,
            is_dir: true,
        })
    }

    /// Returns the [`Xdir`] metadata for `node`.
    pub fn stat_node(&mut self, node: &NodeKind) -> Result<Xdir, GefsError> {
        match node {
            NodeKind::DumpRoot => Ok(Xdir::new(QDUMP, "dump", QTDIR, DMDIR | 0o555, 0)),
            NodeKind::Entry {
                snap,
                parent_qpath,
                name,
                ..
            } => {
                let (tree, _) = self.store.open_snap(snap)?;
                let key = pack_dkey(*parent_qpath, Some(name));
                let val = lookup(&mut self.store, &tree, &key)?.ok_or(GefsError::NotFound)?;
                let mut x = Xdir::unpack_kv(&key, &val)?;
                if x.qpath == QSTATUS {
                    x.length = self.format_status().len() as u64;
                }
                Ok(x)
            }
        }
    }

    /// Walks one path element `elem` from directory `dir`.
    pub fn walk(&mut self, dir: &NodeKind, elem: &str) -> Result<NodeKind, GefsError> {
        match dir {
            NodeKind::DumpRoot => {
                if elem == ".." {
                    return Ok(NodeKind::DumpRoot);
                }
                // Walk into read-only snapshot `elem`.
                let (tree, _) = self.store.open_snap(elem)?;
                let rkey = pack_dkey(-1, Some(""));
                let rval = lookup(&mut self.store, &tree, &rkey)?.ok_or(GefsError::NotFound)?;
                let xdir = Xdir::unpack_kv(&rkey, &rval)?;
                Ok(NodeKind::Entry {
                    snap: String::from(elem),
                    mutable: false,
                    parent_qpath: -1,
                    name: String::new(),
                    qpath: xdir.qpath,
                    is_dir: true,
                })
            }
            NodeKind::Entry {
                snap,
                mutable,
                parent_qpath,
                qpath,
                is_dir,
                ..
            } => {
                if !is_dir {
                    return Err(GefsError::InvalidArg(String::from("not a directory")));
                }
                let (tree, _) = self.store.open_snap(snap)?;
                if elem == ".." {
                    if *parent_qpath < 0 {
                        return Ok(dir.clone());
                    }
                    let up_key = pack_up_key((*parent_qpath).cast_unsigned());
                    let parent_dkey = lookup(&mut self.store, &tree, &up_key)?.ok_or(GefsError::NotFound)?;
                    let parent_val = lookup(&mut self.store, &tree, &parent_dkey)?.ok_or(GefsError::NotFound)?;
                    let (gp_qpath, pname) = crate::format::unpack_dkey(&parent_dkey)?;
                    let px = Xdir::unpack_kv(&parent_dkey, &parent_val)?;
                    return Ok(NodeKind::Entry {
                        snap: snap.clone(),
                        mutable: *mutable,
                        parent_qpath: gp_qpath,
                        name: pname,
                        qpath: px.qpath,
                        is_dir: true,
                    });
                }
                let child_key = pack_dkey(qpath.cast_signed(), Some(elem));
                let child_val = lookup(&mut self.store, &tree, &child_key)?.ok_or(GefsError::NotFound)?;
                let x = Xdir::unpack_kv(&child_key, &child_val)?;
                Ok(NodeKind::Entry {
                    snap: snap.clone(),
                    mutable: *mutable,
                    parent_qpath: qpath.cast_signed(),
                    name: String::from(elem),
                    qpath: x.qpath,
                    is_dir: (x.mode & DMDIR) != 0,
                })
            }
        }
    }

    /// Lists all directory entries of `dir`.
    pub fn list_dir(&mut self, dir: &NodeKind) -> Result<Vec<Xdir>, GefsError> {
        match dir {
            NodeKind::DumpRoot => {
                let labels = self.store.list_labels()?;
                let mut out = Vec::with_capacity(labels.len());
                for (name, tgen, _) in labels {
                    #[allow(clippy::cast_sign_loss)]
                    let qpath = (QDUMP ^ 0x1000) + (tgen as u64);
                    out.push(Xdir::new(qpath, &name, QTDIR, DMDIR | 0o555, 0));
                }
                Ok(out)
            }
            NodeKind::Entry {
                snap, qpath, is_dir, ..
            } => {
                if !is_dir {
                    return Err(GefsError::InvalidArg(String::from("not a directory")));
                }
                let (tree, _) = self.store.open_snap(snap)?;
                let pfx = pack_dkey(qpath.cast_signed(), None);
                let rows = scan_prefix(&mut self.store, &tree, &pfx)?;
                let mut out = Vec::with_capacity(rows.len());
                for (k, v) in rows {
                    let mut x = Xdir::unpack_kv(&k, &v)?;
                    if x.qpath == QSTATUS {
                        x.length = self.format_status().len() as u64;
                    }
                    out.push(x);
                }
                // Sort alphabetically by name for clean directory listings.
                out.sort_by(|a, b| a.name.cmp(&b.name));
                Ok(out)
            }
        }
    }

    /// Creates a file or directory `name` inside `dir`.
    pub fn create(&mut self, dir: &NodeKind, name: &str, mode: u32, uname: &str) -> Result<NodeKind, GefsError> {
        if self.halted {
            return Err(GefsError::ReadOnly);
        }
        if name.is_empty() || name == "." || name == ".." || name.contains('/') {
            return Err(GefsError::InvalidArg(String::from("illegal file name")));
        }
        let NodeKind::Entry {
            snap,
            mutable,
            qpath: dir_qpath,
            is_dir,
            ..
        } = dir
        else {
            return Err(GefsError::ReadOnly);
        };
        if !mutable {
            return Err(GefsError::ReadOnly);
        }
        if !is_dir {
            return Err(GefsError::InvalidArg(String::from("not a directory")));
        }
        let (mut tree, _) = self.store.open_snap(snap)?;
        let key = pack_dkey(dir_qpath.cast_signed(), Some(name));
        if lookup(&mut self.store, &tree, &key)?.is_some() {
            return Err(GefsError::AlreadyExists);
        }

        let new_qpath = self.store.alloc_qid();
        let uid = self.users.name_to_uid(uname);
        let child_is_dir = (mode & DMDIR) != 0;
        let mut xdir = Xdir::new(new_qpath, name, if child_is_dir { QTDIR } else { QTFILE }, mode, 0);
        xdir.uid = uid;
        xdir.gid = uid;
        xdir.muid = uid;

        let mut msgs = vec![Msg {
            op: OINSERT,
            k: key.clone(),
            v: xdir.pack_val().to_vec(),
        }];
        if child_is_dir {
            msgs.push(Msg {
                op: OINSERT,
                k: pack_up_key(new_qpath).to_vec(),
                v: key,
            });
        }
        upsert(&mut self.store, &mut tree, msgs)?;
        self.store.save_tree(&tree)?;

        Ok(NodeKind::Entry {
            snap: snap.clone(),
            mutable: true,
            parent_qpath: dir_qpath.cast_signed(),
            name: String::from(name),
            qpath: new_qpath,
            is_dir: child_is_dir,
        })
    }

    fn read_file_bytes(
        &mut self,
        tree: &TreeMeta,
        qpath: u64,
        file_len: u64,
        offset: u64,
        buf: &mut [u8],
    ) -> Result<usize, GefsError> {
        if offset >= file_len || buf.is_empty() {
            return Ok(0);
        }
        #[allow(clippy::cast_possible_truncation)]
        let want = (file_len - offset).min(buf.len() as u64) as usize;
        let mut done = 0usize;
        while done < want {
            let cur = offset + done as u64;
            let blk_off = cur - (cur % BLKSZ_U64);
            #[allow(clippy::cast_possible_truncation)]
            let in_blk = (cur % BLKSZ_U64) as usize;
            let take = (want - done).min(BLKSZ - in_blk);

            let dk = pack_dat_key(qpath, blk_off);
            if let Some(bp_bytes) = lookup(&mut self.store, tree, &dk)? {
                let bp = Bptr::unpack(&bp_bytes)?;
                let blk = self.store.read_data_block(bp)?;
                buf[done..done + take].copy_from_slice(&blk[in_blk..in_blk + take]);
            } else {
                // Sparse hole reads as zeros.
                buf[done..done + take].fill(0);
            }
            done += take;
        }
        Ok(done)
    }

    /// Reads bytes from file `node` at `offset`.
    pub fn read(&mut self, node: &NodeKind, offset: u64, buf: &mut [u8]) -> Result<usize, GefsError> {
        let NodeKind::Entry {
            snap,
            parent_qpath,
            name,
            qpath,
            is_dir,
            ..
        } = node
        else {
            return Err(GefsError::InvalidArg(String::from("file is a directory")));
        };
        if *is_dir {
            return Err(GefsError::InvalidArg(String::from("file is a directory")));
        }
        if *qpath == QSTATUS {
            let text = self.format_status();
            let bytes = text.as_bytes();
            let off = usize::try_from(offset).unwrap_or(bytes.len());
            if off >= bytes.len() {
                return Ok(0);
            }
            let take = (bytes.len() - off).min(buf.len());
            buf[..take].copy_from_slice(&bytes[off..off + take]);
            return Ok(take);
        }
        if *qpath == QCTL {
            return Ok(0);
        }
        let (tree, _) = self.store.open_snap(snap)?;
        let key = pack_dkey(*parent_qpath, Some(name));
        let val = lookup(&mut self.store, &tree, &key)?.ok_or(GefsError::NotFound)?;
        let xdir = Xdir::unpack_kv(&key, &val)?;
        self.read_file_bytes(&tree, *qpath, xdir.length, offset, buf)
    }

    /// Writes `data` to `node` at `offset` (or executes `adm/ctl` commands).
    pub fn write(&mut self, node: &NodeKind, offset: u64, data: &[u8], uname: &str) -> Result<usize, GefsError> {
        if self.halted {
            return Err(GefsError::ReadOnly);
        }
        let NodeKind::Entry {
            snap,
            mutable,
            parent_qpath,
            name,
            qpath,
            is_dir,
        } = node
        else {
            return Err(GefsError::ReadOnly);
        };
        if !mutable {
            return Err(GefsError::ReadOnly);
        }
        if *is_dir {
            return Err(GefsError::InvalidArg(String::from("file is a directory")));
        }
        if *qpath == QCTL {
            let cmd = core::str::from_utf8(data).map_err(|_| GefsError::InvalidArg(String::from("bad ctl utf8")))?;
            self.exec_ctl(cmd)?;
            return Ok(data.len());
        }
        if *qpath == QSTATUS {
            return Err(GefsError::ReadOnly);
        }
        if data.is_empty() {
            return Ok(0);
        }

        let (mut tree, _) = self.store.open_snap(snap)?;
        let key = pack_dkey(*parent_qpath, Some(name));
        let val = lookup(&mut self.store, &tree, &key)?.ok_or(GefsError::NotFound)?;
        let mut xdir = Xdir::unpack_kv(&key, &val)?;

        let mut msgs = Vec::new();
        let mut replaced: Vec<Bptr> = Vec::new();
        let mut done = 0usize;
        while done < data.len() {
            let cur = offset + done as u64;
            let blk_off = cur - (cur % BLKSZ_U64);
            #[allow(clippy::cast_possible_truncation)]
            let in_blk = (cur % BLKSZ_U64) as usize;
            let take = (data.len() - done).min(BLKSZ - in_blk);

            let dk = pack_dat_key(*qpath, blk_off);
            let old = lookup(&mut self.store, &tree, &dk)?
                .map(|b| Bptr::unpack(&b))
                .transpose()?;
            let mut blk = if in_blk == 0 && take == BLKSZ {
                [0u8; BLKSZ]
            } else if let Some(bp) = old {
                self.store.read_data_block(bp)?
            } else {
                [0u8; BLKSZ]
            };
            replaced.extend(old);
            blk[in_blk..in_blk + take].copy_from_slice(&data[done..done + take]);
            let new_bp = self.store.write_data_block(tree.tgen, &blk)?;
            msgs.push(Msg {
                op: OINSERT,
                k: dk.to_vec(),
                v: new_bp.pack().to_vec(),
            });
            done += take;
        }

        let new_end = offset.saturating_add(data.len() as u64);
        if new_end > xdir.length {
            xdir.length = new_end;
        }
        xdir.qvers = xdir.qvers.wrapping_add(1);
        xdir.muid = self.users.name_to_uid(uname);
        msgs.push(Msg {
            op: OINSERT,
            k: key,
            v: xdir.pack_val().to_vec(),
        });

        upsert(&mut self.store, &mut tree, msgs)?;
        self.store.save_tree(&tree)?;
        for bp in replaced {
            self.store.retire_data_block(&tree, bp);
        }

        if *qpath == QADMUSER {
            let _ = self.reload_users();
        }
        Ok(data.len())
    }

    /// Truncates file `node` to `new_len` bytes.
    pub fn truncate(&mut self, node: &NodeKind, new_len: u64, uname: &str) -> Result<(), GefsError> {
        if self.halted {
            return Err(GefsError::ReadOnly);
        }
        let NodeKind::Entry {
            snap,
            mutable,
            parent_qpath,
            name,
            qpath,
            is_dir,
        } = node
        else {
            return Err(GefsError::ReadOnly);
        };
        if !mutable {
            return Err(GefsError::ReadOnly);
        }
        if *is_dir {
            return Err(GefsError::InvalidArg(String::from("file is a directory")));
        }
        if *qpath == QCTL || *qpath == QSTATUS {
            return Ok(());
        }

        let (mut tree, _) = self.store.open_snap(snap)?;
        let key = pack_dkey(*parent_qpath, Some(name));
        let val = lookup(&mut self.store, &tree, &key)?.ok_or(GefsError::NotFound)?;
        let mut xdir = Xdir::unpack_kv(&key, &val)?;

        let mut msgs = Vec::new();
        let mut replaced: Vec<Bptr> = Vec::new();
        if new_len < xdir.length {
            // Delete all data blocks starting at or past new_len.
            let mut pfx = [0u8; 9];
            pfx[0] = crate::format::KDAT;
            pfx[1..9].copy_from_slice(&qpath.to_be_bytes());
            let rows = scan_prefix(&mut self.store, &tree, &pfx)?;
            let keep_blk = new_len - (new_len % BLKSZ_U64);
            let tail_rem = usize::try_from(new_len % BLKSZ_U64).unwrap_or(0);
            for (k, v) in rows {
                if k.len() == 17 {
                    let boff = u64::from_be_bytes(k[9..17].try_into().expect("8"));
                    if boff > keep_blk || (boff == keep_blk && tail_rem == 0) {
                        replaced.push(Bptr::unpack(&v)?);
                        msgs.push(Msg {
                            op: ODELETE,
                            k,
                            v: Vec::new(),
                        });
                    } else if boff == keep_blk && tail_rem > 0 {
                        let bp = Bptr::unpack(&v)?;
                        replaced.push(bp);
                        let mut blk = self.store.read_data_block(bp)?;
                        blk[tail_rem..].fill(0);
                        let new_bp = self.store.write_data_block(tree.tgen, &blk)?;
                        msgs.push(Msg {
                            op: OINSERT,
                            k,
                            v: new_bp.pack().to_vec(),
                        });
                    }
                }
            }
        }
        xdir.length = new_len;
        xdir.qvers = xdir.qvers.wrapping_add(1);
        xdir.muid = self.users.name_to_uid(uname);
        msgs.push(Msg {
            op: OINSERT,
            k: key,
            v: xdir.pack_val().to_vec(),
        });
        upsert(&mut self.store, &mut tree, msgs)?;
        self.store.save_tree(&tree)?;
        for bp in replaced {
            self.store.retire_data_block(&tree, bp);
        }
        Ok(())
    }

    /// Removes file or empty directory `node`.
    pub fn remove(&mut self, node: &NodeKind) -> Result<(), GefsError> {
        if self.halted {
            return Err(GefsError::ReadOnly);
        }
        let NodeKind::Entry {
            snap,
            mutable,
            parent_qpath,
            name,
            qpath,
            is_dir,
        } = node
        else {
            return Err(GefsError::ReadOnly);
        };
        if !mutable || *parent_qpath < 0 {
            return Err(GefsError::ReadOnly);
        }
        if *qpath == QCTL || *qpath == QSTATUS || *qpath == QADMUSER {
            return Err(GefsError::ReadOnly);
        }
        let (mut tree, _) = self.store.open_snap(snap)?;
        if *is_dir {
            let pfx = pack_dkey(qpath.cast_signed(), None);
            if !scan_prefix(&mut self.store, &tree, &pfx)?.is_empty() {
                return Err(GefsError::InvalidArg(String::from("directory not empty")));
            }
        }

        let key = pack_dkey(*parent_qpath, Some(name));
        let mut replaced: Vec<Bptr> = Vec::new();
        let mut msgs = vec![Msg {
            op: ODELETE,
            k: key,
            v: Vec::new(),
        }];
        if *is_dir {
            msgs.push(Msg {
                op: ODELETE,
                k: pack_up_key(*qpath).to_vec(),
                v: Vec::new(),
            });
        } else {
            let mut pfx = [0u8; 9];
            pfx[0] = crate::format::KDAT;
            pfx[1..9].copy_from_slice(&qpath.to_be_bytes());
            for (k, v) in scan_prefix(&mut self.store, &tree, &pfx)? {
                if let Ok(bp) = Bptr::unpack(&v) {
                    replaced.push(bp);
                }
                msgs.push(Msg {
                    op: ODELETE,
                    k,
                    v: Vec::new(),
                });
            }
        }
        upsert(&mut self.store, &mut tree, msgs)?;
        self.store.save_tree(&tree)?;
        for bp in replaced {
            self.store.retire_data_block(&tree, bp);
        }
        Ok(())
    }

    /// Updates metadata (`name`, `mode`, `length`, `atime`, `mtime`) for `node`.
    #[allow(clippy::too_many_arguments)]
    pub fn wstat(
        &mut self,
        node: &NodeKind,
        new_name: Option<&str>,
        new_mode: Option<u32>,
        new_len: Option<u64>,
        access_time: Option<i64>,
        mod_time: Option<i64>,
        uname: &str,
    ) -> Result<NodeKind, GefsError> {
        if self.halted {
            return Err(GefsError::ReadOnly);
        }
        let NodeKind::Entry {
            snap,
            mutable,
            parent_qpath,
            name,
            qpath,
            is_dir,
        } = node
        else {
            return Err(GefsError::ReadOnly);
        };
        if !mutable {
            return Err(GefsError::ReadOnly);
        }

        if let Some(len) = new_len
            && !is_dir
        {
            self.truncate(node, len, uname)?;
        }

        let (mut tree, _) = self.store.open_snap(snap)?;
        let old_key = pack_dkey(*parent_qpath, Some(name));
        let val = lookup(&mut self.store, &tree, &old_key)?.ok_or(GefsError::NotFound)?;
        let mut xdir = Xdir::unpack_kv(&old_key, &val)?;

        if let Some(m) = new_mode {
            xdir.mode = if *is_dir { (m & 0o777) | DMDIR } else { m & 0o777 };
        }
        if let Some(a) = access_time {
            xdir.atime = a;
        }
        if let Some(m) = mod_time {
            xdir.mtime = m;
        }

        let mut final_name = name.clone();
        let mut msgs = Vec::new();
        if let Some(nn) = new_name
            && !nn.is_empty()
            && nn != name
        {
            if *parent_qpath < 0 || nn == "." || nn == ".." || nn.contains('/') {
                return Err(GefsError::InvalidArg(String::from("illegal rename")));
            }
            let new_key = pack_dkey(*parent_qpath, Some(nn));
            if lookup(&mut self.store, &tree, &new_key)?.is_some() {
                return Err(GefsError::AlreadyExists);
            }
            xdir.name = String::from(nn);
            msgs.push(Msg {
                op: ODELETE,
                k: old_key,
                v: Vec::new(),
            });
            msgs.push(Msg {
                op: OINSERT,
                k: new_key.clone(),
                v: xdir.pack_val().to_vec(),
            });
            if *is_dir {
                msgs.push(Msg {
                    op: OINSERT,
                    k: pack_up_key(*qpath).to_vec(),
                    v: new_key,
                });
            }
            final_name = String::from(nn);
        } else {
            msgs.push(Msg {
                op: OINSERT,
                k: old_key,
                v: xdir.pack_val().to_vec(),
            });
        }

        upsert(&mut self.store, &mut tree, msgs)?;
        self.store.save_tree(&tree)?;

        Ok(NodeKind::Entry {
            snap: snap.clone(),
            mutable: true,
            parent_qpath: *parent_qpath,
            name: final_name,
            qpath: *qpath,
            is_dir: *is_dir,
        })
    }

    /// Executes one or more newline-separated `adm/ctl` commands
    /// (`sync`, `snap [-m] <old> <new>`, `snap -d <label>`, `check`, `users`, `halt`).
    pub fn exec_ctl(&mut self, text: &str) -> Result<(), GefsError> {
        for line in text.lines() {
            let words: Vec<&str> = line.split_ascii_whitespace().collect();
            match words.as_slice() {
                [] => {}
                ["sync"] => {
                    self.store.sync()?;
                }
                ["snap", "-d", label] => {
                    self.store.delete_label(label)?;
                    self.store.sync()?;
                }
                ["snap", "-m", old, new] => {
                    self.store.sync()?;
                    self.store.snapshot(old, new, true)?;
                    self.store.sync()?;
                }
                ["snap", old, new] => {
                    self.store.sync()?;
                    self.store.snapshot(old, new, false)?;
                    self.store.sync()?;
                }
                ["gc"] => {
                    let _ = self.store.gc()?;
                }
                ["check"] => {
                    self.store.sync()?;
                    let _ = self.store.check()?;
                }
                ["users"] => {
                    self.reload_users()?;
                }
                ["halt"] => {
                    self.store.sync()?;
                    self.halted = true;
                }
                _ => {
                    return Err(GefsError::InvalidArg(format!("unknown gefs ctl: {line}")));
                }
            }
        }
        Ok(())
    }

    /// Formats `adm/status` output.
    #[must_use]
    pub fn format_status(&mut self) -> String {
        let (total, used, free) = self.store.space_stats();
        let labels = self.store.list_labels().unwrap_or_default();
        let mut out = String::new();
        let _ = writeln!(out, "gefs9.00 blksz={BLKSZ} arenas={}", self.store.arenas.len());
        let _ = writeln!(out, "space total={total} used={used} free={free}");
        let _ = writeln!(
            out,
            "gen qgen={} nextgen={} nextqid={}",
            self.store.sb.qgen, self.store.sb.nextgen, self.store.sb.nextqid
        );
        for (name, tgen, flag) in labels {
            let kind = if (flag & LMUT) != 0 { "rw" } else { "ro" };
            let _ = writeln!(out, "snap {name} gen={tgen} mode={kind}");
        }
        out
    }

    /// Host/builder helper: creates parent directories as needed and writes
    /// `data` to `path` (e.g. `"amd64/bin/rc"`) inside snapshot `snap`.
    pub fn populate_file(
        &mut self,
        snap: &str,
        path: &str,
        mode: u32,
        data: &[u8],
        uname: &str,
    ) -> Result<(), GefsError> {
        let mut cur = self.attach(snap)?;
        let parts: Vec<&str> = path.split('/').filter(|p| !p.is_empty()).collect();
        let Some((&file, dirs)) = parts.split_last() else {
            return Err(GefsError::InvalidArg(String::from("empty path")));
        };
        for &d in dirs {
            cur = match self.walk(&cur, d) {
                Ok(n) => n,
                Err(GefsError::NotFound) => self.create(&cur, d, DMDIR | 0o755, uname)?,
                Err(e) => return Err(e),
            };
        }
        let node = match self.walk(&cur, file) {
            Ok(n) => {
                self.truncate(&n, 0, uname)?;
                n
            }
            Err(GefsError::NotFound) => self.create(&cur, file, mode & 0o777, uname)?,
            Err(e) => return Err(e),
        };
        if !data.is_empty() {
            let _ = self.write(&node, 0, data, uname)?;
        }
        Ok(())
    }
}

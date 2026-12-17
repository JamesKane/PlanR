//! `dossrv` 9P2000 file system server over [`fat::FatFs`].

#![cfg_attr(not(test), no_std)]

extern crate alloc;

use alloc::format;
use alloc::string::String;
use alloc::vec::Vec;

use abi::{DMDIR, Dir, QTDIR, QTFILE, Qid};
use fat::{BlockIo, DirEntry, FatError, FatFs};
use ninep::srv::{Fs, Result as SrvResult, Stat};
use ninep::{ORDWR, OTRUNC, OWRITE};

#[allow(clippy::needless_pass_by_value)]
fn map_err(e: FatError) -> ninep::srv::Ename {
    format!("{e}").into()
}

fn path_qid_hash(path: &[String]) -> u64 {
    let mut h = 0xcbf2_9ce4_8422_2325u64;
    for seg in path {
        h ^= u64::from(b'/');
        h = h.wrapping_mul(0x0000_0100_0000_01b3);
        for b in seg.bytes() {
            h ^= u64::from(b.to_ascii_lowercase());
            h = h.wrapping_mul(0x0000_0100_0000_01b3);
        }
    }
    h
}

/// A fid's handle in [`DosFs`].
#[derive(Debug, Clone)]
pub struct DosFile {
    path: Vec<String>,
    qid: Qid,
}

/// 9P2000 server over a FAT32 volume.
#[derive(Debug)]
pub struct DosFs<B: BlockIo> {
    fat: FatFs<B>,
    readonly: bool,
    user: String,
}

impl<B: BlockIo> DosFs<B> {
    pub fn open(io: B, readonly: bool, user: String) -> Result<Self, FatError> {
        let fat = FatFs::open(io)?;
        Ok(Self { fat, readonly, user })
    }

    pub fn into_inner(self) -> B {
        self.fat.into_inner()
    }

    fn resolve_dir_cluster(&mut self, path: &[String]) -> SrvResult<u32> {
        let mut c = self.fat.root_cluster();
        for seg in path {
            let e = self.fat.lookup(c, seg).map_err(map_err)?.ok_or("file does not exist")?;
            if !e.is_dir() {
                return Err("not a directory".into());
            }
            c = e.first_cluster;
        }
        Ok(c)
    }

    fn resolve_entry(&mut self, path: &[String]) -> SrvResult<Option<(u32, DirEntry)>> {
        let Some((last, parent)) = path.split_last() else {
            return Ok(None);
        };
        let dir_c = self.resolve_dir_cluster(parent)?;
        let e = self
            .fat
            .lookup(dir_c, last)
            .map_err(map_err)?
            .ok_or("file does not exist")?;
        Ok(Some((dir_c, e)))
    }

    fn stat_for_entry(&self, path: &[String], e: &DirEntry) -> Stat {
        let mode = if e.is_dir() {
            DMDIR | 0o775
        } else if e.is_readonly() || self.readonly {
            0o444
        } else {
            0o664
        };
        Stat {
            qid: Qid {
                path: path_qid_hash(path),
                vers: 0,
                ty: if e.is_dir() { QTDIR } else { QTFILE },
            },
            mode,
            atime: 0,
            mtime: 0,
            length: if e.is_dir() { 0 } else { u64::from(e.size) },
            name: e.name.clone(),
            uid: self.user.clone(),
            gid: self.user.clone(),
            muid: self.user.clone(),
        }
    }

    fn root_stat(&self) -> Stat {
        Stat {
            qid: Qid {
                path: path_qid_hash(&[]),
                vers: 0,
                ty: QTDIR,
            },
            mode: DMDIR | 0o775,
            atime: 0,
            mtime: 0,
            length: 0,
            name: String::from("/"),
            uid: self.user.clone(),
            gid: self.user.clone(),
            muid: self.user.clone(),
        }
    }
}

impl<B: BlockIo> Fs for DosFs<B> {
    type File = DosFile;

    fn attach(&mut self, _uname: &str, _aname: &str) -> SrvResult<DosFile> {
        Ok(DosFile {
            path: Vec::new(),
            qid: Qid {
                path: path_qid_hash(&[]),
                vers: 0,
                ty: QTDIR,
            },
        })
    }

    fn qid(&self, f: &DosFile) -> Qid {
        f.qid
    }

    fn walk(&mut self, dir: &DosFile, name: &str, _uname: &str) -> SrvResult<DosFile> {
        if name == ".." {
            let mut next = dir.path.clone();
            let _ = next.pop();
            return Ok(DosFile {
                qid: Qid {
                    path: path_qid_hash(&next),
                    vers: 0,
                    ty: QTDIR,
                },
                path: next,
            });
        }
        let dir_c = self.resolve_dir_cluster(&dir.path)?;
        let e = self
            .fat
            .lookup(dir_c, name)
            .map_err(map_err)?
            .ok_or("file does not exist")?;
        let mut next = dir.path.clone();
        next.push(e.name.clone());
        Ok(DosFile {
            qid: Qid {
                path: path_qid_hash(&next),
                vers: 0,
                ty: if e.is_dir() { QTDIR } else { QTFILE },
            },
            path: next,
        })
    }

    fn open(&mut self, f: &DosFile, mode: u8, _uname: &str) -> SrvResult<()> {
        let access = mode & 3;
        let wants_write = access == OWRITE || access == ORDWR || (mode & OTRUNC) != 0;
        if wants_write && self.readonly {
            return Err("read-only file system".into());
        }
        if (mode & OTRUNC) != 0
            && let Some((_, mut e)) = self.resolve_entry(&f.path)?
        {
            if e.is_dir() {
                return Err("file is a directory".into());
            }
            self.fat.truncate_file(&mut e, 0).map_err(map_err)?;
            let _ = self.fat.flush();
        }
        Ok(())
    }

    fn create(&mut self, dir: &DosFile, name: &str, perm: u32, _mode: u8, _uname: &str) -> SrvResult<DosFile> {
        if self.readonly {
            return Err("read-only file system".into());
        }
        let dir_c = self.resolve_dir_cluster(&dir.path)?;
        let is_dir = (perm & DMDIR) != 0;
        let e = self.fat.create(dir_c, name, is_dir).map_err(map_err)?;
        let _ = self.fat.flush();
        let mut next = dir.path.clone();
        next.push(e.name);
        Ok(DosFile {
            qid: Qid {
                path: path_qid_hash(&next),
                vers: 0,
                ty: if is_dir { QTDIR } else { QTFILE },
            },
            path: next,
        })
    }

    fn read(&mut self, f: &DosFile, offset: u64, buf: &mut [u8]) -> SrvResult<usize> {
        let Some((_, e)) = self.resolve_entry(&f.path)? else {
            return Err("file is a directory".into());
        };
        self.fat.read_file(&e, offset, buf).map_err(map_err)
    }

    fn dirent(&mut self, dir: &DosFile, index: usize) -> Option<Stat> {
        let dir_c = self.resolve_dir_cluster(&dir.path).ok()?;
        let entries = self.fat.read_dir(dir_c).ok()?;
        let e = entries.get(index)?;
        let mut child_path = dir.path.clone();
        child_path.push(e.name.clone());
        Some(self.stat_for_entry(&child_path, e))
    }

    fn write(&mut self, f: &DosFile, offset: u64, data: &[u8], _uname: &str) -> SrvResult<usize> {
        if self.readonly {
            return Err("read-only file system".into());
        }
        let Some((_, mut e)) = self.resolve_entry(&f.path)? else {
            return Err("file is a directory".into());
        };
        let n = self.fat.write_file(&mut e, offset, data).map_err(map_err)?;
        let _ = self.fat.flush();
        Ok(n)
    }

    fn stat(&mut self, f: &DosFile) -> SrvResult<Stat> {
        match self.resolve_entry(&f.path)? {
            None => Ok(self.root_stat()),
            Some((_, e)) => Ok(self.stat_for_entry(&f.path, &e)),
        }
    }

    fn wstat(&mut self, f: &DosFile, d: &Dir<'_>, _uname: &str) -> SrvResult<()> {
        if self.readonly {
            return Err("read-only file system".into());
        }
        let Some((dir_c, mut e)) = self.resolve_entry(&f.path)? else {
            return Ok(());
        };
        if d.length != u64::MAX && !e.is_dir() {
            let new_len = u32::try_from(d.length).map_err(|_| "file too large for FAT32")?;
            self.fat.truncate_file(&mut e, new_len).map_err(map_err)?;
        }
        if !d.name.is_empty() && d.name != e.name {
            let _ = self.fat.rename(dir_c, &e.name, d.name).map_err(map_err)?;
        }
        let _ = self.fat.flush();
        Ok(())
    }

    fn remove(&mut self, f: &DosFile, _uname: &str) -> SrvResult<()> {
        if self.readonly {
            return Err("read-only file system".into());
        }
        let Some((last, parent)) = f.path.split_last() else {
            return Err("cannot remove root".into());
        };
        let dir_c = self.resolve_dir_cluster(parent)?;
        self.fat.remove(dir_c, last).map_err(map_err)?;
        let _ = self.fat.flush();
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use alloc::vec::Vec;
    use core::cell::RefCell;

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
            let mut reply = [0u8; 16384];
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
    fn ninep_client_roundtrip_over_fat32() {
        let mut root = fat::Dir::default();
        root.insert("PLANR/PLAN9.INI", b"test=1\n".to_vec()).unwrap();
        let img = fat::build(
            &fat::Volume {
                sectors: 70_000,
                hidden: 2048,
                label: "PLANR ESP",
                serial: 42,
            },
            &root,
        )
        .unwrap();

        let dos = DosFs::open(fat::MemBlock(img), false, String::from("eve")).unwrap();
        let srv = RefCell::new(Srv::new(dos, 8192));
        let mut cli = Client::new(
            Pipe {
                srv: &srv,
                out: Vec::new(),
            },
            8192,
        );
        cli.version().unwrap();
        let (rfid, _) = cli.attach(None, "eve", "").unwrap();

        // Read existing file from ESP.
        let (ini, _) = cli.walk_path(rfid, "planr/plan9.ini").unwrap();
        cli.open(ini, ninep::OREAD).unwrap();
        let mut buf = [0u8; 64];
        let n = cli.read(ini, 0, &mut buf).unwrap();
        assert_eq!(&buf[..n], b"test=1\n");
        cli.clunk(ini).unwrap();

        // Create a file with a long name, write, read back, and remove.
        let (f, _) = cli.walk(rfid, &["planr"]).unwrap();
        cli.create(f, "dossrv_test.txt", 0o664, ninep::ORDWR).unwrap();
        assert_eq!(cli.write(f, 0, b"hello fat32").unwrap(), 11);
        let n = cli.read(f, 0, &mut buf).unwrap();
        assert_eq!(&buf[..n], b"hello fat32");
        cli.remove(f).unwrap();
        assert!(cli.walk_path(rfid, "planr/dossrv_test.txt").is_err());
    }
}

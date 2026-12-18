//! `auth/keyfs`: encrypted backing key store for Plan R (`keyfs(4)`).
//!
//! Serves a 9P filesystem mounted at `/mnt/keys` (default):
//! - `/mnt/keys/ctl`: write `add <user> <authdom> <pass>`, `addhex <user> <authdom> <hex64>`,
//!   or `del <user>`
//! - `/mnt/keys/<user>/key`: 32-byte raw `p9r1` key `K_u`
//! - `/mnt/keys/<user>/status`: `"ok\n"`
//! - `/mnt/keys/<user>/expire`: `"never\n"`
//!
//! All keys are persisted to `-f keyfile` encrypted with `ChaCha20-Poly1305`
//! under the hostowner master key.
//!
//! Usage: `auth/keyfs [-m mtpt] [-f keyfile] [-k masterpass] [-s srvname]`

#![no_std]
#![no_main]

extern crate alloc;

use alloc::collections::BTreeMap;
use alloc::format;
use alloc::string::{String, ToString};
use alloc::vec::Vec;

use abi::{DMDIR, QTDIR, QTFILE, Qid};
use auth::{derive_user_key, keyfs_open, keyfs_seal};
use ninep::srv::{Fs, Result as SrvResult, Srv, Stat, Transport};
use r::{Access, BindFlags, OpenFlags, OpenMode, RforkFlags as F};
use sec::tls::{decode_hex, encode_hex};

r::main!(run);

const QROOT: u64 = 1;
const QCTL: u64 = 2;

struct FdTransport {
    fd: r::Fd,
}

impl Transport for FdTransport {
    fn read(&mut self, buf: &mut [u8]) -> SrvResult<usize> {
        r::read(self.fd, buf).map_err(|e| String::from_utf8_lossy(e.as_bytes()).into_owned().into())
    }

    fn write(&mut self, buf: &[u8]) -> SrvResult<usize> {
        r::write(self.fd, buf).map_err(|e| String::from_utf8_lossy(e.as_bytes()).into_owned().into())
    }
}

#[derive(Clone)]
struct UserRec {
    id: u64,
    key: [u8; 32],
    status: String,
    expire: String,
}

#[derive(Clone)]
enum KFile {
    Root,
    Ctl,
    UserDir(String),
    UserKey(String),
    UserStatus(String),
    UserExpire(String),
}

struct KeyFs {
    master_key: [u8; 32],
    keyfile: Option<String>,
    users: BTreeMap<String, UserRec>,
    next_id: u64,
}

impl KeyFs {
    fn new(master_key: [u8; 32], keyfile: Option<String>) -> Self {
        let mut fs = Self {
            master_key,
            keyfile,
            users: BTreeMap::new(),
            next_id: 10,
        };
        fs.load();
        fs
    }

    fn load(&mut self) {
        let Some(path) = &self.keyfile else { return };
        let Ok(cpath) = r::cstr(path.as_bytes()) else { return };
        let Ok(sealed) = r::read_all(&cpath) else { return };
        if sealed.is_empty() {
            return;
        }
        let Ok(pt) = keyfs_open(&self.master_key, &sealed) else {
            return;
        };
        let Ok(text) = core::str::from_utf8(&pt) else { return };
        for line in text.lines() {
            let parts: Vec<&str> = line.split_ascii_whitespace().collect();
            if parts.len() >= 2
                && let Some(kb) = decode_hex(parts[1])
                && let Ok(key) = <[u8; 32]>::try_from(kb.as_slice())
            {
                let id = self.next_id;
                self.next_id += 1;
                self.users.insert(
                    parts[0].to_string(),
                    UserRec {
                        id,
                        key,
                        status: parts.get(2).copied().unwrap_or("ok").to_string(),
                        expire: parts.get(3).copied().unwrap_or("never").to_string(),
                    },
                );
            }
        }
    }

    fn save(&self) {
        let Some(path) = &self.keyfile else { return };
        let Ok(cpath) = r::cstr(path.as_bytes()) else { return };
        let mut text = String::new();
        for (name, rec) in &self.users {
            text.push_str(name);
            text.push(' ');
            text.push_str(&encode_hex(&rec.key));
            text.push(' ');
            text.push_str(&rec.status);
            text.push(' ');
            text.push_str(&rec.expire);
            text.push('\n');
        }
        let mut nonce = [0u8; 12];
        if r::getrandom(&mut nonce).is_err() {
            // A repeated nonce would break the seal: do not write the file.
            return;
        }
        let sealed = keyfs_seal(&self.master_key, &nonce, text.as_bytes());
        if let Ok(fd) = r::create(
            &cpath,
            OpenMode {
                access: Access::Write,
                flags: OpenFlags::TRUNC,
            },
            0o600,
        ) {
            let _ = r::write(fd, &sealed);
            let _ = r::close(fd);
        }
    }

    fn add_user(&mut self, name: &str, key: [u8; 32]) {
        if let Some(rec) = self.users.get_mut(name) {
            rec.key = key;
        } else {
            let id = self.next_id;
            self.next_id += 1;
            self.users.insert(
                name.to_string(),
                UserRec {
                    id,
                    key,
                    status: String::from("ok"),
                    expire: String::from("never"),
                },
            );
        }
        self.save();
    }

    fn qid_for(&self, f: &KFile) -> Qid {
        match f {
            KFile::Root => Qid {
                path: QROOT,
                vers: 0,
                ty: QTDIR,
            },
            KFile::Ctl => Qid {
                path: QCTL,
                vers: 0,
                ty: QTFILE,
            },
            KFile::UserDir(u) => Qid {
                path: self.users.get(u).map_or(0, |r| (r.id << 4) | 1),
                vers: 0,
                ty: QTDIR,
            },
            KFile::UserKey(u) => Qid {
                path: self.users.get(u).map_or(0, |r| (r.id << 4) | 2),
                vers: 0,
                ty: QTFILE,
            },
            KFile::UserStatus(u) => Qid {
                path: self.users.get(u).map_or(0, |r| (r.id << 4) | 3),
                vers: 0,
                ty: QTFILE,
            },
            KFile::UserExpire(u) => Qid {
                path: self.users.get(u).map_or(0, |r| (r.id << 4) | 4),
                vers: 0,
                ty: QTFILE,
            },
        }
    }

    fn stat_for(&self, f: &KFile) -> Stat {
        let (name, mode, length) = match f {
            KFile::Root => ("/".to_string(), DMDIR | 0o500, 0),
            KFile::Ctl => ("ctl".to_string(), 0o600, 0),
            KFile::UserDir(u) => (u.clone(), DMDIR | 0o500, 0),
            KFile::UserKey(_) => ("key".to_string(), 0o600, 32),
            KFile::UserStatus(u) => (
                "status".to_string(),
                0o400,
                self.users.get(u).map_or(0, |r| (r.status.len() + 1) as u64),
            ),
            KFile::UserExpire(u) => (
                "expire".to_string(),
                0o400,
                self.users.get(u).map_or(0, |r| (r.expire.len() + 1) as u64),
            ),
        };
        Stat {
            qid: self.qid_for(f),
            mode,
            atime: 0,
            mtime: 0,
            length,
            name,
            uid: String::from("eve"),
            gid: String::from("eve"),
            muid: String::from("eve"),
        }
    }
}

impl Fs for KeyFs {
    type File = KFile;

    fn attach(&mut self, _uname: &str, _aname: &str) -> SrvResult<Self::File> {
        Ok(KFile::Root)
    }

    fn qid(&self, f: &Self::File) -> Qid {
        self.qid_for(f)
    }

    fn walk(&mut self, dir: &Self::File, name: &str, _uname: &str) -> SrvResult<Self::File> {
        if name == ".." {
            return Ok(KFile::Root);
        }
        match dir {
            KFile::Root => {
                if name == "ctl" {
                    Ok(KFile::Ctl)
                } else if self.users.contains_key(name) {
                    Ok(KFile::UserDir(name.to_string()))
                } else {
                    Err("file does not exist".into())
                }
            }
            KFile::UserDir(u) => match name {
                "key" => Ok(KFile::UserKey(u.clone())),
                "status" => Ok(KFile::UserStatus(u.clone())),
                "expire" => Ok(KFile::UserExpire(u.clone())),
                _ => Err("file does not exist".into()),
            },
            _ => Err("not a directory".into()),
        }
    }

    fn open(&mut self, _f: &Self::File, _mode: u8, _uname: &str) -> SrvResult<()> {
        Ok(())
    }

    fn read(&mut self, f: &Self::File, offset: u64, buf: &mut [u8]) -> SrvResult<usize> {
        let data: Vec<u8> = match f {
            KFile::UserKey(u) => self.users.get(u).map(|r| r.key.to_vec()).ok_or("user not found")?,
            KFile::UserStatus(u) => self
                .users
                .get(u)
                .map(|r| format!("{}\n", r.status).into_bytes())
                .ok_or("user not found")?,
            KFile::UserExpire(u) => self
                .users
                .get(u)
                .map(|r| format!("{}\n", r.expire).into_bytes())
                .ok_or("user not found")?,
            _ => return Ok(0),
        };
        let off = usize::try_from(offset).unwrap_or(usize::MAX);
        if off >= data.len() {
            return Ok(0);
        }
        let n = (data.len() - off).min(buf.len());
        buf[..n].copy_from_slice(&data[off..off + n]);
        Ok(n)
    }

    fn dirent(&mut self, dir: &Self::File, index: usize) -> Option<Stat> {
        match dir {
            KFile::Root => {
                if index == 0 {
                    return Some(self.stat_for(&KFile::Ctl));
                }
                let u = self.users.keys().nth(index - 1)?;
                Some(self.stat_for(&KFile::UserDir(u.clone())))
            }
            KFile::UserDir(u) => match index {
                0 => Some(self.stat_for(&KFile::UserKey(u.clone()))),
                1 => Some(self.stat_for(&KFile::UserStatus(u.clone()))),
                2 => Some(self.stat_for(&KFile::UserExpire(u.clone()))),
                _ => None,
            },
            _ => None,
        }
    }

    fn write(&mut self, f: &Self::File, _offset: u64, data: &[u8], _uname: &str) -> SrvResult<usize> {
        match f {
            KFile::Ctl => {
                let text = core::str::from_utf8(data).map_err(|_| "bad utf8")?;
                for line in text.lines() {
                    let words: Vec<&str> = line.split_ascii_whitespace().collect();
                    match words.as_slice() {
                        ["add", user, dom, pass] => {
                            let key = derive_user_key(pass.as_bytes(), dom, user);
                            self.add_user(user, key);
                        }
                        ["addhex", user, _dom, hex_k] => {
                            let bytes = decode_hex(hex_k).ok_or("bad hex key")?;
                            let key: [u8; 32] = bytes.try_into().map_err(|_| "key must be 32 bytes")?;
                            self.add_user(user, key);
                        }
                        ["del", user] => {
                            self.users.remove(*user);
                            self.save();
                        }
                        [] => {}
                        _ => return Err("bad keyfs ctl command".into()),
                    }
                }
                Ok(data.len())
            }
            KFile::UserKey(u) => {
                let key: [u8; 32] = data.try_into().map_err(|_| "key must be 32 raw bytes")?;
                let uname = u.clone();
                self.add_user(&uname, key);
                Ok(data.len())
            }
            _ => Err("permission denied".into()),
        }
    }

    fn stat(&mut self, f: &Self::File) -> SrvResult<Stat> {
        Ok(self.stat_for(f))
    }
}

fn post_srv(name: &str, fd: r::Fd) {
    let path = format!("#s/{name}");
    if let Ok(cpath) = r::cstr(path.as_bytes()) {
        let _ = r::remove(&cpath);
        if let Ok(sfd) = r::create(
            &cpath,
            OpenMode {
                access: Access::Write,
                flags: OpenFlags::empty(),
            },
            0o600,
        ) {
            let num = format!("{fd}");
            let _ = r::write(sfd, num.as_bytes());
            let _ = r::close(sfd);
        }
    }
}

fn run(args: r::Args) -> Result<(), &'static str> {
    let mut opts = r::Opts::new(args.iter());
    let mut mtpt = String::from("/mnt/keys");
    let mut keyfile: Option<String> = None;
    let mut master_arg: Option<String> = None;
    let mut srvname: Option<String> = None;

    while let Some(opt) = opts.next() {
        match opt {
            'm' => {
                let v = opts
                    .arg()
                    .ok_or("usage: auth/keyfs [-m mtpt] [-f keyfile] [-k pass] [-s srv]")?;
                mtpt = String::from_utf8_lossy(v).into_owned();
            }
            'f' => {
                let v = opts
                    .arg()
                    .ok_or("usage: auth/keyfs [-m mtpt] [-f keyfile] [-k pass] [-s srv]")?;
                keyfile = Some(String::from_utf8_lossy(v).into_owned());
            }
            'k' => {
                let v = opts
                    .arg()
                    .ok_or("usage: auth/keyfs [-m mtpt] [-f keyfile] [-k pass] [-s srv]")?;
                master_arg = Some(String::from_utf8_lossy(v).into_owned());
            }
            's' => {
                let v = opts
                    .arg()
                    .ok_or("usage: auth/keyfs [-m mtpt] [-f keyfile] [-k pass] [-s srv]")?;
                srvname = Some(String::from_utf8_lossy(v).into_owned());
            }
            _ => return Err("usage: auth/keyfs [-m mtpt] [-f keyfile] [-k pass] [-s srv]"),
        }
    }

    // No built-in master password: it seals every stored key.
    let master_pass = cmds::creds::password(master_arg.as_deref())?;
    let master_key = derive_user_key(master_pass.as_bytes(), "keyfs", "hostowner");
    let [p0, p1] = r::pipe().map_err(|_| "pipe failed")?;
    match r::rfork(F::PROC | F::FDG | F::NAMEG | F::NOTEG | F::NOWAIT) {
        Err(_) => {
            let _ = r::close(p0);
            let _ = r::close(p1);
            Err("rfork failed")
        }
        Ok(0) => {
            let _ = r::close(p0);
            let fs = KeyFs::new(master_key, keyfile);
            let mut srv = Srv::new(fs, 8192);
            let mut tr = FdTransport { fd: p1 };
            let _ = srv.serve(&mut tr);
            let _ = r::close(p1);
            r::exits(None)
        }
        Ok(_) => {
            let _ = r::close(p1);
            if let Some(sname) = srvname {
                post_srv(&sname, p0);
            }
            let cmt = r::cstr(mtpt.as_bytes()).map_err(|_| "bad mtpt")?;
            let res = r::mount(p0, None, &cmt, BindFlags::empty(), c"");
            let _ = r::close(p0);
            res.map_err(|_| "mount /mnt/keys failed")
        }
    }
}

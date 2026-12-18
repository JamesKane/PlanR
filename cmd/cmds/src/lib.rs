//! Shared helpers for Plan R commands (`localfs` 9P local-tree exporter and
//! `#a/tls` `devtls` attachment).

#![no_std]

extern crate alloc;

#[must_use]
/// `req` (what the client asked for) under `root`, or `None` if it climbs
/// out with `..`. An empty request is the root itself.
pub fn confine(root: &str, req: &str) -> Option<alloc::string::String> {
    let mut out = alloc::string::String::from(root.trim_end_matches('/'));
    for part in req.split('/') {
        match part {
            "" | "." => {}
            ".." => return None,
            p => {
                out.push('/');
                out.push_str(p);
            }
        }
    }
    Some(if out.is_empty() {
        alloc::string::String::from("/")
    } else {
        out
    })
}

#[cfg(test)]
mod confine_tests {
    use super::confine;

    #[test]
    fn requests_stay_under_the_root() {
        assert_eq!(confine("/", "/net").as_deref(), Some("/net"));
        assert_eq!(confine("/srv/pub", "").as_deref(), Some("/srv/pub"));
        assert_eq!(confine("/srv/pub/", "/a//b/./c").as_deref(), Some("/srv/pub/a/b/c"));
        assert_eq!(confine("/", "").as_deref(), Some("/"));
        assert_eq!(confine("/srv/pub", "../etc"), None);
        assert_eq!(confine("/srv/pub", "/a/../.."), None);
    }
}

/// Where credentials come from: never a built-in default.
pub mod creds {
    use alloc::string::String;

    /// How long a failed authentication keeps its connection open, so that
    /// guessing is slow (each attempt costs the guesser this long).
    pub const AUTH_FAIL_DELAY_MS: u64 = 2_000;

    /// The password given with `-p`, else the environment variable `$planrpass`
    /// (a file in `/env`, so it stays off the command line and out of `ps`).
    /// There is no default, and an empty password is refused.
    pub fn password(explicit: Option<&str>) -> Result<String, &'static str> {
        let from_env = || {
            r::getenv(b"planrpass")
                .and_then(|v| String::from_utf8(v).ok())
                .map(|s| String::from(s.trim_end_matches('\n')))
        };
        let pass = match explicit {
            Some(p) => String::from(p),
            None => from_env().ok_or_else(|| {
                r::eprintln!("no password: give -p pass, or set $planrpass");
                "no password"
            })?,
        };
        if pass.is_empty() {
            r::eprintln!("empty password refused");
            return Err("empty password");
        }
        Ok(pass)
    }

    /// The user this process runs as (`/dev/user`), the default account name.
    #[must_use]
    pub fn default_user() -> String {
        r::read_all(c"/dev/user")
            .ok()
            .and_then(|b| String::from_utf8(b).ok())
            .map(|s| String::from(s.trim()))
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| String::from("none"))
    }
}

/// Trust anchors for TLS clients (`hget`, `tlsclient`).
pub mod trust {
    use alloc::string::String;
    use alloc::vec::Vec;

    use sec::x509::{Certificate, pem_decode};

    /// Where the system's CA certificates live, when installed.
    pub const SYSTEM_CA: &str = "/sys/lib/tls/ca.pem";

    /// Loads the anchors from `ca_path` (`-c`), else from [`SYSTEM_CA`] if
    /// there is one. Verification is the default: with no anchors it fails,
    /// and only `insecure` (`-k`) lets a client go on, with a warning.
    pub fn anchors(ca_path: Option<&str>, insecure: bool, who: &str) -> Result<Vec<Certificate>, &'static str> {
        let path = match ca_path {
            Some(p) => Some(String::from(p)),
            None if !insecure => r::open(
                c"/sys/lib/tls/ca.pem",
                r::OpenMode {
                    access: r::Access::Read,
                    flags: r::OpenFlags::empty(),
                },
            )
            .ok()
            .map(|fd| {
                let _ = r::close(fd);
                String::from(SYSTEM_CA)
            }),
            None => None,
        };
        let mut anchors = Vec::new();
        if let Some(p) = path {
            let cpath = r::cstr(p.as_bytes()).map_err(|_| "bad ca path")?;
            let pem = r::read_all(&cpath).map_err(|_| "cannot read ca file")?;
            for (label, der) in pem_decode(&pem) {
                if label == "CERTIFICATE"
                    && let Ok(cert) = Certificate::parse_der(&der)
                {
                    anchors.push(cert);
                }
            }
        }
        if insecure {
            r::eprintln!("{who}: -k: the server's certificate is NOT being verified");
        } else if anchors.is_empty() {
            r::eprintln!(
                "{who}: no CA certificates: give -c ca.pem (or install {SYSTEM_CA}), or -k to skip verification"
            );
            return Err("no trust anchors");
        }
        Ok(anchors)
    }
}

pub mod devtls {
    use alloc::format;

    use auth::AuthIo;
    use r::{Access, OpenFlags, OpenMode};
    use sec::tls::{TlsIo, TlsSecrets, encode_hex};

    const RDWR: OpenMode = OpenMode {
        access: Access::ReadWrite,
        flags: OpenFlags::empty(),
    };

    /// Wraps a Plan R `Fd` for both `lib/auth::AuthIo` and `lib/sec::tls::TlsIo`.
    #[derive(Debug)]
    pub struct FdIo(pub r::Fd);

    impl AuthIo for FdIo {
        fn read_exact(&mut self, mut buf: &mut [u8]) -> Result<(), &'static str> {
            while !buf.is_empty() {
                let n = r::read(self.0, buf).map_err(|_| "fd read failed")?;
                if n == 0 {
                    return Err("unexpected eof");
                }
                buf = &mut buf[n..];
            }
            Ok(())
        }

        fn write_all(&mut self, mut buf: &[u8]) -> Result<(), &'static str> {
            while !buf.is_empty() {
                let n = r::write(self.0, buf).map_err(|_| "fd write failed")?;
                if n == 0 {
                    return Err("short write");
                }
                buf = &buf[n..];
            }
            Ok(())
        }
    }

    impl TlsIo for FdIo {
        fn read_bytes(&mut self, buf: &mut [u8]) -> Result<usize, &'static str> {
            r::read(self.0, buf).map_err(|_| "tls read failed")
        }

        fn write_bytes(&mut self, buf: &[u8]) -> Result<usize, &'static str> {
            r::write(self.0, buf).map_err(|_| "tls write failed")
        }
    }

    /// Installs negotiated TLS 1.3 traffic keys into kernel `#a/tls/clone` over
    /// `transport_fd` and returns `(tls_data_fd, tls_ctl_fd)`.
    pub fn attach(transport_fd: r::Fd, secrets: &TlsSecrets) -> Result<(r::Fd, r::Fd), &'static str> {
        let ctl = r::open(c"#a/tls/clone", RDWR).map_err(|_| "open #a/tls/clone failed")?;
        let mut buf = [0u8; 32];
        let n = r::read(ctl, &mut buf).map_err(|_| "read #a/tls/clone failed")?;
        let conv = core::str::from_utf8(&buf[..n]).unwrap_or("0").trim();

        let fd_cmd = format!("fd {transport_fd} 0x0304");
        let sec_cmd = format!(
            "secret {} {} {} {} {}",
            secrets.suite.name(),
            encode_hex(&secrets.tx_key),
            encode_hex(&secrets.tx_iv),
            encode_hex(&secrets.rx_key),
            encode_hex(&secrets.rx_iv),
        );
        if r::write(ctl, fd_cmd.as_bytes()).is_err()
            || r::write(ctl, sec_cmd.as_bytes()).is_err()
            || r::write(ctl, b"opened").is_err()
        {
            let _ = r::close(ctl);
            return Err("devtls ctl setup failed");
        }
        let data_path = format!("#a/tls/{conv}/data");
        let cdata = r::cstr(data_path.as_bytes()).map_err(|_| "bad #a/tls data path")?;
        let Ok(data) = r::open(&cdata, RDWR) else {
            let _ = r::close(ctl);
            return Err("open #a/tls data failed");
        };
        Ok((data, ctl))
    }
}

pub mod localfs {
    //! Exposes any local Plan R directory tree as a `ninep::srv::Fs` server
    //! (used by `exportfs`, `srvfs`, and `cpu`).

    use alloc::collections::BTreeMap;
    use alloc::format;
    use alloc::string::{String, ToString};
    use alloc::vec::Vec;
    use core::cell::Cell;

    use abi::{Access, Dir, OpenFlags, OpenMode, Qid};
    use ninep::srv::{Fs, Result as SrvResult, Stat, Transport};

    /// 9P2000 transport over a pair of Plan R file descriptors (may be the same fd).
    #[derive(Debug)]
    pub struct DualFdTransport {
        pub rfd: r::Fd,
        pub wfd: r::Fd,
    }

    impl Transport for DualFdTransport {
        fn read(&mut self, buf: &mut [u8]) -> SrvResult<usize> {
            r::read(self.rfd, buf).map_err(|e| String::from_utf8_lossy(e.as_bytes()).into_owned().into())
        }

        fn write(&mut self, buf: &[u8]) -> SrvResult<usize> {
            r::write(self.wfd, buf).map_err(|e| String::from_utf8_lossy(e.as_bytes()).into_owned().into())
        }
    }

    #[derive(Clone, Debug)]
    pub struct LocalFile {
        path: String,
        qid: Qid,
        handle: Cell<u64>,
    }

    struct OpenState {
        fd: r::Fd,
        dir_entries: Option<Vec<Stat>>,
    }

    /// Exports `root` (e.g. `"/"` or `"/net"`) through Plan R's local VFS.
    #[derive(Debug)]
    pub struct LocalFs {
        root: String,
        next_handle: u64,
        opens: BTreeMap<u64, OpenState>,
    }

    impl core::fmt::Debug for OpenState {
        fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
            f.debug_struct("OpenState")
                .field("fd", &self.fd)
                .finish_non_exhaustive()
        }
    }

    impl LocalFs {
        #[must_use]
        pub fn new(root: &str) -> Self {
            let trimmed = root.trim_end_matches('/');
            let normalized = if trimmed.is_empty() {
                String::from("/")
            } else {
                trimmed.to_string()
            };
            Self {
                root: normalized,
                next_handle: 1,
                opens: BTreeMap::new(),
            }
        }

        fn child_path(&self, dir: &str, name: &str) -> String {
            if name == ".." {
                if dir == self.root {
                    return self.root.clone();
                }
                if let Some((parent, _)) = dir.rsplit_once('/') {
                    if parent.is_empty() {
                        return String::from("/");
                    }
                    return parent.to_string();
                }
                return self.root.clone();
            }
            if dir == "/" {
                format!("/{name}")
            } else {
                format!("{dir}/{name}")
            }
        }
    }

    fn mode_to_open(mode: u8) -> OpenMode {
        let access = match mode & 3 {
            1 => Access::Write,
            2 => Access::ReadWrite,
            3 => Access::Exec,
            _ => Access::Read,
        };
        let mut flags = OpenFlags::empty();
        if mode & ninep::OTRUNC != 0 {
            flags = OpenFlags::TRUNC;
        }
        if mode & ninep::ORCLOSE != 0 {
            flags = OpenFlags::from_bits(flags.bits() | OpenFlags::RCLOSE.bits()).unwrap_or(flags);
        }
        OpenMode { access, flags }
    }

    fn dirbuf_to_stat(d: r::DirBuf) -> Stat {
        Stat {
            qid: d.qid,
            mode: d.mode,
            atime: d.atime,
            mtime: d.mtime,
            length: d.length,
            name: d.name,
            uid: d.uid,
            gid: d.gid,
            muid: d.muid,
        }
    }

    fn stat_path(path: &str) -> SrvResult<Stat> {
        let cp = r::cstr(path.as_bytes()).map_err(|_| "bad path")?;
        let d = r::dirstat(&cp).map_err(|e| String::from_utf8_lossy(e.as_bytes()).into_owned())?;
        Ok(dirbuf_to_stat(d))
    }

    impl Fs for LocalFs {
        type File = LocalFile;

        fn attach(&mut self, _uname: &str, aname: &str) -> SrvResult<Self::File> {
            let start = if aname.is_empty() || aname == "/" {
                self.root.clone()
            } else if aname.starts_with('/') {
                aname.to_string()
            } else {
                self.child_path(&self.root, aname)
            };
            let st = stat_path(&start)?;
            Ok(LocalFile {
                path: start,
                qid: st.qid,
                handle: Cell::new(0),
            })
        }

        fn qid(&self, f: &Self::File) -> Qid {
            f.qid
        }

        fn walk(&mut self, dir: &Self::File, name: &str, _uname: &str) -> SrvResult<Self::File> {
            let next_path = self.child_path(&dir.path, name);
            let st = stat_path(&next_path)?;
            Ok(LocalFile {
                path: next_path,
                qid: st.qid,
                handle: Cell::new(0),
            })
        }

        fn open(&mut self, f: &Self::File, mode: u8, _uname: &str) -> SrvResult<()> {
            let cp = r::cstr(f.path.as_bytes()).map_err(|_| "bad path")?;
            let fd =
                r::open(&cp, mode_to_open(mode)).map_err(|e| String::from_utf8_lossy(e.as_bytes()).into_owned())?;
            let h = self.next_handle;
            self.next_handle += 1;
            f.handle.set(h);
            self.opens.insert(h, OpenState { fd, dir_entries: None });
            Ok(())
        }

        fn create(&mut self, dir: &Self::File, name: &str, perm: u32, mode: u8, _uname: &str) -> SrvResult<Self::File> {
            let path = self.child_path(&dir.path, name);
            let cp = r::cstr(path.as_bytes()).map_err(|_| "bad path")?;
            let fd = r::create(&cp, mode_to_open(mode), perm)
                .map_err(|e| String::from_utf8_lossy(e.as_bytes()).into_owned())?;
            let st = r::dirfstat(fd).map_err(|e| String::from_utf8_lossy(e.as_bytes()).into_owned())?;
            let h = self.next_handle;
            self.next_handle += 1;
            self.opens.insert(h, OpenState { fd, dir_entries: None });
            Ok(LocalFile {
                path,
                qid: st.qid,
                handle: Cell::new(h),
            })
        }

        fn read(&mut self, f: &Self::File, offset: u64, buf: &mut [u8]) -> SrvResult<usize> {
            let Some(st) = self.opens.get(&f.handle.get()) else {
                return Err("fid not open".into());
            };
            r::pread(st.fd, buf, offset).map_err(|e| String::from_utf8_lossy(e.as_bytes()).into_owned().into())
        }

        fn dirent(&mut self, dir: &Self::File, index: usize) -> Option<Stat> {
            let st = self.opens.get_mut(&dir.handle.get())?;
            if index == 0 || st.dir_entries.is_none() {
                if index == 0 && st.dir_entries.is_some() {
                    let _ = r::seek(st.fd, 0, abi::Whence::Start);
                }
                let list = r::dirreadall(st.fd)
                    .unwrap_or_default()
                    .into_iter()
                    .map(dirbuf_to_stat)
                    .collect();
                st.dir_entries = Some(list);
            }
            st.dir_entries.as_ref()?.get(index).cloned()
        }

        fn write(&mut self, f: &Self::File, offset: u64, data: &[u8], _uname: &str) -> SrvResult<usize> {
            let Some(st) = self.opens.get(&f.handle.get()) else {
                return Err("fid not open".into());
            };
            r::pwrite(st.fd, data, offset).map_err(|e| String::from_utf8_lossy(e.as_bytes()).into_owned().into())
        }

        fn stat(&mut self, f: &Self::File) -> SrvResult<Stat> {
            if let Some(st) = self.opens.get(&f.handle.get())
                && let Ok(d) = r::dirfstat(st.fd)
            {
                return Ok(dirbuf_to_stat(d));
            }
            stat_path(&f.path)
        }

        fn wstat(&mut self, f: &Self::File, d: &Dir<'_>, _uname: &str) -> SrvResult<()> {
            let mut db = r::DirBuf::null();
            db.mode = d.mode;
            db.atime = d.atime;
            db.mtime = d.mtime;
            db.length = d.length;
            db.name = d.name.to_string();
            db.uid = d.uid.to_string();
            db.gid = d.gid.to_string();
            db.muid = d.muid.to_string();
            if let Some(st) = self.opens.get(&f.handle.get()) {
                r::dirfwstat(st.fd, &db).map_err(|e| String::from_utf8_lossy(e.as_bytes()).into_owned().into())
            } else {
                let cp = r::cstr(f.path.as_bytes()).map_err(|_| "bad path")?;
                r::dirwstat(&cp, &db).map_err(|e| String::from_utf8_lossy(e.as_bytes()).into_owned().into())
            }
        }

        fn remove(&mut self, f: &Self::File, _uname: &str) -> SrvResult<()> {
            let cp = r::cstr(f.path.as_bytes()).map_err(|_| "bad path")?;
            r::remove(&cp).map_err(|e| String::from_utf8_lossy(e.as_bytes()).into_owned().into())
        }

        fn clunk(&mut self, f: &Self::File, _mode: Option<u8>) {
            let h = f.handle.get();
            if h != 0
                && let Some(st) = self.opens.remove(&h)
            {
                let _ = r::close(st.fd);
            }
        }
    }
}

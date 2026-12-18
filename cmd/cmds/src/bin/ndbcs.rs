//! `ndb/cs`: Plan R connection server (`cs(8)`).
//!
//! Mounts a 9P server providing `/net/cs` (bound `BEFORE` `/net`) that
//! translates `net!host!service` queries into `/net/<proto>/clone <ip>!<port>`
//! dial lines using `lib/ndb` and `/net/dns` (when running).
//!
//! Usage: `ndb/cs [-f dbfile] [-x netdir] [-s]`

#![no_std]
#![no_main]

extern crate alloc;

use alloc::collections::BTreeMap;
use alloc::format;
use alloc::string::{String, ToString};
use alloc::vec::Vec;
use core::cell::Cell;
use core::fmt::Write as _;

use abi::{DMDIR, QTDIR, QTFILE, Qid};
use ndb::Database;
use net::addr::IpAddr;
use ninep::srv::{Fs, Result as SrvResult, Srv, Stat, Transport};
use r::{Access, BindFlags, OpenFlags, OpenMode, RforkFlags as F};

r::main!(run);

const QROOT: u64 = 1;
const QCS: u64 = 2;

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
struct CsFile {
    is_root: bool,
    session_id: Cell<u64>,
}

struct CsFs {
    dbfile: String,
    netdir: String,
    db: Database,
    next_session: u64,
    sessions: BTreeMap<u64, Vec<u8>>,
}

impl CsFs {
    fn new(dbfile: String, netdir: String) -> Self {
        let mut fs = Self {
            dbfile,
            netdir,
            db: Database::new(),
            next_session: 1,
            sessions: BTreeMap::new(),
        };
        fs.reload();
        fs
    }

    fn reload(&mut self) {
        let mut db = Database::new();
        if let Ok(c) = r::cstr(self.dbfile.as_bytes())
            && let Ok(bytes) = r::read_all(&c)
            && let Ok(s) = core::str::from_utf8(&bytes)
        {
            db.append(s);
        }
        // Also merge dynamic `/net/ndb` if `ip/ipconfig` wrote one.
        let net_ndb = format!("{}/ndb", self.netdir);
        if let Ok(c) = r::cstr(net_ndb.as_bytes())
            && let Ok(bytes) = r::read_all(&c)
            && let Ok(s) = core::str::from_utf8(&bytes)
        {
            db.append(s);
        }
        self.db = db;
    }

    fn resolve_query(&mut self, query: &str) -> Result<String, &'static str> {
        let q = query.trim();
        if q == "refresh" {
            self.reload();
            return Ok(String::new());
        }
        if let Some(stripped) = q.strip_prefix('!') {
            // General NDB attribute query: `!attr=val ...`
            return self.resolve_attr_query(stripped);
        }

        let mut parts = q.split('!');
        let net_part = parts.next().ok_or("bad cs query")?;
        let host = parts.next().ok_or("bad cs query")?;
        let svc = parts.next().unwrap_or("");

        let (net_root, proto) = if let Some((dir, p)) = net_part.rsplit_once('/') {
            (dir, p)
        } else {
            (self.netdir.as_str(), net_part)
        };
        let proto = if proto == "net" { "tcp" } else { proto };

        let port_str: String = if svc.is_empty() {
            String::new()
        } else if let Some(p) = self.db.resolve_service(proto, svc) {
            format!("{p}")
        } else if let Some(p) = r::dial::builtin_service_port(svc) {
            format!("{p}")
        } else if svc == "*" {
            String::from("*")
        } else {
            return Err("unknown service");
        };

        let ips: Vec<String> = if host == "*" {
            alloc::vec![String::from("*")]
        } else if host.parse::<IpAddr>().is_ok() {
            alloc::vec![host.to_string()]
        } else {
            let mut found: Vec<String> = self.db.resolve_host(host).into_iter().map(String::from).collect();
            if found.is_empty() && host == "localhost" {
                found.push(String::from("127.0.0.1"));
                found.push(String::from("::1"));
            }
            if found.is_empty() {
                found = query_dns(&self.netdir, host);
            }
            if found.is_empty() {
                return Err("cs: can't translate address");
            }
            found
        };

        let mut out = String::new();
        for ip in ips {
            if port_str.is_empty() {
                let _ = writeln!(out, "{net_root}/{proto}/clone {ip}");
            } else {
                let _ = writeln!(out, "{net_root}/{proto}/clone {ip}!{port_str}");
            }
        }
        Ok(out)
    }

    fn resolve_attr_query(&self, q: &str) -> Result<String, &'static str> {
        let mut pairs = Vec::new();
        for tok in q.split_ascii_whitespace() {
            if let Some((k, v)) = tok.split_once('=') {
                pairs.push((k, v));
            }
        }
        let Some(&(k, v)) = pairs.first() else {
            return Err("bad cs attr query");
        };
        for t in &self.db.tuples {
            if t.matches(k, v) {
                let mut line = String::new();
                for (i, (tk, tv)) in t.pairs.iter().enumerate() {
                    if i > 0 {
                        line.push(' ');
                    }
                    line.push_str(tk);
                    line.push('=');
                    line.push_str(tv);
                }
                line.push('\n');
                return Ok(line);
            }
        }
        Err("not found")
    }
}

fn query_dns(netdir: &str, host: &str) -> Vec<String> {
    let mut out = Vec::new();
    let path = format!("{netdir}/dns");
    let Ok(cpath) = r::cstr(path.as_bytes()) else {
        return out;
    };
    let rdwr = OpenMode {
        access: Access::ReadWrite,
        flags: OpenFlags::empty(),
    };
    for rr in ["ip", "ipv6"] {
        let Ok(fd) = r::open(&cpath, rdwr) else {
            break;
        };
        let req = format!("{host} {rr}");
        if r::write(fd, req.as_bytes()).is_ok() {
            let mut buf = [0u8; 512];
            if let Ok(n) = r::read(fd, &mut buf)
                && let Ok(s) = core::str::from_utf8(&buf[..n])
            {
                for line in s.lines() {
                    let parts: Vec<&str> = line.split_ascii_whitespace().collect();
                    if let Some(&ip) = parts.last()
                        && ip.parse::<IpAddr>().is_ok()
                        && !out.iter().any(|x| x == ip)
                    {
                        out.push(ip.to_string());
                    }
                }
            }
        }
        let _ = r::close(fd);
    }
    out
}

fn root_stat() -> Stat {
    Stat {
        qid: Qid {
            path: QROOT,
            vers: 0,
            ty: QTDIR,
        },
        mode: DMDIR | 0o555,
        atime: 0,
        mtime: 0,
        length: 0,
        name: String::from("/"),
        uid: String::from("sys"),
        gid: String::from("sys"),
        muid: String::from("sys"),
    }
}

fn cs_stat() -> Stat {
    Stat {
        qid: Qid {
            path: QCS,
            vers: 0,
            ty: QTFILE,
        },
        mode: 0o666,
        atime: 0,
        mtime: 0,
        length: 0,
        name: String::from("cs"),
        uid: String::from("sys"),
        gid: String::from("sys"),
        muid: String::from("sys"),
    }
}

impl Fs for CsFs {
    type File = CsFile;

    fn attach(&mut self, _uname: &str, _aname: &str) -> SrvResult<Self::File> {
        Ok(CsFile {
            is_root: true,
            session_id: Cell::new(0),
        })
    }

    fn qid(&self, f: &Self::File) -> Qid {
        if f.is_root { root_stat().qid } else { cs_stat().qid }
    }

    fn walk(&mut self, dir: &Self::File, name: &str, _uname: &str) -> SrvResult<Self::File> {
        if name == ".." {
            return Ok(CsFile {
                is_root: true,
                session_id: Cell::new(0),
            });
        }
        if dir.is_root && name == "cs" {
            return Ok(CsFile {
                is_root: false,
                session_id: Cell::new(0),
            });
        }
        Err("file does not exist".into())
    }

    fn open(&mut self, f: &Self::File, _mode: u8, _uname: &str) -> SrvResult<()> {
        if !f.is_root {
            let sid = self.next_session;
            self.next_session += 1;
            f.session_id.set(sid);
            self.sessions.insert(sid, Vec::new());
        }
        Ok(())
    }

    fn read(&mut self, f: &Self::File, offset: u64, buf: &mut [u8]) -> SrvResult<usize> {
        if f.is_root {
            return Ok(0);
        }
        let sid = f.session_id.get();
        let Some(data) = self.sessions.get(&sid) else {
            return Ok(0);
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
        if dir.is_root && index == 0 {
            Some(cs_stat())
        } else {
            None
        }
    }

    fn write(&mut self, f: &Self::File, _offset: u64, data: &[u8], _uname: &str) -> SrvResult<usize> {
        if f.is_root {
            return Err("cannot write directory".into());
        }
        let q = core::str::from_utf8(data).map_err(|_| "bad utf8")?;
        let reply = self.resolve_query(q)?;
        self.sessions.insert(f.session_id.get(), reply.into_bytes());
        Ok(data.len())
    }

    fn stat(&mut self, f: &Self::File) -> SrvResult<Stat> {
        if f.is_root { Ok(root_stat()) } else { Ok(cs_stat()) }
    }
}

fn post_srv(name: &str, fd: r::Fd) {
    let path = format!("#s/{name}");
    let Ok(cpath) = r::cstr(path.as_bytes()) else {
        return;
    };
    let _ = r::remove(&cpath);
    let mode = OpenMode {
        access: Access::Write,
        flags: OpenFlags::empty(),
    };
    if let Ok(sfd) = r::create(&cpath, mode, 0o666) {
        let num = format!("{fd}");
        let _ = r::write(sfd, num.as_bytes());
        let _ = r::close(sfd);
    }
}

fn run(args: r::Args) -> Result<(), &'static str> {
    let mut opts = r::Opts::new(args.iter());
    let mut dbfile = String::from("/lib/ndb/local");
    let mut netdir = String::from("/net");
    let mut post_name: Option<String> = None;

    while let Some(opt) = opts.next() {
        match opt {
            'f' => {
                let v = opts.arg().ok_or("usage: ndb/cs [-f db] [-x net] [-s]")?;
                dbfile = String::from_utf8_lossy(v).into_owned();
            }
            'x' => {
                let v = opts.arg().ok_or("usage: ndb/cs [-f db] [-x net] [-s]")?;
                netdir = String::from_utf8_lossy(v).into_owned();
            }
            's' => {
                post_name = Some(String::from("cs"));
            }
            _ => return Err("usage: ndb/cs [-f db] [-x net] [-s]"),
        }
    }

    let [p0, p1] = r::pipe().map_err(|_| "pipe failed")?;
    match r::rfork(F::PROC | F::FDG | F::NAMEG | F::NOTEG | F::NOWAIT) {
        Err(_) => {
            let _ = r::close(p0);
            let _ = r::close(p1);
            Err("rfork failed")
        }
        Ok(0) => {
            let _ = r::close(p0);
            let fs = CsFs::new(dbfile, netdir);
            let mut srv = Srv::new(fs, 8192);
            let mut tr = FdTransport { fd: p1 };
            let _ = srv.serve(&mut tr);
            let _ = r::close(p1);
            r::exits(None)
        }
        Ok(_) => {
            let _ = r::close(p1);
            if let Some(sname) = post_name {
                post_srv(&sname, p0);
            }
            let cnet = r::cstr(netdir.as_bytes()).map_err(|_| "bad netdir")?;
            let res = r::mount(p0, None, &cnet, BindFlags::BEFORE, c"");
            let _ = r::close(p0);
            res.map_err(|_| "mount /net/cs failed")
        }
    }
}

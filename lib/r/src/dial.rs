//! Plan 9 network connection API (`dial(2)`, `announce(2)`, `listen(2)`,
//! `accept(2)`, `reject(2)`, `netmkaddr(2)`).
//!
//! Speaks directly to Plan R's `#I` (`/net`) hierarchy and, when present,
//! consults `/net/cs` for hostname/service translation with a built-in numeric
//! and well-known service fallback for early boot.

use alloc::format;
use alloc::string::{String, ToString};
use alloc::vec::Vec;

use crate::{Access, Error, Fd, OpenFlags, OpenMode};

const RDWR: OpenMode = OpenMode {
    access: Access::ReadWrite,
    flags: OpenFlags::empty(),
};

const READ: OpenMode = OpenMode {
    access: Access::Read,
    flags: OpenFlags::empty(),
};

/// Well-known Plan 9 & Internet service ports used when `/net/cs` is not running.
#[must_use]
pub fn builtin_service_port(svc: &str) -> Option<u16> {
    if let Ok(p) = svc.parse::<u16>() {
        return Some(p);
    }
    match svc {
        "dns" | "domain" => Some(53),
        "dhcp" | "bootps" => Some(67),
        "bootpc" => Some(68),
        "http" => Some(80),
        "https" => Some(443),
        "9fs" => Some(564),
        "ticket" => Some(567),
        "secstore" => Some(5356),
        "exportfs" => Some(17007),
        "rexexec" => Some(17009),
        "ncpu" => Some(17010),
        "cpu" => Some(17013),
        "rcpu" => Some(17019),
        _ => None,
    }
}

/// Builds a canonical Plan 9 network address `net!host!service` from a possibly
/// partial `addr`, matching Plan 9's `netmkaddr(2)`.
#[must_use]
pub fn netmkaddr(addr: &str, defnet: Option<&str>, defsvc: Option<&str>) -> String {
    let net = defnet.unwrap_or("net");
    let bangs = addr.bytes().filter(|&b| b == b'!').count();
    match bangs {
        0 => match defsvc {
            Some(svc) => format!("{net}!{addr}!{svc}"),
            None => format!("{net}!{addr}"),
        },
        1 => {
            let first = addr.split('!').next().unwrap_or("");
            let is_net =
                first.starts_with('/') || matches!(first, "net" | "tcp" | "udp" | "icmp" | "icmpv6" | "il" | "tls");
            if is_net {
                match defsvc {
                    Some(svc) => format!("{addr}!{svc}"),
                    None => addr.to_string(),
                }
            } else {
                format!("{net}!{addr}")
            }
        }
        _ => addr.to_string(),
    }
}

/// An open network connection (holding both `data` and `ctl` descriptors).
#[derive(Debug)]
pub struct Conn {
    data: Option<Fd>,
    ctl: Option<Fd>,
    /// Conversation directory, e.g. `"/net/tcp/0"`.
    pub dir: String,
}

impl Conn {
    /// Raw data file descriptor.
    #[must_use]
    pub fn data_fd(&self) -> Fd {
        self.data.expect("Conn data fd taken")
    }

    /// Raw control file descriptor.
    #[must_use]
    pub fn ctl_fd(&self) -> Fd {
        self.ctl.expect("Conn ctl fd taken")
    }

    /// Consumes the `Conn`, closing `ctl` and returning ownership of the `data` fd.
    #[must_use]
    pub fn into_data(mut self) -> Fd {
        if let Some(c) = self.ctl.take() {
            let _ = crate::close(c);
        }
        self.data.take().expect("Conn data fd already taken")
    }

    /// Consumes the `Conn`, returning ownership of `(data_fd, ctl_fd)`.
    #[must_use]
    pub fn into_fds(mut self) -> (Fd, Fd) {
        let d = self.data.take().expect("Conn data fd already taken");
        let c = self.ctl.take().expect("Conn ctl fd already taken");
        (d, c)
    }

    /// Reads bytes from the connection's `data` file.
    pub fn read(&self, buf: &mut [u8]) -> Result<usize, Error> {
        crate::read(self.data_fd(), buf)
    }

    /// Writes bytes to the connection's `data` file.
    pub fn write(&self, buf: &[u8]) -> Result<usize, Error> {
        crate::write(self.data_fd(), buf)
    }

    /// Writes the entire buffer to `data`, looping on short writes.
    pub fn write_all(&self, mut buf: &[u8]) -> Result<(), Error> {
        while !buf.is_empty() {
            let n = self.write(buf)?;
            if n == 0 {
                return Err(Error::from_text(b"short write on network connection"));
            }
            buf = &buf[n..];
        }
        Ok(())
    }

    /// Sends a `hangup` control message on `ctl`.
    pub fn hangup(&self) -> Result<(), Error> {
        crate::write(self.ctl_fd(), b"hangup").map(drop)
    }

    /// Returns the trimmed contents of `{dir}/local`.
    pub fn local(&self) -> Result<String, Error> {
        read_dir_file(&self.dir, "local")
    }

    /// Returns the trimmed contents of `{dir}/remote`.
    pub fn remote(&self) -> Result<String, Error> {
        read_dir_file(&self.dir, "remote")
    }
}

impl Drop for Conn {
    fn drop(&mut self) {
        if let Some(d) = self.data.take() {
            let _ = crate::close(d);
        }
        if let Some(c) = self.ctl.take() {
            let _ = crate::close(c);
        }
    }
}

/// An announced listening endpoint (holding the listener's `ctl` descriptor).
#[derive(Debug)]
pub struct Listener {
    ctl: Option<Fd>,
    /// Conversation directory, e.g. `"/net/tcp/0"`.
    pub dir: String,
    /// Protocol root directory, e.g. `"/net/tcp"`.
    proto_dir: String,
}

impl Listener {
    /// Raw control file descriptor.
    #[must_use]
    pub fn ctl_fd(&self) -> Fd {
        self.ctl.expect("Listener ctl fd closed")
    }

    /// Blocks until an incoming call arrives (Plan 9 `listen(2)`).
    pub fn listen(&self) -> Result<Incoming, Error> {
        let listen_path = format!("{}/listen", self.dir);
        let cpath = crate::cstr(listen_path.as_bytes())?;
        let ctl = crate::open(&cpath, RDWR)?;
        let conv = match read_conv_num(ctl) {
            Ok(n) => n,
            Err(e) => {
                let _ = crate::close(ctl);
                return Err(e);
            }
        };
        let dir = format!("{}/{}", self.proto_dir, conv);
        Ok(Incoming { ctl: Some(ctl), dir })
    }

    /// Convenience: waits for the next incoming call and accepts it immediately.
    pub fn accept(&self) -> Result<Conn, Error> {
        self.listen()?.accept()
    }

    /// Returns the trimmed contents of `{dir}/local`.
    pub fn local(&self) -> Result<String, Error> {
        read_dir_file(&self.dir, "local")
    }
}

impl Drop for Listener {
    fn drop(&mut self) {
        if let Some(c) = self.ctl.take() {
            let _ = crate::write(c, b"hangup");
            let _ = crate::close(c);
        }
    }
}

/// An incoming call returned by [`Listener::listen`], ready to [`accept`](Incoming::accept)
/// or [`reject`](Incoming::reject).
#[derive(Debug)]
pub struct Incoming {
    ctl: Option<Fd>,
    /// Child conversation directory, e.g. `"/net/tcp/1"`.
    pub dir: String,
}

impl Incoming {
    /// Accepts the incoming call and opens its `data` file (Plan 9 `accept(2)`).
    pub fn accept(mut self) -> Result<Conn, Error> {
        let data_path = format!("{}/data", self.dir);
        let cpath = crate::cstr(data_path.as_bytes())?;
        let data = crate::open(&cpath, RDWR)?;
        let ctl = self.ctl.take();
        let dir = core::mem::take(&mut self.dir);
        Ok(Conn {
            data: Some(data),
            ctl,
            dir,
        })
    }

    /// Rejects the incoming call by hanging it up (Plan 9 `reject(2)`).
    pub fn reject(mut self, _reason: &str) -> Result<(), Error> {
        if let Some(c) = self.ctl.take() {
            let _ = crate::write(c, b"hangup");
            let _ = crate::close(c);
        }
        Ok(())
    }

    /// Returns the trimmed contents of `{dir}/remote`.
    pub fn remote(&self) -> Result<String, Error> {
        read_dir_file(&self.dir, "remote")
    }
}

impl Drop for Incoming {
    fn drop(&mut self) {
        if let Some(c) = self.ctl.take() {
            let _ = crate::close(c);
        }
    }
}

/// Dials a Plan 9 network address such as `"tcp!127.0.0.1!8080"` or `"net!host!http"`.
///
/// Queries `/net/cs` first when available; falls back to direct parsing of
/// numeric addresses and well-known service names.
pub fn dial(addr: &str, local: Option<&str>) -> Result<Conn, Error> {
    let candidates = resolve_cs(addr)?;
    let mut last_err = Error::from_text(b"dial: no address candidates");
    for (clone_path, target) in candidates {
        match dial_one(&clone_path, &target, local) {
            Ok(conn) => return Ok(conn),
            Err(e) => last_err = e,
        }
    }
    Err(last_err)
}

/// Announces a service on a Plan 9 address such as `"tcp!*!8080"` or `"tcp!127.0.0.1!0"`.
pub fn announce(addr: &str) -> Result<Listener, Error> {
    let candidates = resolve_cs(addr)?;
    let (clone_path, target) = candidates
        .into_iter()
        .next()
        .ok_or_else(|| Error::from_text(b"announce: bad address"))?;
    let proto_dir = clone_path.strip_suffix("/clone").unwrap_or("/net/tcp").to_string();

    let cclone = crate::cstr(clone_path.as_bytes())?;
    let ctl = crate::open(&cclone, RDWR)?;
    let conv = match read_conv_num(ctl) {
        Ok(n) => n,
        Err(e) => {
            let _ = crate::close(ctl);
            return Err(e);
        }
    };
    let msg = format!("announce {target}");
    if let Err(e) = crate::write(ctl, msg.as_bytes()) {
        let _ = crate::close(ctl);
        return Err(e);
    }
    let dir = format!("{proto_dir}/{conv}");
    Ok(Listener {
        ctl: Some(ctl),
        dir,
        proto_dir,
    })
}

fn dial_one(clone_path: &str, target: &str, local: Option<&str>) -> Result<Conn, Error> {
    let proto_dir = clone_path.strip_suffix("/clone").unwrap_or("/net/tcp");
    let cclone = crate::cstr(clone_path.as_bytes())?;
    let ctl = crate::open(&cclone, RDWR)?;
    let conv = match read_conv_num(ctl) {
        Ok(n) => n,
        Err(e) => {
            let _ = crate::close(ctl);
            return Err(e);
        }
    };
    let msg = match local {
        Some(lp) if !lp.is_empty() => format!("connect {target} {lp}"),
        _ => format!("connect {target}"),
    };
    if let Err(e) = crate::write(ctl, msg.as_bytes()) {
        let _ = crate::close(ctl);
        return Err(e);
    }
    let dir = format!("{proto_dir}/{conv}");
    let data_path = format!("{dir}/data");
    let cdata = crate::cstr(data_path.as_bytes())?;
    let data = match crate::open(&cdata, RDWR) {
        Ok(fd) => fd,
        Err(e) => {
            let _ = crate::close(ctl);
            return Err(e);
        }
    };
    Ok(Conn {
        data: Some(data),
        ctl: Some(ctl),
        dir,
    })
}

/// Queries `/net/cs` for `addr`, falling back to direct address parsing when
/// `/net/cs` is unavailable or `addr` is already numeric.
fn resolve_cs(addr: &str) -> Result<Vec<(String, String)>, Error> {
    if let Some(list) = query_cs(addr)
        && !list.is_empty()
    {
        return Ok(list);
    }
    parse_direct_addr(addr)
}

fn query_cs(addr: &str) -> Option<Vec<(String, String)>> {
    let fd = crate::open(c"/net/cs", RDWR).ok()?;
    if crate::write(fd, addr.as_bytes()).is_err() {
        let _ = crate::close(fd);
        return None;
    }
    let mut out = Vec::new();
    let mut buf = [0u8; 512];
    loop {
        match crate::read(fd, &mut buf) {
            Ok(0) | Err(_) => break,
            Ok(n) => {
                if let Ok(s) = core::str::from_utf8(&buf[..n]) {
                    for line in s.lines() {
                        let line = line.trim();
                        if let Some((clone_path, target)) = line.split_once(' ') {
                            out.push((clone_path.trim().to_string(), target.trim().to_string()));
                        }
                    }
                }
            }
        }
    }
    let _ = crate::close(fd);
    Some(out)
}

/// Parses `[netroot/]proto!host[!port]` directly without `/net/cs`.
pub(crate) fn parse_direct_addr(addr: &str) -> Result<Vec<(String, String)>, Error> {
    let mut parts = addr.split('!');
    let first = parts.next().ok_or_else(|| Error::from_text(b"bad dial address"))?;
    let host = parts.next().ok_or_else(|| Error::from_text(b"bad dial address"))?;
    let svc = parts.next();

    let (net_root, proto) = if let Some((dir, p)) = first.rsplit_once('/') {
        (dir, p)
    } else {
        ("/net", first)
    };
    let proto = if proto == "net" { "tcp" } else { proto };
    let clone = format!("{net_root}/{proto}/clone");

    let resolved_host = match host {
        "localhost" => "127.0.0.1",
        other => other,
    };

    let target = match svc {
        Some(s) if !s.is_empty() => {
            if let Some(p) = builtin_service_port(s) {
                format!("{resolved_host}!{p}")
            } else {
                format!("{resolved_host}!{s}")
            }
        }
        _ => resolved_host.to_string(),
    };
    Ok(alloc::vec![(clone, target)])
}

fn read_conv_num(ctl: Fd) -> Result<String, Error> {
    let mut buf = [0u8; 32];
    let n = crate::read(ctl, &mut buf)?;
    let s = core::str::from_utf8(&buf[..n])
        .map_err(|_| Error::from_text(b"non-utf8 clone id"))?
        .trim();
    if s.is_empty() {
        return Err(Error::from_text(b"empty clone id"));
    }
    Ok(s.to_string())
}

fn read_dir_file(dir: &str, name: &str) -> Result<String, Error> {
    let path = format!("{dir}/{name}");
    let cpath = crate::cstr(path.as_bytes())?;
    let fd = crate::open(&cpath, READ)?;
    let mut buf = [0u8; 128];
    let res = crate::read(fd, &mut buf);
    let _ = crate::close(fd);
    let n = res?;
    let s = core::str::from_utf8(&buf[..n])
        .map_err(|_| Error::from_text(b"non-utf8 net file"))?
        .trim();
    Ok(s.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn netmkaddr_matches_plan9() {
        assert_eq!(netmkaddr("127.0.0.1", Some("tcp"), Some("80")), "tcp!127.0.0.1!80");
        assert_eq!(netmkaddr("tcp!127.0.0.1", Some("tcp"), Some("80")), "tcp!127.0.0.1!80");
        assert_eq!(
            netmkaddr("127.0.0.1!8080", Some("tcp"), Some("80")),
            "tcp!127.0.0.1!8080"
        );
        assert_eq!(netmkaddr("udp!10.0.0.1!53", Some("tcp"), Some("80")), "udp!10.0.0.1!53");
        assert_eq!(
            netmkaddr("/net.alt/tcp!host", Some("tcp"), Some("9fs")),
            "/net.alt/tcp!host!9fs"
        );
    }

    #[test]
    fn direct_addr_parsing() {
        let r = parse_direct_addr("tcp!127.0.0.1!9fs").expect("parse");
        assert_eq!(
            r,
            alloc::vec![("/net/tcp/clone".to_string(), "127.0.0.1!564".to_string())]
        );
        let r = parse_direct_addr("net!localhost!rcpu").expect("parse");
        assert_eq!(
            r,
            alloc::vec![("/net/tcp/clone".to_string(), "127.0.0.1!17019".to_string())]
        );
    }
}

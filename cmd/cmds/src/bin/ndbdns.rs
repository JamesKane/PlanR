//! `ndb/dns`: Plan R DNS resolver server (`dns(8)`).
//!
//! Mounts a 9P server providing `/net/dns` (bound `BEFORE` `/net`) that
//! resolves names via local `ndb(6)`, an in-memory TTL cache, and RFC 1035 /
//! RFC 3596 upstream UDP/TCP DNS queries (supporting A, AAAA, CNAME, PTR,
//! TXT, MX, SRV, and compressed DNS names).
//!
//! Usage: `ndb/dns [-r] [-f dbfile] [-x netdir] [-s]`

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
use net::addr::{IpAddr, Ipv4Addr, Ipv6Addr};
use ninep::srv::{Fs, Result as SrvResult, Srv, Stat, Transport};
use r::{Access, BindFlags, OpenFlags, OpenMode, RforkFlags as F};

r::main!(run);

const QROOT: u64 = 1;
const QDNS: u64 = 2;

const TYPE_A: u16 = 1;
const TYPE_CNAME: u16 = 5;
const TYPE_PTR: u16 = 12;
const TYPE_MX: u16 = 15;
const TYPE_TXT: u16 = 16;
const TYPE_AAAA: u16 = 28;
const TYPE_SRV: u16 = 33;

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
struct DnsFile {
    is_root: bool,
    session_id: Cell<u64>,
}

struct CacheEntry {
    expires_sec: u64,
    lines: Vec<String>,
}

struct DnsFs {
    dbfile: String,
    netdir: String,
    db: Database,
    upstream: Vec<String>,
    cache: BTreeMap<(String, u16), CacheEntry>,
    next_txid: u16,
    next_session: u64,
    sessions: BTreeMap<u64, Vec<u8>>,
}

impl DnsFs {
    fn new(dbfile: String, netdir: String) -> Self {
        let mut fs = Self {
            dbfile,
            netdir,
            db: Database::new(),
            upstream: Vec::new(),
            cache: BTreeMap::new(),
            next_txid: 0x4242,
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
        let net_ndb = format!("{}/ndb", self.netdir);
        if let Ok(c) = r::cstr(net_ndb.as_bytes())
            && let Ok(bytes) = r::read_all(&c)
            && let Ok(s) = core::str::from_utf8(&bytes)
        {
            db.append(s);
        }
        let mut servers = Vec::new();
        for t in &db.tuples {
            for dns_ip in t.get_all("dns") {
                if dns_ip.parse::<IpAddr>().is_ok() && !servers.iter().any(|x| x == dns_ip) {
                    servers.push(dns_ip.to_string());
                }
            }
        }
        self.db = db;
        self.upstream = servers;
    }

    fn resolve(&mut self, query: &str) -> Result<String, &'static str> {
        let q = query.trim();
        if q == "refresh" {
            self.reload();
            self.cache.clear();
            return Ok(String::new());
        }
        let mut parts = q.split_ascii_whitespace();
        let name = parts.next().ok_or("empty dns query")?;
        let rr_name = parts.next().unwrap_or("ip");
        let qtype = match rr_name {
            "ip" | "a" | "A" => TYPE_A,
            "ipv6" | "aaaa" | "AAAA" => TYPE_AAAA,
            "ptr" | "PTR" => TYPE_PTR,
            "cname" | "CNAME" => TYPE_CNAME,
            "txt" | "TXT" => TYPE_TXT,
            "mx" | "MX" => TYPE_MX,
            "srv" | "SRV" => TYPE_SRV,
            _ => return Err("unsupported dns rr type"),
        };

        // 1. Check local NDB first for A / AAAA / PTR.
        let mut local = Vec::new();
        if qtype == TYPE_A || qtype == TYPE_AAAA {
            for ip_s in self.db.resolve_host(name) {
                if let Ok(ip) = ip_s.parse::<IpAddr>() {
                    if qtype == TYPE_A && ip.is_v4() {
                        local.push(format!("{name} ip {ip_s}"));
                    } else if qtype == TYPE_AAAA && ip.is_v6() {
                        local.push(format!("{name} ipv6 {ip_s}"));
                    }
                }
            }
        } else if qtype == TYPE_PTR
            && let Some(dom) = self
                .db
                .lookup("ip", name, "dom")
                .or_else(|| self.db.lookup("ip", name, "sys"))
        {
            local.push(format!("{name} ptr {dom}"));
        }
        if !local.is_empty() {
            return Ok(join_lines(&local));
        }

        // 2. Check TTL cache.
        let now = r::nsec() / 1_000_000_000;
        let key = (name.to_ascii_lowercase(), qtype);
        if let Some(ent) = self.cache.get(&key)
            && ent.expires_sec > now
        {
            return Ok(join_lines(&ent.lines));
        }

        // 3. Query upstream DNS servers (UDP, falling back to TCP on TC=1).
        let qname = if qtype == TYPE_PTR && !name.to_ascii_lowercase().ends_with(".arpa") {
            reverse_ptr_name(name).unwrap_or_else(|| name.to_string())
        } else {
            name.to_string()
        };

        let servers = self.upstream.clone();
        for srv in servers {
            let txid = fresh_txid(&mut self.next_txid);
            let pkt = encode_dns_query(txid, &qname, qtype);
            if let Some(resp) = send_dns_udp(&self.netdir, &srv, &pkt)
                && let Some((truncated, ttl, lines)) = parse_dns_response(txid, name, &qname, qtype, &resp)
            {
                let final_lines = if truncated {
                    send_dns_tcp(&self.netdir, &srv, &pkt)
                        .and_then(|r| parse_dns_response(txid, name, &qname, qtype, &r))
                        .map_or(lines, |(_, _, l)| l)
                } else {
                    lines
                };
                if !final_lines.is_empty() {
                    let ttl_s = u64::from(ttl.clamp(5, 3600));
                    self.cache.insert(
                        key,
                        CacheEntry {
                            expires_sec: now.saturating_add(ttl_s),
                            lines: final_lines.clone(),
                        },
                    );
                    return Ok(join_lines(&final_lines));
                }
            }
        }
        Err("dns: name not found")
    }
}

fn join_lines(lines: &[String]) -> String {
    let mut out = String::new();
    for l in lines {
        out.push_str(l);
        out.push('\n');
    }
    out
}

fn reverse_ptr_name(ip: &str) -> Option<String> {
    match ip.parse::<IpAddr>().ok()? {
        IpAddr::V4(Ipv4Addr([a, b, c, d])) => Some(format!("{d}.{c}.{b}.{a}.in-addr.arpa")),
        IpAddr::V6(Ipv6Addr(bytes)) => {
            let mut s = String::new();
            for &b in bytes.iter().rev() {
                let _ = write!(s, "{:x}.{:x}.", b & 0xf, b >> 4);
            }
            s.push_str("ip6.arpa");
            Some(s)
        }
    }
}

fn encode_dns_query(txid: u16, name: &str, qtype: u16) -> Vec<u8> {
    let mut out = Vec::with_capacity(64);
    out.extend_from_slice(&txid.to_be_bytes());
    out.extend_from_slice(&0x0100u16.to_be_bytes()); // RD=1
    out.extend_from_slice(&1u16.to_be_bytes()); // QDCOUNT=1
    out.extend_from_slice(&0u16.to_be_bytes()); // ANCOUNT
    out.extend_from_slice(&0u16.to_be_bytes()); // NSCOUNT
    out.extend_from_slice(&0u16.to_be_bytes()); // ARCOUNT
    for label in name.trim_end_matches('.').split('.') {
        if label.is_empty() || label.len() > 63 {
            continue;
        }
        #[allow(clippy::cast_possible_truncation)]
        out.push(label.len() as u8);
        out.extend_from_slice(label.as_bytes());
    }
    out.push(0);
    out.extend_from_slice(&qtype.to_be_bytes());
    out.extend_from_slice(&1u16.to_be_bytes()); // CLASS IN
    out
}

fn decode_dns_name(pkt: &[u8], mut off: usize) -> Option<(String, usize)> {
    let mut name = String::new();
    let mut jumped = false;
    let mut next_off = off;
    let mut hops = 0usize;

    while off < pkt.len() && hops < 64 {
        let len = pkt[off];
        if len == 0 {
            if !jumped {
                next_off = off + 1;
            }
            return Some((name, next_off));
        }
        if len & 0xc0 == 0xc0 {
            if off + 1 >= pkt.len() {
                return None;
            }
            let ptr = (usize::from(len & 0x3f) << 8) | usize::from(pkt[off + 1]);
            if !jumped {
                next_off = off + 2;
                jumped = true;
            }
            off = ptr;
            hops += 1;
        } else {
            let l = usize::from(len);
            if off + 1 + l > pkt.len() {
                return None;
            }
            if !name.is_empty() {
                name.push('.');
            }
            let label = core::str::from_utf8(&pkt[off + 1..off + 1 + l]).ok()?;
            name.push_str(label);
            off += 1 + l;
            hops += 1;
        }
    }
    None
}

/// An unpredictable transaction id: an off-path host that cannot guess it
/// cannot forge an answer. Falls back to a counter only if the kernel has no
/// randomness to give.
fn fresh_txid(fallback: &mut u16) -> u16 {
    let mut b = [0u8; 2];
    if r::getrandom(&mut b).is_ok() {
        u16::from_be_bytes(b)
    } else {
        *fallback = fallback.wrapping_add(1);
        *fallback
    }
}

/// The offset just past the question, if the packet carries exactly one and
/// it is the question we asked.
fn question_end(pkt: &[u8], qdcount: u16, qname: &str, qtype: u16) -> Option<usize> {
    if qdcount != 1 {
        return None;
    }
    let (asked, next) = decode_dns_name(pkt, 12)?;
    let end = next.checked_add(4)?;
    if end > pkt.len()
        || !same_name(&asked, qname)
        || u16::from_be_bytes([pkt[next], pkt[next + 1]]) != qtype
        || u16::from_be_bytes([pkt[next + 2], pkt[next + 3]]) != 1
    {
        return None;
    }
    Some(end)
}

fn same_name(a: &str, b: &str) -> bool {
    a.trim_end_matches('.').eq_ignore_ascii_case(b.trim_end_matches('.'))
}

/// Parses a response to the query `(qname, qtype)` with id `txid`. It must be
/// a response (QR set) carrying exactly our question, and only answer records
/// owned by the name we asked for, or by a name a CNAME chain from it reaches,
/// are used. `req_name` only labels the output lines.
fn parse_dns_response(
    txid: u16,
    req_name: &str,
    qname: &str,
    qtype: u16,
    pkt: &[u8],
) -> Option<(bool, u32, Vec<String>)> {
    if pkt.len() < 12 {
        return None;
    }
    let id = u16::from_be_bytes([pkt[0], pkt[1]]);
    if id != txid {
        return None;
    }
    let flags = u16::from_be_bytes([pkt[2], pkt[3]]);
    if flags & 0x8000 == 0 {
        return None;
    }
    let truncated = (flags & 0x0200) != 0;
    let rcode = flags & 0x000f;
    if rcode != 0 {
        return Some((truncated, 0, Vec::new()));
    }
    let qdcount = u16::from_be_bytes([pkt[4], pkt[5]]);
    let ancount = u16::from_be_bytes([pkt[6], pkt[7]]);

    let off = question_end(pkt, qdcount, qname, qtype)?;
    let mut off = off;
    let mut owners: Vec<String> = alloc::vec![String::from(qname)];

    let mut min_ttl = u32::MAX;
    let mut lines = Vec::new();
    for _ in 0..ancount {
        let (owner, next) = decode_dns_name(pkt, off)?;
        if next + 10 > pkt.len() {
            break;
        }
        let rclass = u16::from_be_bytes([pkt[next + 2], pkt[next + 3]]);
        let ours = rclass == 1 && owners.iter().any(|o| same_name(o, &owner));
        let rtype = u16::from_be_bytes([pkt[next], pkt[next + 1]]);
        let ttl = u32::from_be_bytes([pkt[next + 4], pkt[next + 5], pkt[next + 6], pkt[next + 7]]);
        let rdlen = usize::from(u16::from_be_bytes([pkt[next + 8], pkt[next + 9]]));
        let rdata_off = next + 10;
        if rdata_off + rdlen > pkt.len() {
            break;
        }
        let rdata = &pkt[rdata_off..rdata_off + rdlen];
        if !ours {
            // An answer about some other name: skip it, never use it.
            off = rdata_off + rdlen;
            continue;
        }
        min_ttl = min_ttl.min(ttl);
        match rtype {
            TYPE_A if rdlen == 4 => {
                let ip = Ipv4Addr([rdata[0], rdata[1], rdata[2], rdata[3]]);
                lines.push(format!("{req_name} ip {ip}"));
            }
            TYPE_AAAA if rdlen == 16 => {
                let mut a = [0u8; 16];
                a.copy_from_slice(rdata);
                let ip = Ipv6Addr(a);
                lines.push(format!("{req_name} ipv6 {ip}"));
            }
            TYPE_CNAME => {
                if let Some((target, _)) = decode_dns_name(pkt, rdata_off) {
                    owners.push(target.clone());
                    lines.push(format!("{req_name} cname {target}"));
                }
            }
            TYPE_PTR => {
                if let Some((target, _)) = decode_dns_name(pkt, rdata_off) {
                    lines.push(format!("{req_name} ptr {target}"));
                }
            }
            TYPE_TXT if rdlen >= 1 => {
                let l = usize::from(rdata[0]).min(rdlen - 1);
                if let Ok(txt) = core::str::from_utf8(&rdata[1..=l]) {
                    lines.push(format!("{req_name} txt {txt}"));
                }
            }
            TYPE_MX if rdlen >= 3 => {
                let pref = u16::from_be_bytes([rdata[0], rdata[1]]);
                if let Some((target, _)) = decode_dns_name(pkt, rdata_off + 2) {
                    lines.push(format!("{req_name} mx {pref} {target}"));
                }
            }
            TYPE_SRV if rdlen >= 7 => {
                let pri = u16::from_be_bytes([rdata[0], rdata[1]]);
                let wt = u16::from_be_bytes([rdata[2], rdata[3]]);
                let port = u16::from_be_bytes([rdata[4], rdata[5]]);
                if let Some((target, _)) = decode_dns_name(pkt, rdata_off + 6) {
                    lines.push(format!("{req_name} srv {pri} {wt} {port} {target}"));
                }
            }
            _ => {}
        }
        off = rdata_off + rdlen;
    }
    Some((truncated, if min_ttl == u32::MAX { 60 } else { min_ttl }, lines))
}

fn send_dns_udp(netdir: &str, server: &str, pkt: &[u8]) -> Option<Vec<u8>> {
    let addr = format!("{netdir}/udp!{server}!53");
    let conn = r::dial::dial(&addr, None).ok()?;
    conn.write_all(pkt).ok()?;
    // Wait with alarm timeout (2 seconds) so unreachable DNS doesn't hang forever.
    r::alarm(2000);
    let mut buf = [0u8; 1500];
    let res = conn.read(&mut buf);
    r::alarm(0);
    let n = res.ok()?;
    Some(buf[..n].to_vec())
}

fn send_dns_tcp(netdir: &str, server: &str, pkt: &[u8]) -> Option<Vec<u8>> {
    let addr = format!("{netdir}/tcp!{server}!53");
    let conn = r::dial::dial(&addr, None).ok()?;
    let len = u16::try_from(pkt.len()).ok()?;
    let mut framed = Vec::with_capacity(2 + pkt.len());
    framed.extend_from_slice(&len.to_be_bytes());
    framed.extend_from_slice(pkt);
    conn.write_all(&framed).ok()?;
    let mut hdr = [0u8; 2];
    if conn.read(&mut hdr).ok()? < 2 {
        return None;
    }
    let want = usize::from(u16::from_be_bytes(hdr));
    let mut out = Vec::with_capacity(want);
    let mut tmp = [0u8; 1024];
    while out.len() < want {
        let n = conn.read(&mut tmp).ok()?;
        if n == 0 {
            break;
        }
        let take = n.min(want - out.len());
        out.extend_from_slice(&tmp[..take]);
    }
    Some(out)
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

fn dns_stat() -> Stat {
    Stat {
        qid: Qid {
            path: QDNS,
            vers: 0,
            ty: QTFILE,
        },
        mode: 0o666,
        atime: 0,
        mtime: 0,
        length: 0,
        name: String::from("dns"),
        uid: String::from("sys"),
        gid: String::from("sys"),
        muid: String::from("sys"),
    }
}

impl Fs for DnsFs {
    type File = DnsFile;

    fn attach(&mut self, _uname: &str, _aname: &str) -> SrvResult<Self::File> {
        Ok(DnsFile {
            is_root: true,
            session_id: Cell::new(0),
        })
    }

    fn qid(&self, f: &Self::File) -> Qid {
        if f.is_root { root_stat().qid } else { dns_stat().qid }
    }

    fn walk(&mut self, dir: &Self::File, name: &str, _uname: &str) -> SrvResult<Self::File> {
        if name == ".." {
            return Ok(DnsFile {
                is_root: true,
                session_id: Cell::new(0),
            });
        }
        if dir.is_root && name == "dns" {
            return Ok(DnsFile {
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
            Some(dns_stat())
        } else {
            None
        }
    }

    fn write(&mut self, f: &Self::File, _offset: u64, data: &[u8], _uname: &str) -> SrvResult<usize> {
        if f.is_root {
            return Err("cannot write directory".into());
        }
        let q = core::str::from_utf8(data).map_err(|_| "bad utf8")?;
        let reply = self.resolve(q)?;
        self.sessions.insert(f.session_id.get(), reply.into_bytes());
        Ok(data.len())
    }

    fn stat(&mut self, f: &Self::File) -> SrvResult<Stat> {
        if f.is_root { Ok(root_stat()) } else { Ok(dns_stat()) }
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

extern "C" fn alarm_handler(_: *mut r::Ureg, _: *const u8) {
    let _ = r::noted(r::NoteHow::Cont);
}

fn run(args: r::Args) -> Result<(), &'static str> {
    let _ = r::notify(Some(alarm_handler));
    let mut opts = r::Opts::new(args.iter());
    let mut dbfile = String::from("/lib/ndb/local");
    let mut netdir = String::from("/net");
    let mut post_name: Option<String> = None;

    while let Some(opt) = opts.next() {
        match opt {
            'r' => {} // resolver mode (default)
            'f' => {
                let v = opts.arg().ok_or("usage: ndb/dns [-r] [-f db] [-x net] [-s]")?;
                dbfile = String::from_utf8_lossy(v).into_owned();
            }
            'x' => {
                let v = opts.arg().ok_or("usage: ndb/dns [-r] [-f db] [-x net] [-s]")?;
                netdir = String::from_utf8_lossy(v).into_owned();
            }
            's' => {
                post_name = Some(String::from("dns"));
            }
            _ => return Err("usage: ndb/dns [-r] [-f db] [-x net] [-s]"),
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
            let fs = DnsFs::new(dbfile, netdir);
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
            res.map_err(|_| "mount /net/dns failed")
        }
    }
}

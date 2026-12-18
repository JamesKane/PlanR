//! `auth/factotum`: Plan R credential agent (`factotum(4)`), modernized for
//! ADR 0012 `p9r1`.
//!
//! Mounts a 9P filesystem at `/mnt/factotum` exposing:
//! - `ctl`: read lists stored keys (secrets redacted); write
//!   `key proto=p9r1 dom=<d> user=<u> !password=<p>` (or `!hex=<64hex>`),
//!   `delkey ...`, `authsrv <addr>`
//! - `proto`: lists `"p9r1 p9any\n"`
//! - `rpc`: per-open authentication state machine (`start`, `read`, `write`, `authinfo`)
//!   supporting 3-party `p9r1` via `authsrv` (minting `#¤/caphash` capabilities
//!   on the server side when running as hostowner!)
//! - `log`, `confirm`, `needkey`
//!
//! Usage: `auth/factotum [-m mtpt] [-a authsrv_addr] [-s srvname] [-k "key ..."]`

#![no_std]
#![no_main]

extern crate alloc;

use alloc::collections::BTreeMap;
use alloc::format;
use alloc::string::{String, ToString};
use alloc::vec;
use alloc::vec::Vec;
use core::cell::Cell;
use core::fmt::Write as _;

use abi::{DMDIR, QTDIR, QTFILE, Qid};
use auth::{
    AAD_CLIENT_AUTH, AAD_CLIENT_TICKET, AAD_SERVER_AUTH, AAD_SERVER_TICKET, AuthInfo, TicketReply, TicketReq,
    derive_user_key, make_capability, open_authenticator, open_ticket, pak_derive, pak_public_key, seal_authenticator,
};
use ninep::srv::{Fs, Result as SrvResult, Srv, Stat, Transport};
use r::{Access, BindFlags, OpenFlags, OpenMode, RforkFlags as F};
use sec::ct::ct_eq;
use sec::tls::{decode_hex, encode_hex};

r::main!(run);

const QROOT: u64 = 1;
const QCTL: u64 = 2;
const QRPC: u64 = 3;
const QPROTO: u64 = 4;
const QLOG: u64 = 5;
const QCONFIRM: u64 = 6;
const QNEEDKEY: u64 = 7;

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
struct StoredKey {
    proto: String,
    dom: String,
    user: String,
    key: [u8; 32],
}

enum RpcState {
    Idle,
    /// Server side: sent `s_nonce || hostid || dom`, waiting for client's `T_s || auth_c`.
    ServerWaitTicket {
        dom: String,
        hostid: String,
        s_nonce: [u8; 16],
        k_server: [u8; 32],
        pending_out: Vec<u8>,
    },
    /// Server side: validated `T_s` and `auth_c`, ready to emit `auth_s` and finish.
    ServerSendAuth {
        pending_out: Vec<u8>,
        info: AuthInfo,
    },
    /// Client side: waiting to receive `s_nonce || hostid || dom` from server.
    ClientWaitChallenge {
        dom: String,
        user: String,
        authsrv: String,
        k_client: [u8; 32],
    },
    /// Client side: fetched tickets, ready to emit `T_s || auth_c`, then read `auth_s`.
    ClientSendTicket {
        pending_out: Vec<u8>,
        c_nonce: [u8; 16],
        info: AuthInfo,
    },
    /// Client side: waiting for server's `auth_s`.
    ClientWaitServerAuth {
        c_nonce: [u8; 16],
        info: AuthInfo,
    },
    Done {
        info: AuthInfo,
    },
}

struct RpcSession {
    state: RpcState,
    last_reply: Vec<u8>,
}

#[derive(Clone)]
struct FFile {
    qid: u64,
    sid: Cell<u64>,
}

struct FactotumFs {
    keys: Vec<StoredKey>,
    authsrv: String,
    logs: Vec<String>,
    next_sid: u64,
    sessions: BTreeMap<u64, RpcSession>,
}

impl FactotumFs {
    fn new(authsrv: String) -> Self {
        Self {
            keys: Vec::new(),
            authsrv,
            logs: Vec::new(),
            next_sid: 1,
            sessions: BTreeMap::new(),
        }
    }

    fn log(&mut self, msg: String) {
        if self.logs.len() >= 64 {
            self.logs.remove(0);
        }
        self.logs.push(msg);
    }

    fn find_key(&self, dom: &str, user: &str) -> Option<&StoredKey> {
        self.keys
            .iter()
            .find(|k| k.proto == "p9r1" && (dom.is_empty() || k.dom == dom) && (user.is_empty() || k.user == user))
    }

    fn add_key_line(&mut self, line: &str) -> Result<(), &'static str> {
        let mut proto = String::from("p9r1");
        let mut dom = String::new();
        let mut user = String::new();
        let mut pass: Option<String> = None;
        let mut hex_key: Option<String> = None;
        for tok in line.split_ascii_whitespace() {
            if tok == "key" {
                continue;
            }
            if let Some((k, v)) = tok.split_once('=') {
                let v = v.trim_matches('\'');
                match k {
                    "proto" => proto = v.to_string(),
                    "dom" => dom = v.to_string(),
                    "user" => user = v.to_string(),
                    "!password" => pass = Some(v.to_string()),
                    "!hex" => hex_key = Some(v.to_string()),
                    _ => {}
                }
            }
        }
        if dom.is_empty() || user.is_empty() {
            return Err("factotum: key requires dom= and user=");
        }
        let key = if let Some(hk) = hex_key {
            let b = decode_hex(&hk).ok_or("factotum: bad !hex")?;
            b.try_into().map_err(|_| "factotum: !hex must be 32 bytes")?
        } else if let Some(p) = pass {
            derive_user_key(p.as_bytes(), &dom, &user)
        } else {
            return Err("factotum: key requires !password= or !hex=");
        };
        self.keys
            .retain(|k| !(k.proto == proto && k.dom == dom && k.user == user));
        self.keys.push(StoredKey { proto, dom, user, key });
        Ok(())
    }

    fn handle_ctl(&mut self, text: &str) -> Result<(), &'static str> {
        for line in text.lines() {
            let line = line.trim();
            if line.is_empty() {
                continue;
            }
            if line.starts_with("key ") {
                self.add_key_line(line)?;
            } else if let Some(rest) = line.strip_prefix("authsrv ") {
                self.authsrv = rest.trim().to_string();
            } else if line.starts_with("delkey") {
                self.keys.clear();
            } else {
                return Err("factotum: unknown ctl command");
            }
        }
        Ok(())
    }

    #[allow(clippy::too_many_lines)]
    fn handle_rpc(&mut self, sid: u64, cmd_bytes: &[u8]) -> Vec<u8> {
        let Ok(cmd) = core::str::from_utf8(cmd_bytes) else {
            return b"error bad utf8".to_vec();
        };
        let cmd = cmd.trim();
        if let Some(rest) = cmd.strip_prefix("start ") {
            let mut role = String::new();
            let mut dom = String::new();
            let mut user = String::new();
            let mut hostid = String::new();
            let mut authsrv = self.authsrv.clone();
            for tok in rest.split_ascii_whitespace() {
                if let Some((k, v)) = tok.split_once('=') {
                    match k {
                        "role" => role = v.to_string(),
                        "dom" => dom = v.to_string(),
                        "user" => user = v.to_string(),
                        "hostid" => hostid = v.to_string(),
                        "authsrv" => authsrv = v.to_string(),
                        _ => {}
                    }
                }
            }
            match role.as_str() {
                "server" => {
                    let Some(sk) = self.find_key(&dom, &hostid).cloned() else {
                        return b"needkey proto=p9r1".to_vec();
                    };
                    let mut s_nonce = [0u8; 16];
                    if r::getrandom(&mut s_nonce).is_err() {
                        return b"error no randomness".to_vec();
                    }
                    // Challenge wire payload: s_nonce[16] || u16(dom.len) || dom || u16(hostid.len) || hostid
                    let mut chal = Vec::with_capacity(20 + sk.dom.len() + sk.user.len());
                    chal.extend_from_slice(&s_nonce);
                    #[allow(clippy::cast_possible_truncation)]
                    {
                        chal.extend_from_slice(&(sk.dom.len() as u16).to_be_bytes());
                        chal.extend_from_slice(sk.dom.as_bytes());
                        chal.extend_from_slice(&(sk.user.len() as u16).to_be_bytes());
                        chal.extend_from_slice(sk.user.as_bytes());
                    }
                    self.sessions.insert(
                        sid,
                        RpcSession {
                            state: RpcState::ServerWaitTicket {
                                dom: sk.dom,
                                hostid: sk.user,
                                s_nonce,
                                k_server: sk.key,
                                pending_out: chal,
                            },
                            last_reply: Vec::new(),
                        },
                    );
                    return b"ok".to_vec();
                }
                "client" => {
                    let Some(ck) = self.find_key(&dom, &user).cloned() else {
                        return b"needkey proto=p9r1".to_vec();
                    };
                    self.sessions.insert(
                        sid,
                        RpcSession {
                            state: RpcState::ClientWaitChallenge {
                                dom: ck.dom,
                                user: ck.user,
                                authsrv,
                                k_client: ck.key,
                            },
                            last_reply: Vec::new(),
                        },
                    );
                    return b"ok".to_vec();
                }
                _ => return b"error unsupported role".to_vec(),
            }
        }

        if cmd == "read" {
            let Some(sess) = self.sessions.get_mut(&sid) else {
                return b"error no active rpc".to_vec();
            };
            let next = match core::mem::replace(&mut sess.state, RpcState::Idle) {
                RpcState::ServerWaitTicket {
                    dom,
                    hostid,
                    s_nonce,
                    k_server,
                    pending_out,
                } => {
                    if pending_out.is_empty() {
                        sess.state = RpcState::ServerWaitTicket {
                            dom,
                            hostid,
                            s_nonce,
                            k_server,
                            pending_out,
                        };
                        return b"phase waiting for write".to_vec();
                    }
                    let reply = format!("ok {}", encode_hex(&pending_out)).into_bytes();
                    sess.state = RpcState::ServerWaitTicket {
                        dom,
                        hostid,
                        s_nonce,
                        k_server,
                        pending_out: Vec::new(),
                    };
                    return reply;
                }
                RpcState::ServerSendAuth { pending_out, info } => {
                    let reply = format!("ok {}", encode_hex(&pending_out)).into_bytes();
                    sess.state = RpcState::Done { info };
                    return reply;
                }
                RpcState::ClientSendTicket {
                    pending_out,
                    c_nonce,
                    info,
                } => {
                    let reply = format!("ok {}", encode_hex(&pending_out)).into_bytes();
                    sess.state = RpcState::ClientWaitServerAuth { c_nonce, info };
                    return reply;
                }
                RpcState::Done { info } => {
                    sess.state = RpcState::Done { info };
                    return b"done haveai".to_vec();
                }
                other => other,
            };
            sess.state = next;
            return b"phase need write".to_vec();
        }

        if let Some(hex_data) = cmd.strip_prefix("write ") {
            let Some(payload) = decode_hex(hex_data.trim()) else {
                return b"error bad hex payload".to_vec();
            };
            let Some(sess) = self.sessions.get_mut(&sid) else {
                return b"error no active rpc".to_vec();
            };
            match core::mem::replace(&mut sess.state, RpcState::Idle) {
                RpcState::ServerWaitTicket {
                    dom,
                    hostid: _,
                    s_nonce,
                    k_server,
                    ..
                } => {
                    // Payload: u16(ts_len) || T_s || auth_c
                    if payload.len() < 2 {
                        return b"error truncated client ticket".to_vec();
                    }
                    let ts_len = usize::from(u16::from_be_bytes([payload[0], payload[1]]));
                    if 2 + ts_len > payload.len() {
                        return b"error bad ticket len".to_vec();
                    }
                    let ts_raw = &payload[2..2 + ts_len];
                    let auth_c = &payload[2 + ts_len..];
                    let Ok(tb) = open_ticket(&k_server, AAD_SERVER_TICKET, ts_raw) else {
                        return b"error invalid server ticket".to_vec();
                    };
                    if tb.server_nonce != s_nonce {
                        return b"error ticket server nonce mismatch".to_vec();
                    }
                    if open_authenticator(&tb.session_key, AAD_CLIENT_AUTH, &s_nonce, auth_c).is_err() {
                        return b"error invalid client authenticator".to_vec();
                    }
                    let mut n_as = [0u8; 12];
                    if r::getrandom(&mut n_as).is_err() {
                        return b"error no randomness".to_vec();
                    }
                    let auth_s = seal_authenticator(&tb.session_key, &n_as, AAD_SERVER_AUTH, &tb.client_nonce, &[]);
                    let cap = mint_kernel_cap(&tb.suid);
                    let info = AuthInfo {
                        cuid: tb.cuid.clone(),
                        suid: tb.suid.clone(),
                        cap,
                        secret: tb.session_key,
                    };
                    sess.state = RpcState::ServerSendAuth {
                        pending_out: auth_s,
                        info,
                    };
                    self.log(format!("auth ok server dom={dom} user={}", tb.cuid));
                    return b"ok".to_vec();
                }
                RpcState::ClientWaitChallenge {
                    dom,
                    user,
                    authsrv,
                    k_client,
                } => {
                    // Challenge: s_nonce[16] || u16(dom.len) || dom || u16(hostid.len) || hostid
                    if payload.len() < 20 {
                        return b"error bad server challenge".to_vec();
                    }
                    let s_nonce: [u8; 16] = payload[0..16].try_into().unwrap();
                    let dlen = usize::from(u16::from_be_bytes([payload[16], payload[17]]));
                    if 18 + dlen + 2 > payload.len() {
                        return b"error bad challenge dom".to_vec();
                    }
                    let srv_dom = core::str::from_utf8(&payload[18..18 + dlen]).unwrap_or(&dom);
                    let h_off = 18 + dlen;
                    let hlen = usize::from(u16::from_be_bytes([payload[h_off], payload[h_off + 1]]));
                    if h_off + 2 + hlen > payload.len() {
                        return b"error bad challenge hostid".to_vec();
                    }
                    let hostid = core::str::from_utf8(&payload[h_off + 2..h_off + 2 + hlen]).unwrap_or("");

                    let mut ent = [0u8; 60];
                    if r::getrandom(&mut ent).is_err() {
                        return b"error no randomness".to_vec();
                    }
                    let c_pak_sec: [u8; 32] = ent[0..32].try_into().unwrap();
                    let c_nonce: [u8; 16] = ent[32..48].try_into().unwrap();
                    let n_ac: [u8; 12] = ent[48..60].try_into().unwrap();
                    let c_pak_pub = pak_public_key(&c_pak_sec);

                    let req = TicketReq {
                        authdom: srv_dom.to_string(),
                        hostid: hostid.to_string(),
                        uid: user.clone(),
                        client_nonce: c_nonce,
                        server_nonce: s_nonce,
                        client_pak_pub: c_pak_pub,
                    };
                    let Ok(rep) = fetch_tickets(&authsrv, &req) else {
                        return b"error authsrv failed".to_vec();
                    };
                    let Ok(pak) = pak_derive(
                        &k_client,
                        srv_dom,
                        &user,
                        hostid,
                        &c_pak_pub,
                        &rep.server_pak_pub,
                        &c_pak_sec,
                        &rep.server_pak_pub,
                    ) else {
                        return b"error pak derive failed".to_vec();
                    };
                    if !ct_eq(&pak.confirm_s, &rep.server_confirm) {
                        return b"error authsrv key confirm mismatch".to_vec();
                    }
                    let Ok(tc) = open_ticket(&pak.key, AAD_CLIENT_TICKET, &rep.client_ticket) else {
                        return b"error open client ticket failed".to_vec();
                    };
                    let auth_c = seal_authenticator(&tc.session_key, &n_ac, AAD_CLIENT_AUTH, &s_nonce, &[]);
                    let mut out = Vec::with_capacity(2 + rep.server_ticket.len() + auth_c.len());
                    #[allow(clippy::cast_possible_truncation)]
                    out.extend_from_slice(&(rep.server_ticket.len() as u16).to_be_bytes());
                    out.extend_from_slice(&rep.server_ticket);
                    out.extend_from_slice(&auth_c);

                    let info = AuthInfo {
                        cuid: tc.cuid.clone(),
                        suid: tc.suid.clone(),
                        cap: None,
                        secret: tc.session_key,
                    };
                    sess.state = RpcState::ClientSendTicket {
                        pending_out: out,
                        c_nonce,
                        info,
                    };
                    return b"ok".to_vec();
                }
                RpcState::ClientWaitServerAuth { c_nonce, info } => {
                    if open_authenticator(&info.secret, AAD_SERVER_AUTH, &c_nonce, &payload).is_err() {
                        return b"error server authenticator invalid".to_vec();
                    }
                    let log_msg = format!("auth ok client user={}", info.cuid);
                    sess.state = RpcState::Done { info };
                    self.log(log_msg);
                    return b"done haveai".to_vec();
                }
                other => {
                    sess.state = other;
                    return b"error unexpected write".to_vec();
                }
            }
        }

        if cmd == "authinfo" {
            let Some(sess) = self.sessions.get(&sid) else {
                return b"error no session".to_vec();
            };
            if let RpcState::Done { info } = &sess.state {
                return format!("ok {}", info.encode_rpc()).into_bytes();
            }
            return b"error auth not complete".to_vec();
        }

        b"error unknown rpc".to_vec()
    }
}

fn mint_kernel_cap(to_user: &str) -> Option<String> {
    let from = r::read_all(c"/dev/user").ok()?;
    let from_s = core::str::from_utf8(&from).ok()?.trim();
    let mut rand = [0u8; 24];
    r::getrandom(&mut rand).ok()?;
    let (hash, cap_str) = make_capability(from_s, to_user, &rand);
    let fd = r::open(
        c"#¤/caphash",
        OpenMode {
            access: Access::Write,
            flags: OpenFlags::empty(),
        },
    )
    .ok()?;
    let ok = r::write(fd, &hash).is_ok();
    let _ = r::close(fd);
    ok.then_some(cap_str)
}

fn fetch_tickets(authsrv_addr: &str, req: &TicketReq) -> Result<TicketReply, &'static str> {
    let dial_addr = r::dial::netmkaddr(authsrv_addr, Some("tcp"), Some("ticket"));
    let conn = r::dial::dial(&dial_addr, None).map_err(|_| "dial authsrv failed")?;
    let wire = req.encode()?;
    let len = u16::try_from(wire.len()).map_err(|_| "req too large")?;
    conn.write_all(&len.to_be_bytes()).map_err(|_| "write authsrv failed")?;
    conn.write_all(&wire).map_err(|_| "write authsrv failed")?;

    let mut rlen_b = [0u8; 2];
    let mut got = 0usize;
    while got < 2 {
        let n = conn.read(&mut rlen_b[got..]).map_err(|_| "read authsrv failed")?;
        if n == 0 {
            return Err("authsrv eof");
        }
        got += n;
    }
    let rlen = usize::from(u16::from_be_bytes(rlen_b));
    let mut rbuf = vec![0u8; rlen];
    let mut roff = 0usize;
    while roff < rlen {
        let n = conn.read(&mut rbuf[roff..]).map_err(|_| "read authsrv body failed")?;
        if n == 0 {
            return Err("authsrv eof body");
        }
        roff += n;
    }
    TicketReply::decode(&rbuf)
}

fn mk_stat(qid: u64, name: &str, mode: u32) -> Stat {
    let ty = if mode & DMDIR != 0 { QTDIR } else { QTFILE };
    Stat {
        qid: Qid { path: qid, vers: 0, ty },
        mode,
        atime: 0,
        mtime: 0,
        length: 0,
        name: name.to_string(),
        uid: String::from("eve"),
        gid: String::from("eve"),
        muid: String::from("eve"),
    }
}

impl Fs for FactotumFs {
    type File = FFile;

    fn attach(&mut self, _uname: &str, _aname: &str) -> SrvResult<Self::File> {
        Ok(FFile {
            qid: QROOT,
            sid: Cell::new(0),
        })
    }

    fn qid(&self, f: &Self::File) -> Qid {
        Qid {
            path: f.qid,
            vers: 0,
            ty: if f.qid == QROOT { QTDIR } else { QTFILE },
        }
    }

    fn walk(&mut self, dir: &Self::File, name: &str, _uname: &str) -> SrvResult<Self::File> {
        if name == ".." {
            return Ok(FFile {
                qid: QROOT,
                sid: Cell::new(0),
            });
        }
        if dir.qid != QROOT {
            return Err("not a directory".into());
        }
        let q = match name {
            "ctl" => QCTL,
            "rpc" => QRPC,
            "proto" => QPROTO,
            "log" => QLOG,
            "confirm" => QCONFIRM,
            "needkey" => QNEEDKEY,
            _ => return Err("file does not exist".into()),
        };
        Ok(FFile {
            qid: q,
            sid: Cell::new(0),
        })
    }

    fn open(&mut self, f: &Self::File, _mode: u8, _uname: &str) -> SrvResult<()> {
        if f.qid == QRPC {
            let sid = self.next_sid;
            self.next_sid += 1;
            f.sid.set(sid);
            self.sessions.insert(
                sid,
                RpcSession {
                    state: RpcState::Idle,
                    last_reply: Vec::new(),
                },
            );
        }
        Ok(())
    }

    fn read(&mut self, f: &Self::File, offset: u64, buf: &mut [u8]) -> SrvResult<usize> {
        let data: Vec<u8> = match f.qid {
            QCTL => {
                let mut s = String::new();
                for k in &self.keys {
                    let _ = writeln!(s, "key proto={} dom={} user={} !password?", k.proto, k.dom, k.user);
                }
                s.into_bytes()
            }
            QPROTO => b"p9r1 p9any\n".to_vec(),
            QLOG => {
                let mut s = String::new();
                for l in &self.logs {
                    s.push_str(l);
                    s.push('\n');
                }
                s.into_bytes()
            }
            QRPC => {
                let Some(sess) = self.sessions.get_mut(&f.sid.get()) else {
                    return Ok(0);
                };
                let n = sess.last_reply.len().min(buf.len());
                buf[..n].copy_from_slice(&sess.last_reply[..n]);
                sess.last_reply.clear();
                return Ok(n);
            }
            _ => Vec::new(),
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
        if dir.qid != QROOT {
            return None;
        }
        match index {
            0 => Some(mk_stat(QCTL, "ctl", 0o600)),
            1 => Some(mk_stat(QRPC, "rpc", 0o666)),
            2 => Some(mk_stat(QPROTO, "proto", 0o444)),
            3 => Some(mk_stat(QLOG, "log", 0o444)),
            4 => Some(mk_stat(QCONFIRM, "confirm", 0o600)),
            5 => Some(mk_stat(QNEEDKEY, "needkey", 0o600)),
            _ => None,
        }
    }

    fn write(&mut self, f: &Self::File, _offset: u64, data: &[u8], _uname: &str) -> SrvResult<usize> {
        match f.qid {
            QCTL => {
                let text = core::str::from_utf8(data).map_err(|_| "bad utf8")?;
                self.handle_ctl(text)?;
                Ok(data.len())
            }
            QRPC => {
                let sid = f.sid.get();
                let reply = self.handle_rpc(sid, data);
                if let Some(sess) = self.sessions.get_mut(&sid) {
                    sess.last_reply = reply;
                }
                Ok(data.len())
            }
            _ => Err("permission denied".into()),
        }
    }

    fn stat(&mut self, f: &Self::File) -> SrvResult<Stat> {
        match f.qid {
            QROOT => Ok(mk_stat(QROOT, "/", DMDIR | 0o555)),
            QCTL => Ok(mk_stat(QCTL, "ctl", 0o600)),
            QRPC => Ok(mk_stat(QRPC, "rpc", 0o666)),
            QPROTO => Ok(mk_stat(QPROTO, "proto", 0o444)),
            QLOG => Ok(mk_stat(QLOG, "log", 0o444)),
            QCONFIRM => Ok(mk_stat(QCONFIRM, "confirm", 0o600)),
            QNEEDKEY => Ok(mk_stat(QNEEDKEY, "needkey", 0o600)),
            _ => Err("not found".into()),
        }
    }

    fn clunk(&mut self, f: &Self::File, _mode: Option<u8>) {
        if f.qid == QRPC {
            self.sessions.remove(&f.sid.get());
        }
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
    let mut mtpt = String::from("/mnt/factotum");
    let mut authsrv = String::from("tcp!127.0.0.1!567");
    let mut srvname: Option<String> = None;
    let mut init_keys: Vec<String> = Vec::new();

    while let Some(opt) = opts.next() {
        match opt {
            'm' => {
                let v = opts
                    .arg()
                    .ok_or("usage: auth/factotum [-m mtpt] [-a authsrv] [-s srv] [-k keyline]")?;
                mtpt = String::from_utf8_lossy(v).into_owned();
            }
            'a' => {
                let v = opts
                    .arg()
                    .ok_or("usage: auth/factotum [-m mtpt] [-a authsrv] [-s srv] [-k keyline]")?;
                authsrv = String::from_utf8_lossy(v).into_owned();
            }
            's' => {
                let v = opts
                    .arg()
                    .ok_or("usage: auth/factotum [-m mtpt] [-a authsrv] [-s srv] [-k keyline]")?;
                srvname = Some(String::from_utf8_lossy(v).into_owned());
            }
            'k' => {
                let v = opts
                    .arg()
                    .ok_or("usage: auth/factotum [-m mtpt] [-a authsrv] [-s srv] [-k keyline]")?;
                init_keys.push(String::from_utf8_lossy(v).into_owned());
            }
            _ => return Err("usage: auth/factotum [-m mtpt] [-a authsrv] [-s srv] [-k keyline]"),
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
            let mut fs = FactotumFs::new(authsrv);
            for kl in init_keys {
                let _ = fs.add_key_line(&kl);
            }
            let mut srv = Srv::new(fs, 16384);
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
            res.map_err(|_| "mount /mnt/factotum failed")
        }
    }
}

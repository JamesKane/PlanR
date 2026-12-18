//! `#I` (`devip`): Plan R's dual-stack IPv4/IPv6 network device wrapping `lib/net`.
//!
//! Exposes Plan 9's `/net` hierarchy:
//! - `#I/ipifc/{clone,0..N/{ctl,status,local,data}}`
//! - `#I/iproute`, `#I/arp`, `#I/ndp`, `#I/ipselftab`
//! - `#I/{tcp,udp,icmp,icmpv6}/{clone,0..N/{ctl,data,listen,local,remote,status}}`

use alloc::format;
use alloc::string::String;
use alloc::sync::Arc;
use alloc::vec::Vec;

use abi::{DMDIR, OpenMode, QTDIR, QTFILE, Qid};
use net::addr::{IpAddr, IpCidr, Ipv4Addr, Ipv6Addr, MacAddr, SocketAddr};
use net::ip::Route;
use net::stack::NetStack;
use net::tcp::TcpState;

use crate::port::chan::{self, Chan, Walkqid};
use crate::port::dev::{self, Dev, Entry};
use crate::port::error::{EBADARG, EBADCTL, EBADSPEC, EHUNGUP, EINTR, ENONEXIST, EPERM, Result};
use crate::port::lock::SpinLock;
use crate::port::proc::{self, Rendez, Spawn, Woke};
use crate::port::{clock, devether};

/// Plan 9 `Udphdr` binary size (16B raddr + 16B laddr + 16B ifcaddr + 2B rport + 2B lport).
const UDPHDR_LEN: usize = 52;

struct IpState {
    stack: NetStack,
    /// Maps `iface_id` -> `#l` unit name (e.g. `"ether0"`).
    ether_binds: Vec<(usize, String)>,
    tcp_refs: Vec<usize>,
    udp_refs: Vec<usize>,
    icmp_refs: Vec<usize>,
}

impl IpState {
    fn inc_ref(&mut self, proto: u64, idx: usize) {
        let refs = match proto {
            P_TCP => &mut self.tcp_refs,
            P_UDP => &mut self.udp_refs,
            P_ICMP | P_ICMPV6 => &mut self.icmp_refs,
            _ => return,
        };
        if refs.len() <= idx {
            refs.resize(idx + 1, 0);
        }
        refs[idx] += 1;
    }

    fn dec_ref(&mut self, proto: u64, idx: usize, now: u64) -> bool {
        let refs = match proto {
            P_TCP => &mut self.tcp_refs,
            P_UDP => &mut self.udp_refs,
            P_ICMP | P_ICMPV6 => &mut self.icmp_refs,
            _ => return false,
        };
        let Some(r) = refs.get_mut(idx) else {
            return false;
        };
        *r = r.saturating_sub(1);
        if *r > 0 {
            return false;
        }
        match proto {
            P_TCP => {
                self.stack.tcp_close(idx, now);
                if let Some(s) = self.stack.tcp.get_mut(idx) {
                    s.release_rx_buffers();
                    if s.tx_buf.is_empty() || matches!(s.state, TcpState::Closed | TcpState::TimeWait) {
                        s.release_buffers();
                    }
                    s.reusable = true;
                }
                true
            }
            P_UDP => {
                if let Some(s) = self.stack.udp.get_mut(idx) {
                    s.release();
                }
                false
            }
            P_ICMP | P_ICMPV6 => {
                if let Some(s) = self.stack.icmp.get_mut(idx) {
                    s.release();
                }
                false
            }
            _ => false,
        }
    }
}

static STATE: SpinLock<Option<IpState>> = SpinLock::new(None);
static IP_EVENT: Rendez = Rendez::new();
static RX_WAKE: core::sync::atomic::AtomicBool = core::sync::atomic::AtomicBool::new(false);

/// Wakes `ipkproc` immediately from a NIC interrupt handler (lock-free).
pub(crate) fn wake_rx() {
    RX_WAKE.store(true, core::sync::atomic::Ordering::Release);
    IP_EVENT.wakeup_all();
}

fn now_ms() -> u64 {
    clock::now_ns() / 1_000_000
}

fn ensure_init() {
    let mut g = STATE.lock();
    if g.is_none() {
        *g = Some(IpState {
            stack: {
                let mut st = NetStack::new();
                // Sequence numbers and ephemeral ports are keyed by this.
                let mut secret = [0u8; 16];
                crate::port::rng::fill_bytes(&mut secret);
                st.seed_secret(secret);
                st
            },
            ether_binds: Vec::new(),
            tcp_refs: Vec::new(),
            udp_refs: Vec::new(),
            icmp_refs: Vec::new(),
        });
    }
}

/// Initializes `#I` with its loopback interface (`127.0.0.1/8`, `::1/128`).
pub(crate) fn init() {
    ensure_init();
}

/// Starts the background `ipkproc` kernel thread that pumps `#l` RX/TX frames
/// and drives IP/TCP timers.
pub(crate) fn start_kproc() {
    ensure_init();
    let _ = proc::spawn(Spawn::kproc("ipkproc"), || {
        loop {
            pump_once();
            let s = proc::sleepable().expect("ipkproc sleepable");
            let wake_at = clock::now_ns().saturating_add(5_000_000);
            let _ = IP_EVENT.tsleep(
                &s,
                || RX_WAKE.swap(false, core::sync::atomic::Ordering::AcqRel),
                wake_at,
                false,
            );
        }
    });
}

/// Performs one full RX poll -> timer tick -> TX flush cycle across all bound `#l` NICs.
pub(crate) fn pump_once() {
    let now = now_ms();
    // Snapshot bound ether unit names so we don't hold STATE while polling drivers.
    let binds: Vec<(usize, String)> = {
        let g = STATE.lock();
        let Some(st) = g.as_ref() else { return };
        st.ether_binds.clone()
    };

    let mut rx_frames: Vec<(usize, Vec<u8>)> = Vec::new();
    for (iface_id, unit_name) in &binds {
        if let Some(gate) = devether::get_unit(unit_name)
            && let Ok(unit) = gate.enter()
        {
            while let Some(frame) = unit.poll_rx_raw() {
                rx_frames.push((*iface_id, frame));
            }
        }
    }

    let (tx_frames, had_rx) = {
        let mut g = STATE.lock();
        let Some(st) = g.as_mut() else { return };
        let had = !rx_frames.is_empty();
        for (iface_id, frame) in rx_frames {
            st.stack.ingest_frame(iface_id, &frame, now);
        }
        st.stack.tick(now);
        (st.stack.take_tx_frames(), had)
    };

    for (iface_id, frame) in tx_frames {
        if let Some((_, unit_name)) = binds.iter().find(|(id, _)| *id == iface_id)
            && let Some(gate) = devether::get_unit(unit_name)
            && let Ok(unit) = gate.enter()
        {
            let _ = unit.transmit(&frame);
        }
    }

    if had_rx {
        IP_EVENT.wakeup_all();
    }
}

/// Flushes any newly queued TX frames immediately and wakes local waiters.
fn flush_tx_now() {
    let (tx_frames, binds) = {
        let mut g = STATE.lock();
        let Some(st) = g.as_mut() else { return };
        (st.stack.take_tx_frames(), st.ether_binds.clone())
    };
    for (iface_id, frame) in tx_frames {
        if let Some((_, unit_name)) = binds.iter().find(|(id, _)| *id == iface_id)
            && let Some(gate) = devether::get_unit(unit_name)
            && let Ok(unit) = gate.enter()
        {
            let _ = unit.transmit(&frame);
        }
    }
    IP_EVENT.wakeup_all();
}

fn wait_event_ms(timeout_ms: u64) -> Result<()> {
    if let Some(s) = proc::sleepable() {
        let deadline = clock::now_ns().saturating_add(timeout_ms.saturating_mul(1_000_000));
        match IP_EVENT.tsleep(&s, || false, deadline, true) {
            Woke::Interrupted => return Err(EINTR.into()),
            _ => return Ok(()),
        }
    }
    proc::yield_now();
    Ok(())
}

// Qid path layout:
//   proto = (path >> 24) & 0xf
//   conv  = (path >> 8) & 0xffff (0 = proto dir / root, 1+ = conv idx + 1)
//   file  = path & 0xff
const P_ROOT: u64 = 0;
const P_IPIFC: u64 = 1;
const P_TCP: u64 = 2;
const P_UDP: u64 = 3;
const P_ICMP: u64 = 4;
const P_ICMPV6: u64 = 5;

const F_DIR: u64 = 0;
const F_IPROUTE: u64 = 1;
const F_ARP: u64 = 2;
const F_NDP: u64 = 3;
const F_SELFTAB: u64 = 4;
const F_CLONE: u64 = 5;
const F_CTL: u64 = 6;
const F_DATA: u64 = 7;
const F_LISTEN: u64 = 8;
const F_LOCAL: u64 = 9;
const F_REMOTE: u64 = 10;
const F_STATUS: u64 = 11;

fn mk_qid(proto: u64, conv1: usize, file: u64) -> Qid {
    let path = (proto << 24) | ((conv1 as u64) << 8) | file;
    let is_dir = file == F_DIR;
    Qid {
        path,
        vers: 0,
        ty: if is_dir { QTDIR } else { QTFILE },
    }
}

fn decode_qid(path: u64) -> (u64, usize, u64) {
    let proto = (path >> 24) & 0xf;
    let conv1 = usize::try_from((path >> 8) & 0xffff).unwrap_or(0);
    let file = path & 0xff;
    (proto, conv1, file)
}

fn list_dir(c: &Chan) -> Result<Vec<Entry>> {
    ensure_init();
    let (proto, conv1, file) = decode_qid(c.qid.path);
    if file != F_DIR {
        return Err(ENONEXIST.into());
    }
    if proto == P_ROOT {
        return Ok(alloc::vec![
            Entry::new("arp", mk_qid(P_ROOT, 0, F_ARP), 0, 0o444),
            Entry::new("icmp", mk_qid(P_ICMP, 0, F_DIR), 0, DMDIR | 0o555),
            Entry::new("icmpv6", mk_qid(P_ICMPV6, 0, F_DIR), 0, DMDIR | 0o555),
            Entry::new("ipifc", mk_qid(P_IPIFC, 0, F_DIR), 0, DMDIR | 0o555),
            Entry::new("iproute", mk_qid(P_ROOT, 0, F_IPROUTE), 0, 0o666),
            Entry::new("ipselftab", mk_qid(P_ROOT, 0, F_SELFTAB), 0, 0o444),
            Entry::new("ndp", mk_qid(P_ROOT, 0, F_NDP), 0, 0o444),
            Entry::new("tcp", mk_qid(P_TCP, 0, F_DIR), 0, DMDIR | 0o555),
            Entry::new("udp", mk_qid(P_UDP, 0, F_DIR), 0, DMDIR | 0o555),
        ]);
    }
    if conv1 == 0 {
        let g = STATE.lock();
        let st = g.as_ref().ok_or(ENONEXIST)?;
        let count = match proto {
            P_IPIFC => st.stack.ifaces.len(),
            P_TCP => st.stack.tcp.len(),
            P_UDP => st.stack.udp.len(),
            P_ICMP | P_ICMPV6 => st.stack.icmp.len(),
            _ => 0,
        };
        let mut out = Vec::with_capacity(count + 1);
        out.push(Entry::new("clone", mk_qid(proto, 0, F_CLONE), 0, 0o666));
        for i in 0..count {
            if proto == P_ICMP && st.stack.icmp[i].is_v6 {
                continue;
            }
            if proto == P_ICMPV6 && !st.stack.icmp[i].is_v6 {
                continue;
            }
            out.push(Entry::new(
                &format!("{i}"),
                mk_qid(proto, i + 1, F_DIR),
                0,
                DMDIR | 0o555,
            ));
        }
        return Ok(out);
    }
    match proto {
        P_IPIFC => Ok(alloc::vec![
            Entry::new("ctl", mk_qid(proto, conv1, F_CTL), 0, 0o666),
            Entry::new("data", mk_qid(proto, conv1, F_DATA), 0, 0o666),
            Entry::new("local", mk_qid(proto, conv1, F_LOCAL), 0, 0o444),
            Entry::new("status", mk_qid(proto, conv1, F_STATUS), 0, 0o444),
        ]),
        P_TCP | P_UDP | P_ICMP | P_ICMPV6 => Ok(alloc::vec![
            Entry::new("ctl", mk_qid(proto, conv1, F_CTL), 0, 0o666),
            Entry::new("data", mk_qid(proto, conv1, F_DATA), 0, 0o666),
            Entry::new("listen", mk_qid(proto, conv1, F_LISTEN), 0, 0o666),
            Entry::new("local", mk_qid(proto, conv1, F_LOCAL), 0, 0o444),
            Entry::new("remote", mk_qid(proto, conv1, F_REMOTE), 0, 0o444),
            Entry::new("status", mk_qid(proto, conv1, F_STATUS), 0, 0o444),
        ]),
        _ => Err(ENONEXIST.into()),
    }
}

fn ip_to_v6_mapped(ip: IpAddr) -> [u8; 16] {
    match ip {
        IpAddr::V6(v6) => v6.0,
        IpAddr::V4(v4) => [
            0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0xff, 0xff, v4.0[0], v4.0[1], v4.0[2], v4.0[3],
        ],
    }
}

fn v6_mapped_to_ip(bytes: &[u8]) -> IpAddr {
    let b: [u8; 16] = bytes[..16].try_into().expect("16");
    if b[0..10] == [0; 10] && b[10] == 0xff && b[11] == 0xff {
        IpAddr::V4(Ipv4Addr([b[12], b[13], b[14], b[15]]))
    } else {
        IpAddr::V6(Ipv6Addr(b))
    }
}

fn parse_mask_or_prefix(ip: IpAddr, s: &str) -> Result<u8> {
    if let Some(p) = s.strip_prefix('/') {
        return p.parse::<u8>().map_err(|_| EBADCTL.into());
    }
    if let Ok(p) = s.parse::<u8>() {
        return Ok(p);
    }
    if ip.is_v4()
        && let Ok(mask) = s.parse::<Ipv4Addr>()
        && let Some(p) = mask.mask_to_prefix()
    {
        return Ok(p);
    }
    Err(EBADCTL.into())
}

fn parse_addr_port(s: &str) -> Result<(Option<IpAddr>, u16)> {
    if let Some((host, port_s)) = s.rsplit_once('!') {
        let port = if port_s == "*" || port_s == "0" {
            0
        } else {
            port_s.parse::<u16>().map_err(|_| EBADCTL)?
        };
        let ip = if host == "*" || host.is_empty() {
            None
        } else {
            Some(host.parse::<IpAddr>().map_err(|()| EBADCTL)?)
        };
        Ok((ip, port))
    } else if s == "*" {
        Ok((None, 0))
    } else if let Ok(port) = s.parse::<u16>() {
        Ok((None, port))
    } else {
        Err(EBADCTL.into())
    }
}

fn ctl_ipifc(iface_id: usize, text: &str) -> Result<()> {
    let words: Vec<&str> = text.split_ascii_whitespace().collect();
    match words.as_slice() {
        ["bind", "ether", path] => {
            let unit_name = path.rsplit('/').next().unwrap_or(path);
            let gate = devether::get_unit(unit_name).ok_or(ENONEXIST)?;
            let mac = MacAddr(gate.enter().map_err(|_| EHUNGUP)?.mac);
            let mut g = STATE.lock();
            let st = g.as_mut().ok_or(ENONEXIST)?;
            let ifc = st.stack.ifaces.get_mut(iface_id).ok_or(ENONEXIST)?;
            ifc.name = String::from("ether");
            ifc.device = String::from(*path);
            ifc.mac = mac;
            ifc.mtu = 1500;
            ifc.is_loopback = false;
            let ll = IpCidr::v6(mac.eui64_link_local(), 64);
            st.stack.add_addr(iface_id, ll);
            st.ether_binds.retain(|(id, _)| *id != iface_id);
            st.ether_binds.push((iface_id, String::from(unit_name)));
            Ok(())
        }
        ["bind", "loopback", _] => {
            let mut g = STATE.lock();
            let st = g.as_mut().ok_or(ENONEXIST)?;
            let ifc = st.stack.ifaces.get_mut(iface_id).ok_or(ENONEXIST)?;
            ifc.name = String::from("loopback");
            ifc.is_loopback = true;
            Ok(())
        }
        ["add", ip_s, rest @ ..] => {
            let (ip, prefix) = if let Some((a, p)) = ip_s.split_once('/') {
                let ip = a.parse::<IpAddr>().map_err(|()| EBADCTL)?;
                let pfx = p.parse::<u8>().map_err(|_| EBADCTL)?;
                (ip, pfx)
            } else {
                let ip = ip_s.parse::<IpAddr>().map_err(|()| EBADCTL)?;
                let default_pfx = if ip.is_v4() { 24 } else { 64 };
                let pfx = if let Some(&m) = rest.first() {
                    parse_mask_or_prefix(ip, m)?
                } else {
                    default_pfx
                };
                (ip, pfx)
            };
            let mut g = STATE.lock();
            let st = g.as_mut().ok_or(ENONEXIST)?;
            st.stack.add_addr(iface_id, IpCidr { addr: ip, prefix });
            Ok(())
        }
        ["remove", ip_s, ..] => {
            let ip = ip_s
                .split_once('/')
                .map_or(*ip_s, |(a, _)| a)
                .parse::<IpAddr>()
                .map_err(|()| EBADCTL)?;
            let mut g = STATE.lock();
            let st = g.as_mut().ok_or(ENONEXIST)?;
            st.stack.remove_addr(iface_id, ip);
            Ok(())
        }
        ["ra6", ..] => {
            {
                let mut g = STATE.lock();
                let st = g.as_mut().ok_or(ENONEXIST)?;
                st.stack.send_router_solicit(iface_id);
            }
            flush_tx_now();
            Ok(())
        }
        ["unbind"] => {
            let mut g = STATE.lock();
            let st = g.as_mut().ok_or(ENONEXIST)?;
            st.ether_binds.retain(|(id, _)| *id != iface_id);
            st.stack.routes.remove_iface(iface_id);
            if let Some(ifc) = st.stack.ifaces.get_mut(iface_id) {
                ifc.addrs.clear();
            }
            Ok(())
        }
        _ => Err(EBADCTL.into()),
    }
}

fn ctl_iproute(text: &str) -> Result<()> {
    for line in text.lines() {
        let words: Vec<&str> = line.split_ascii_whitespace().collect();
        if words.is_empty() {
            continue;
        }
        match words.as_slice() {
            ["add", dest_s, mask_s, gw_s, rest @ ..] => {
                let dest = dest_s.parse::<IpAddr>().map_err(|()| EBADCTL)?;
                let prefix = parse_mask_or_prefix(dest, mask_s)?;
                let gw = gw_s.parse::<IpAddr>().map_err(|()| EBADCTL)?;
                let mut g = STATE.lock();
                let st = g.as_mut().ok_or(ENONEXIST)?;
                let iface_id = if let Some(ifc_s) = rest.first() {
                    ifc_s.parse::<usize>().map_err(|_| EBADCTL)?
                } else {
                    st.stack
                        .routes
                        .lookup(gw)
                        .map(|r| r.iface_id)
                        .or_else(|| st.stack.ifaces.iter().find(|i| !i.is_loopback).map(|i| i.id))
                        .unwrap_or(0)
                };
                st.stack.routes.add(Route {
                    dest: IpCidr { addr: dest, prefix },
                    gateway: if gw.is_unspecified() { None } else { Some(gw) },
                    iface_id,
                });
            }
            ["delete", dest_s, mask_s, ..] => {
                let dest = dest_s.parse::<IpAddr>().map_err(|()| EBADCTL)?;
                let prefix = parse_mask_or_prefix(dest, mask_s)?;
                let mut g = STATE.lock();
                let st = g.as_mut().ok_or(ENONEXIST)?;
                st.stack.routes.remove(IpCidr { addr: dest, prefix });
            }
            _ => return Err(EBADCTL.into()),
        }
    }
    Ok(())
}

#[allow(clippy::too_many_lines)]
fn ctl_proto(proto: u64, idx: usize, text: &str) -> Result<()> {
    let words: Vec<&str> = text.split_ascii_whitespace().collect();
    match (proto, words.as_slice()) {
        (P_TCP, ["connect", addr_s, rest @ ..]) => {
            let (Some(ip), port) = parse_addr_port(addr_s)? else {
                return Err(EBADCTL.into());
            };
            let local_port = rest.first().and_then(|s| s.parse::<u16>().ok()).unwrap_or(0);
            {
                let mut g = STATE.lock();
                let st = g.as_mut().ok_or(ENONEXIST)?;
                if local_port != 0
                    && let Some(s) = st.stack.tcp.get_mut(idx)
                {
                    s.local_port = local_port;
                }
                st.stack
                    .tcp_connect(idx, SocketAddr::new(ip, port), now_ms())
                    .map_err(crate::port::error::Error::from)?;
            }
            flush_tx_now();
            // Block until Established or Closed / timeout (5s).
            let deadline = clock::now_ns().saturating_add(5_000_000_000);
            loop {
                pump_once();
                let state = {
                    let g = STATE.lock();
                    g.as_ref().and_then(|st| st.stack.tcp.get(idx)).map(|s| s.state)
                };
                match state {
                    Some(TcpState::Established | TcpState::CloseWait) => return Ok(()),
                    Some(TcpState::Closed) | None => return Err("connection refused".into()),
                    _ => {}
                }
                if clock::now_ns() >= deadline {
                    return Err("connection timed out".into());
                }
                wait_event_ms(10)?;
            }
        }
        (P_TCP, ["announce", addr_s]) => {
            let (ip, port) = parse_addr_port(addr_s)?;
            let mut g = STATE.lock();
            let st = g.as_mut().ok_or(ENONEXIST)?;
            st.stack
                .tcp_listen(idx, ip, port)
                .map_err(crate::port::error::Error::from)
        }
        (P_TCP, ["bind", port_s]) => {
            let port = port_s.parse::<u16>().map_err(|_| EBADCTL)?;
            let mut g = STATE.lock();
            let st = g.as_mut().ok_or(ENONEXIST)?;
            let s = st.stack.tcp.get_mut(idx).ok_or(ENONEXIST)?;
            s.local_port = port;
            Ok(())
        }
        (P_TCP, ["hangup" | "close"]) => {
            {
                let mut g = STATE.lock();
                if let Some(st) = g.as_mut() {
                    st.stack.tcp_close(idx, now_ms());
                }
            }
            flush_tx_now();
            Ok(())
        }
        (P_TCP, ["keepalive" | "nodelay", ..]) => Ok(()),
        (P_UDP, ["connect", addr_s, rest @ ..]) => {
            let (ip, port) = parse_addr_port(addr_s)?;
            let local_port = rest.first().and_then(|s| s.parse::<u16>().ok());
            let mut g = STATE.lock();
            let st = g.as_mut().ok_or(ENONEXIST)?;
            let s = st.stack.udp.get_mut(idx).ok_or(ENONEXIST)?;
            if let Some(ip) = ip {
                s.remote = Some(SocketAddr::new(ip, port));
            }
            if let Some(lp) = local_port {
                s.local_port = lp;
            }
            Ok(())
        }
        (P_UDP, ["announce", addr_s]) => {
            let (ip, port) = parse_addr_port(addr_s)?;
            let mut g = STATE.lock();
            let st = g.as_mut().ok_or(ENONEXIST)?;
            let p = if port == 0 {
                st.stack.alloc_ephemeral_port()
            } else {
                port
            };
            let s = st.stack.udp.get_mut(idx).ok_or(ENONEXIST)?;
            s.local_ip = ip;
            s.local_port = p;
            Ok(())
        }
        (P_UDP, ["bind", port_s]) => {
            let port = port_s.parse::<u16>().map_err(|_| EBADCTL)?;
            let mut g = STATE.lock();
            let st = g.as_mut().ok_or(ENONEXIST)?;
            let s = st.stack.udp.get_mut(idx).ok_or(ENONEXIST)?;
            s.local_port = port;
            Ok(())
        }
        (P_UDP, ["headers"]) => {
            let mut g = STATE.lock();
            let st = g.as_mut().ok_or(ENONEXIST)?;
            let s = st.stack.udp.get_mut(idx).ok_or(ENONEXIST)?;
            s.headers = true;
            Ok(())
        }
        (P_UDP, ["hangup" | "close"]) => {
            let mut g = STATE.lock();
            if let Some(st) = g.as_mut()
                && let Some(s) = st.stack.udp.get_mut(idx)
            {
                s.local_port = 0;
                s.remote = None;
                s.rx.clear();
            }
            Ok(())
        }
        (P_ICMP | P_ICMPV6, ["connect", addr_s, ..]) => {
            let ip_s = addr_s.split('!').next().unwrap_or(addr_s);
            let ip = ip_s.parse::<IpAddr>().map_err(|()| EBADCTL)?;
            let mut g = STATE.lock();
            let st = g.as_mut().ok_or(ENONEXIST)?;
            let id = st.stack.alloc_ephemeral_port();
            let s = st.stack.icmp.get_mut(idx).ok_or(ENONEXIST)?;
            s.remote = Some(ip);
            if s.local_port == 0 {
                s.local_port = id;
            }
            Ok(())
        }
        _ => Err(EBADCTL.into()),
    }
}

fn read_data(proto: u64, idx: usize, buf: &mut [u8]) -> Result<usize> {
    match proto {
        P_TCP => loop {
            pump_once();
            let res = {
                let mut g = STATE.lock();
                let st = g.as_mut().ok_or(ENONEXIST)?;
                let sock = st.stack.tcp.get(idx).ok_or(ENONEXIST)?;
                if !sock.rx_buf.is_empty() {
                    let n = st.stack.tcp_recv(idx, buf).map_err(crate::port::error::Error::from)?;
                    Some(n)
                } else if sock.rx_eof || sock.state == TcpState::Closed {
                    Some(0)
                } else {
                    None
                }
            };
            if let Some(n) = res {
                return Ok(n);
            }
            wait_event_ms(10)?;
        },
        P_UDP => loop {
            pump_once();
            let got = {
                let mut g = STATE.lock();
                let st = g.as_mut().ok_or(ENONEXIST)?;
                let sock = st.stack.udp.get_mut(idx).ok_or(ENONEXIST)?;
                sock.rx.pop_front().map(|dg| (dg, sock.headers))
            };
            if let Some((dg, headers)) = got {
                if headers {
                    let total = UDPHDR_LEN + dg.data.len();
                    if buf.len() < UDPHDR_LEN {
                        return Err(EBADARG.into());
                    }
                    buf[0..16].copy_from_slice(&ip_to_v6_mapped(dg.src.ip));
                    buf[16..32].copy_from_slice(&ip_to_v6_mapped(dg.dst.ip));
                    buf[32..48].copy_from_slice(&ip_to_v6_mapped(dg.dst.ip));
                    buf[48..50].copy_from_slice(&dg.src.port.to_be_bytes());
                    buf[50..52].copy_from_slice(&dg.dst.port.to_be_bytes());
                    let body_n = dg.data.len().min(buf.len() - UDPHDR_LEN);
                    buf[UDPHDR_LEN..UDPHDR_LEN + body_n].copy_from_slice(&dg.data[..body_n]);
                    return Ok(total.min(buf.len()));
                }
                let n = dg.data.len().min(buf.len());
                buf[..n].copy_from_slice(&dg.data[..n]);
                return Ok(n);
            }
            wait_event_ms(10)?;
        },
        P_ICMP | P_ICMPV6 => loop {
            pump_once();
            let got = {
                let mut g = STATE.lock();
                let st = g.as_mut().ok_or(ENONEXIST)?;
                let sock = st.stack.icmp.get_mut(idx).ok_or(ENONEXIST)?;
                sock.rx.pop_front()
            };
            if let Some((_, pkt)) = got {
                let n = pkt.len().min(buf.len());
                buf[..n].copy_from_slice(&pkt[..n]);
                return Ok(n);
            }
            wait_event_ms(10)?;
        },
        _ => Err(EPERM.into()),
    }
}

fn write_data(proto: u64, idx: usize, buf: &[u8]) -> Result<usize> {
    let now = now_ms();
    match proto {
        P_TCP => {
            let n = {
                let mut g = STATE.lock();
                let st = g.as_mut().ok_or(ENONEXIST)?;
                st.stack
                    .tcp_send(idx, buf, now)
                    .map_err(crate::port::error::Error::from)?
            };
            flush_tx_now();
            Ok(n)
        }
        P_UDP => {
            let (dst, payload) = {
                let g = STATE.lock();
                let st = g.as_ref().ok_or(ENONEXIST)?;
                let sock = st.stack.udp.get(idx).ok_or(ENONEXIST)?;
                if sock.headers {
                    if buf.len() < UDPHDR_LEN {
                        return Err(EBADARG.into());
                    }
                    let rip = v6_mapped_to_ip(&buf[0..16]);
                    let rport = u16::from_be_bytes([buf[48], buf[49]]);
                    (Some(SocketAddr::new(rip, rport)), &buf[UDPHDR_LEN..])
                } else {
                    (None, buf)
                }
            };
            {
                let mut g = STATE.lock();
                let st = g.as_mut().ok_or(ENONEXIST)?;
                st.stack
                    .udp_send(idx, dst, payload, now)
                    .map_err(crate::port::error::Error::from)?;
            }
            flush_tx_now();
            Ok(buf.len())
        }
        P_ICMP | P_ICMPV6 => {
            let seq = if buf.len() >= 8 {
                u16::from_be_bytes([buf[6], buf[7]])
            } else {
                1
            };
            let payload = if buf.len() >= 8 { &buf[8..] } else { buf };
            {
                let mut g = STATE.lock();
                let st = g.as_mut().ok_or(ENONEXIST)?;
                let dst = st.stack.icmp.get(idx).and_then(|s| s.remote).ok_or(EBADARG)?;
                st.stack
                    .icmp_send_echo(idx, dst, seq, payload, now)
                    .map_err(crate::port::error::Error::from)?;
            }
            flush_tx_now();
            Ok(buf.len())
        }
        _ => Err(EPERM.into()),
    }
}

fn format_info_file(proto: u64, conv1: usize, file: u64) -> Result<String> {
    let g = STATE.lock();
    let st = g.as_ref().ok_or(ENONEXIST)?;
    match (proto, file) {
        (P_ROOT, F_IPROUTE) => {
            let mut out = String::new();
            for r in st.stack.routes.routes() {
                let gw = r.gateway.map_or_else(|| String::from("0.0.0.0"), |ip| format!("{ip}"));
                let _ = core::fmt::Write::write_fmt(
                    &mut out,
                    format_args!("{}/{} {} {}\n", r.dest.addr, r.dest.prefix, gw, r.iface_id),
                );
            }
            Ok(out)
        }
        (P_ROOT, F_ARP) => {
            let mut out = String::new();
            for (ip, mac) in st.stack.arp.snapshot() {
                let _ = core::fmt::Write::write_fmt(&mut out, format_args!("{ip} {mac}\n"));
            }
            Ok(out)
        }
        (P_ROOT, F_NDP) => {
            let mut out = String::new();
            for (ip, mac) in st.stack.ndp.snapshot() {
                let _ = core::fmt::Write::write_fmt(&mut out, format_args!("{ip} {mac}\n"));
            }
            Ok(out)
        }
        (P_ROOT, F_SELFTAB) => {
            let mut out = String::new();
            for ifc in &st.stack.ifaces {
                for a in &ifc.addrs {
                    let _ = core::fmt::Write::write_fmt(&mut out, format_args!("{a} {}\n", ifc.id));
                }
            }
            Ok(out)
        }
        (_, F_CTL) => Ok(format!("{}\n", conv1.saturating_sub(1))),
        (P_IPIFC, F_STATUS | F_LOCAL) => {
            let ifc = st.stack.ifaces.get(conv1.saturating_sub(1)).ok_or(ENONEXIST)?;
            let mut out = format!("device {} maxtu {} mac {}\n", ifc.device, ifc.mtu, ifc.mac);
            for a in &ifc.addrs {
                let _ = core::fmt::Write::write_fmt(&mut out, format_args!("\t{a}\n"));
            }
            Ok(out)
        }
        (P_TCP, F_LOCAL) => {
            let s = st.stack.tcp.get(conv1.saturating_sub(1)).ok_or(ENONEXIST)?;
            let ip = s.local_ip.unwrap_or(IpAddr::V4(Ipv4Addr::UNSPECIFIED));
            Ok(format!("{ip}!{}\n", s.local_port))
        }
        (P_TCP, F_REMOTE) => {
            let s = st.stack.tcp.get(conv1.saturating_sub(1)).ok_or(ENONEXIST)?;
            match s.remote {
                Some(r) => Ok(format!("{r}\n")),
                None => Ok(String::from("0.0.0.0!0\n")),
            }
        }
        (P_TCP, F_STATUS) => {
            let s = st.stack.tcp.get(conv1.saturating_sub(1)).ok_or(ENONEXIST)?;
            Ok(format!("{} cwnd {} rto {}\n", s.state.as_str(), s.cubic.cwnd, s.rto_ms))
        }
        (P_UDP, F_LOCAL) => {
            let s = st.stack.udp.get(conv1.saturating_sub(1)).ok_or(ENONEXIST)?;
            let ip = s.local_ip.unwrap_or(IpAddr::V4(Ipv4Addr::UNSPECIFIED));
            Ok(format!("{ip}!{}\n", s.local_port))
        }
        (P_UDP, F_REMOTE) => {
            let s = st.stack.udp.get(conv1.saturating_sub(1)).ok_or(ENONEXIST)?;
            match s.remote {
                Some(r) => Ok(format!("{r}\n")),
                None => Ok(String::from("0.0.0.0!0\n")),
            }
        }
        (P_UDP, F_STATUS) => {
            let s = st.stack.udp.get(conv1.saturating_sub(1)).ok_or(ENONEXIST)?;
            let state = if s.remote.is_some() {
                "Established"
            } else if s.local_port != 0 {
                "Announced"
            } else {
                "Closed"
            };
            Ok(format!("{state}\n"))
        }
        (P_ICMP | P_ICMPV6, F_LOCAL) => {
            let s = st.stack.icmp.get(conv1.saturating_sub(1)).ok_or(ENONEXIST)?;
            Ok(format!("0.0.0.0!{}\n", s.local_port))
        }
        (P_ICMP | P_ICMPV6, F_REMOTE) => {
            let s = st.stack.icmp.get(conv1.saturating_sub(1)).ok_or(ENONEXIST)?;
            match s.remote {
                Some(r) => Ok(format!("{r}!0\n")),
                None => Ok(String::from("0.0.0.0!0\n")),
            }
        }
        (P_ICMP | P_ICMPV6, F_STATUS) => Ok(String::from("Open\n")),
        _ => Err(ENONEXIST.into()),
    }
}

pub(crate) struct Ip;

pub(crate) static IP: Ip = Ip;

impl Dev for Ip {
    fn dc(&self) -> char {
        'I'
    }

    fn name(&self) -> &'static str {
        "ip"
    }

    fn attach(&self, spec: &str) -> Result<Chan> {
        if !spec.is_empty() && spec != "0" {
            return Err(EBADSPEC.into());
        }
        ensure_init();
        Ok(Chan::new(&IP, 0, mk_qid(P_ROOT, 0, F_DIR), String::from("#I")))
    }

    fn walk(&self, c: &Chan, names: &[&str]) -> Result<Walkqid> {
        dev::devwalk(c, names, |cur, elem| {
            if elem == ".." {
                let (proto, conv1, file) = decode_qid(cur.qid.path);
                let parent = if file == F_DIR && conv1 > 0 {
                    mk_qid(proto, 0, F_DIR)
                } else {
                    mk_qid(P_ROOT, 0, F_DIR)
                };
                return Ok(Some(cur.child(parent, elem)));
            }
            let entries = list_dir(cur)?;
            Ok(entries
                .into_iter()
                .find(|e| e.name == elem)
                .map(|e| cur.child(e.qid, elem)))
        })
    }

    fn stat(&self, c: &Chan) -> Result<Vec<u8>> {
        let (_, _, file) = decode_qid(c.qid.path);
        let perm = match file {
            F_DIR => DMDIR | 0o555,
            F_CLONE | F_CTL | F_DATA | F_LISTEN | F_IPROUTE => 0o666,
            _ => 0o444,
        };
        Ok(Entry::new(chan::last_elem(c.name()), c.qid, 0, perm).encode_chan(c))
    }

    fn open(&self, mut c: Chan, mode: OpenMode) -> Result<Arc<Chan>> {
        ensure_init();
        let (proto, conv1, file) = decode_qid(c.qid.path);
        let perm = match file {
            F_DIR => DMDIR | 0o555,
            F_CLONE | F_CTL | F_DATA | F_LISTEN | F_IPROUTE => 0o666,
            _ => 0o444,
        };
        if file == F_CLONE {
            let mut g = STATE.lock();
            let st = g.as_mut().ok_or(ENONEXIST)?;
            let idx = match proto {
                P_IPIFC => st.stack.add_interface("unbound", "", MacAddr::ZERO, 1500, false),
                P_TCP => st.stack.open_tcp(),
                P_UDP => st.stack.open_udp(),
                P_ICMP => st.stack.open_icmp(false),
                P_ICMPV6 => st.stack.open_icmp(true),
                _ => return Err(ENONEXIST.into()),
            };
            st.inc_ref(proto, idx);
            c.qid = mk_qid(proto, idx + 1, F_CTL);
        } else if file == F_LISTEN && proto == P_TCP {
            let listener_idx = conv1.saturating_sub(1);
            let child_idx = loop {
                pump_once();
                let popped = {
                    let mut g = STATE.lock();
                    let st = g.as_mut().ok_or(ENONEXIST)?;
                    let state = st.stack.tcp.get(listener_idx).map(|s| s.state);
                    if state != Some(TcpState::Listen) {
                        return Err(EHUNGUP.into());
                    }
                    st.stack.tcp_accept(listener_idx)
                };
                if let Some(cid) = popped {
                    break cid;
                }
                wait_event_ms(10)?;
            };
            {
                let mut g = STATE.lock();
                if let Some(st) = g.as_mut() {
                    st.inc_ref(P_TCP, child_idx);
                }
            }
            c.qid = mk_qid(P_TCP, child_idx + 1, F_CTL);
        } else if matches!(file, F_CTL | F_DATA) && conv1 > 0 {
            let mut g = STATE.lock();
            if let Some(st) = g.as_mut() {
                st.inc_ref(proto, conv1 - 1);
            }
        }
        let tracked = matches!(file, F_CLONE | F_LISTEN | F_CTL | F_DATA);
        let tracked_conv1 = decode_qid(c.qid.path).1;
        let opened = dev::open_checked(c, mode, perm);
        if opened.is_err() && tracked && tracked_conv1 > 0 {
            let mut g = STATE.lock();
            if let Some(st) = g.as_mut() {
                let _ = st.dec_ref(proto, tracked_conv1 - 1, now_ms());
            }
        }
        opened
    }

    fn close(&self, c: &Chan) {
        let (proto, conv1, file) = decode_qid(c.qid.path);
        if !matches!(file, F_CTL | F_DATA) || conv1 == 0 {
            return;
        }
        let mut need_flush = false;
        {
            let mut g = STATE.lock();
            if let Some(st) = g.as_mut() {
                if proto == P_TCP && file == F_DATA {
                    st.stack.tcp_close(conv1 - 1, now_ms());
                    need_flush = true;
                }
                if st.dec_ref(proto, conv1 - 1, now_ms()) {
                    need_flush = true;
                }
            }
        }
        if need_flush {
            flush_tx_now();
        }
    }

    fn read(&self, c: &Chan, buf: &mut [u8], offset: u64) -> Result<usize> {
        let (proto, conv1, file) = decode_qid(c.qid.path);
        match file {
            F_DIR => {
                let entries = list_dir(c)?;
                dev::dirread_gen(c, buf, offset, &|_, i| entries.get(i).cloned())
            }
            F_DATA => read_data(proto, conv1.saturating_sub(1), buf),
            _ => {
                let txt = format_info_file(proto, conv1, file)?;
                Ok(dev::read_bytes(txt.as_bytes(), buf, offset))
            }
        }
    }

    fn write(&self, c: &Chan, buf: &[u8], _offset: u64) -> Result<usize> {
        let (proto, conv1, file) = decode_qid(c.qid.path);
        match (proto, file) {
            (P_ROOT, F_IPROUTE) => {
                let text = core::str::from_utf8(buf).map_err(|_| EBADCTL)?;
                ctl_iproute(text)?;
                Ok(buf.len())
            }
            (P_IPIFC, F_CTL) => {
                let text = core::str::from_utf8(buf).map_err(|_| EBADCTL)?;
                ctl_ipifc(conv1.saturating_sub(1), text)?;
                Ok(buf.len())
            }
            (_, F_CTL) => {
                let text = core::str::from_utf8(buf).map_err(|_| EBADCTL)?;
                ctl_proto(proto, conv1.saturating_sub(1), text)?;
                Ok(buf.len())
            }
            (_, F_DATA) => write_data(proto, conv1.saturating_sub(1), buf),
            _ => Err(EPERM.into()),
        }
    }
}

pub(crate) mod ktests {
    use net::addr::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};

    use super::{STATE, ensure_init, now_ms};
    use crate::port::ktest::TestResult;

    pub(crate) fn loopback_tcp_and_udp_dual_stack() -> TestResult {
        ensure_init();
        let now = now_ms();
        // Exercise dual-stack loopback TCP (127.0.0.1 and ::1) and UDP through NetStack inside #I.
        let mut g = STATE.lock();
        let st = g.as_mut().ok_or("devip not initialized")?;

        for (port, dst) in [
            (18080u16, IpAddr::V4(Ipv4Addr::LOOPBACK)),
            (18081u16, IpAddr::V6(Ipv6Addr::LOOPBACK)),
        ] {
            let lst = st.stack.open_tcp();
            st.stack.tcp_listen(lst, None, port).map_err(|_| "tcp_listen failed")?;
            let cli = st.stack.open_tcp();
            st.stack
                .tcp_connect(cli, SocketAddr::new(dst, port), now)
                .map_err(|_| "tcp_connect failed")?;
            let accepted = st.stack.tcp_accept(lst).ok_or("loopback tcp accept missing")?;
            st.stack
                .tcp_send(cli, b"planr-devip-loopback", now)
                .map_err(|_| "tcp_send failed")?;
            let mut buf = [0u8; 64];
            let n = st.stack.tcp_recv(accepted, &mut buf).map_err(|_| "tcp_recv failed")?;
            if &buf[..n] != b"planr-devip-loopback" {
                return Err("loopback TCP payload mismatch".into());
            }
            st.stack.tcp_close(cli, now);
            st.stack.tcp_close(accepted, now);
        }

        // Loopback UDPv4 + UDPv6 check.
        for (port, dst) in [
            (18090u16, IpAddr::V4(Ipv4Addr::LOOPBACK)),
            (18091u16, IpAddr::V6(Ipv6Addr::LOOPBACK)),
        ] {
            let rx = st.stack.open_udp();
            st.stack.udp[rx].local_port = port;
            let tx = st.stack.open_udp();
            st.stack
                .udp_send(tx, Some(SocketAddr::new(dst, port)), b"udp-ok", now)
                .map_err(|_| "udp_send failed")?;
            let dg = st.stack.udp[rx].rx.pop_front().ok_or("loopback udp missing")?;
            if dg.data != b"udp-ok" {
                return Err("loopback UDP payload mismatch".into());
            }
        }
        Ok(())
    }
}

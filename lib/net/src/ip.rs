//! IPv4 (RFC 791) and IPv6 (RFC 8200) packet codecs, IPv4 fragmentation /
//! reassembly, interface table, and longest-prefix-match routing table.

use alloc::collections::BTreeMap;
use alloc::string::String;
use alloc::vec;
use alloc::vec::Vec;

use crate::addr::{IpAddr, IpCidr, Ipv4Addr, Ipv6Addr, MacAddr};
use crate::checksum::internet_checksum;

pub const PROTO_ICMP: u8 = 1;
pub const PROTO_TCP: u8 = 6;
pub const PROTO_UDP: u8 = 17;
pub const PROTO_ICMPV6: u8 = 58;

const REASM_TIMEOUT_MS: u64 = 15_000;
const MAX_REASM_PKTS: usize = 16;

/// Parsed IPv4 header.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Ipv4Header {
    pub id: u16,
    pub flags_frag: u16,
    pub ttl: u8,
    pub proto: u8,
    pub src: Ipv4Addr,
    pub dst: Ipv4Addr,
}

impl Ipv4Header {
    pub const MIN_LEN: usize = 20;

    #[must_use]
    pub fn parse(pkt: &[u8]) -> Option<(Self, &[u8])> {
        if pkt.len() < Self::MIN_LEN {
            return None;
        }
        let ver = pkt[0] >> 4;
        let ihl = usize::from(pkt[0] & 0x0f) * 4;
        if ver != 4 || ihl < Self::MIN_LEN || pkt.len() < ihl {
            return None;
        }
        let total_len = usize::from(u16::from_be_bytes([pkt[2], pkt[3]]));
        if total_len < ihl || total_len > pkt.len() {
            return None;
        }
        if internet_checksum(&pkt[..ihl]) != 0 {
            return None;
        }
        let hdr = Self {
            id: u16::from_be_bytes([pkt[4], pkt[5]]),
            flags_frag: u16::from_be_bytes([pkt[6], pkt[7]]),
            ttl: pkt[8],
            proto: pkt[9],
            src: Ipv4Addr(pkt[12..16].try_into().ok()?),
            dst: Ipv4Addr(pkt[16..20].try_into().ok()?),
        };
        Some((hdr, &pkt[ihl..total_len]))
    }

    #[must_use]
    pub const fn more_fragments(self) -> bool {
        (self.flags_frag & 0x2000) != 0
    }

    #[must_use]
    pub const fn frag_offset_bytes(self) -> usize {
        ((self.flags_frag & 0x1fff) as usize) * 8
    }

    #[must_use]
    pub fn encode_packet(self, payload: &[u8]) -> Vec<u8> {
        let total_len = Self::MIN_LEN + payload.len();
        let mut out = Vec::with_capacity(total_len);
        out.push(0x45); // v4, ihl=5
        out.push(0); // DSCP/ECN
        #[allow(clippy::cast_possible_truncation)]
        out.extend_from_slice(&(total_len as u16).to_be_bytes());
        out.extend_from_slice(&self.id.to_be_bytes());
        out.extend_from_slice(&self.flags_frag.to_be_bytes());
        out.push(self.ttl);
        out.push(self.proto);
        out.extend_from_slice(&[0, 0]); // checksum placeholder
        out.extend_from_slice(&self.src.0);
        out.extend_from_slice(&self.dst.0);
        let csum = internet_checksum(&out[..Self::MIN_LEN]);
        out[10..12].copy_from_slice(&csum.to_be_bytes());
        out.extend_from_slice(payload);
        out
    }

    /// Encodes `payload` into one or more IPv4 packets respecting `mtu` (at least 68).
    #[must_use]
    pub fn encode_fragmented(self, payload: &[u8], mtu: usize) -> Vec<Vec<u8>> {
        let max_payload = mtu.max(68) - Self::MIN_LEN;
        if payload.len() <= max_payload {
            return vec![self.encode_packet(payload)];
        }
        let step = (max_payload / 8) * 8;
        let mut out = Vec::new();
        let mut off = 0usize;
        while off < payload.len() {
            let end = (off + step).min(payload.len());
            let more = end < payload.len();
            #[allow(clippy::cast_possible_truncation)]
            let ff = ((off / 8) as u16 & 0x1fff) | if more { 0x2000 } else { 0 };
            let mut h = self;
            h.flags_frag = ff;
            out.push(h.encode_packet(&payload[off..end]));
            off = end;
        }
        out
    }
}

/// Parsed IPv6 header (fixed 40 bytes).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Ipv6Header {
    pub next_header: u8,
    pub hop_limit: u8,
    pub src: Ipv6Addr,
    pub dst: Ipv6Addr,
}

impl Ipv6Header {
    pub const LEN: usize = 40;

    #[must_use]
    pub fn parse(pkt: &[u8]) -> Option<(Self, &[u8])> {
        if pkt.len() < Self::LEN || (pkt[0] >> 4) != 6 {
            return None;
        }
        let payload_len = usize::from(u16::from_be_bytes([pkt[4], pkt[5]]));
        if Self::LEN + payload_len > pkt.len() {
            return None;
        }
        let hdr = Self {
            next_header: pkt[6],
            hop_limit: pkt[7],
            src: Ipv6Addr(pkt[8..24].try_into().ok()?),
            dst: Ipv6Addr(pkt[24..40].try_into().ok()?),
        };
        Some((hdr, &pkt[Self::LEN..Self::LEN + payload_len]))
    }

    #[must_use]
    pub fn encode_packet(self, payload: &[u8]) -> Vec<u8> {
        let mut out = Vec::with_capacity(Self::LEN + payload.len());
        out.extend_from_slice(&[0x60, 0x00, 0x00, 0x00]); // version 6
        #[allow(clippy::cast_possible_truncation)]
        out.extend_from_slice(&(payload.len() as u16).to_be_bytes());
        out.push(self.next_header);
        out.push(self.hop_limit);
        out.extend_from_slice(&self.src.0);
        out.extend_from_slice(&self.dst.0);
        out.extend_from_slice(payload);
        out
    }
}

/// Key identifying one in-flight IPv4 fragmented datagram.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
struct ReasmKey {
    src: Ipv4Addr,
    dst: Ipv4Addr,
    id: u16,
    proto: u8,
}

#[derive(Debug, Clone)]
struct ReasmBuf {
    data: Vec<u8>,
    received: Vec<(usize, usize)>,
    total_len: Option<usize>,
    expires_ms: u64,
}

/// IPv4 fragment reassembly cache.
#[derive(Debug, Default)]
pub struct Reassembler {
    entries: BTreeMap<ReasmKey, ReasmBuf>,
}

impl Reassembler {
    #[must_use]
    pub const fn new() -> Self {
        Self {
            entries: BTreeMap::new(),
        }
    }

    /// Feeds one IPv4 fragment; returns the reassembled payload once complete.
    pub fn feed(&mut self, hdr: Ipv4Header, frag: &[u8], now_ms: u64) -> Option<Vec<u8>> {
        let off = hdr.frag_offset_bytes();
        let more = hdr.more_fragments();
        if off == 0 && !more {
            return Some(frag.to_vec());
        }
        let end = off.checked_add(frag.len())?;
        if end > 65_535 {
            return None;
        }
        let key = ReasmKey {
            src: hdr.src,
            dst: hdr.dst,
            id: hdr.id,
            proto: hdr.proto,
        };
        if !self.entries.contains_key(&key) && self.entries.len() >= MAX_REASM_PKTS {
            self.expire(now_ms);
            if self.entries.len() >= MAX_REASM_PKTS {
                return None;
            }
        }
        let buf = self.entries.entry(key).or_insert_with(|| ReasmBuf {
            data: Vec::new(),
            received: Vec::new(),
            total_len: None,
            expires_ms: now_ms.saturating_add(REASM_TIMEOUT_MS),
        });
        if buf.data.len() < end {
            buf.data.resize(end, 0);
        }
        buf.data[off..end].copy_from_slice(frag);
        buf.received.push((off, end));
        if !more {
            buf.total_len = Some(end);
        }
        if let Some(total) = buf.total_len
            && is_complete(&buf.received, total)
        {
            let mut done = self.entries.remove(&key)?;
            done.data.truncate(total);
            return Some(done.data);
        }
        None
    }

    pub fn expire(&mut self, now_ms: u64) {
        self.entries.retain(|_, b| now_ms <= b.expires_ms);
    }
}

fn is_complete(ranges: &[(usize, usize)], total: usize) -> bool {
    let mut sorted = ranges.to_vec();
    sorted.sort_unstable();
    let mut covered = 0usize;
    for (s, e) in sorted {
        if s > covered {
            return false;
        }
        if e > covered {
            covered = e;
        }
        if covered >= total {
            return true;
        }
    }
    covered >= total
}

/// Configured network interface (`ipifc`).
#[derive(Debug, Clone)]
pub struct Interface {
    pub id: usize,
    pub name: String,
    pub device: String,
    pub mac: MacAddr,
    pub mtu: usize,
    pub is_loopback: bool,
    pub addrs: Vec<IpCidr>,
}

impl Interface {
    #[must_use]
    pub fn has_addr(&self, ip: IpAddr) -> bool {
        self.addrs.iter().any(|c| c.addr == ip)
    }

    #[must_use]
    pub fn first_v4(&self) -> Option<Ipv4Addr> {
        self.addrs.iter().find_map(|c| match c.addr {
            IpAddr::V4(v) => Some(v),
            IpAddr::V6(_) => None,
        })
    }

    #[must_use]
    pub fn first_v6(&self) -> Option<Ipv6Addr> {
        self.addrs.iter().find_map(|c| match c.addr {
            IpAddr::V6(v) => Some(v),
            IpAddr::V4(_) => None,
        })
    }

    #[must_use]
    pub fn v6_source_for(&self, dst: Ipv6Addr) -> Option<Ipv6Addr> {
        if dst.is_link_local() || dst.is_multicast() {
            if let Some(ll) = self.addrs.iter().find_map(|c| match c.addr {
                IpAddr::V6(v) if v.is_link_local() => Some(v),
                _ => None,
            }) {
                return Some(ll);
            }
        } else if let Some(glob) = self.addrs.iter().find_map(|c| match c.addr {
            IpAddr::V6(v) if !v.is_link_local() && !v.is_loopback() => Some(v),
            _ => None,
        }) {
            return Some(glob);
        }
        self.first_v6()
    }
}

/// Routing table entry.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Route {
    pub dest: IpCidr,
    pub gateway: Option<IpAddr>,
    pub iface_id: usize,
}

/// Longest-prefix-match dual-stack routing table.
#[derive(Debug, Default)]
pub struct RouteTable {
    routes: Vec<Route>,
}

impl RouteTable {
    #[must_use]
    pub const fn new() -> Self {
        Self { routes: Vec::new() }
    }

    pub fn add(&mut self, route: Route) {
        self.routes
            .retain(|r| !(r.dest == route.dest && r.iface_id == route.iface_id));
        self.routes.push(route);
    }

    pub fn remove(&mut self, dest: IpCidr) {
        self.routes.retain(|r| r.dest != dest);
    }

    pub fn remove_iface(&mut self, iface_id: usize) {
        self.routes.retain(|r| r.iface_id != iface_id);
    }

    #[must_use]
    pub fn lookup(&self, dst: IpAddr) -> Option<Route> {
        self.routes
            .iter()
            .filter(|r| r.dest.contains(dst))
            .max_by_key(|r| r.dest.prefix)
            .copied()
    }

    #[must_use]
    pub fn routes(&self) -> &[Route] {
        &self.routes
    }
}

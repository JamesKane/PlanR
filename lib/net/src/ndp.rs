//! IPv6 Neighbor Discovery Protocol (RFC 4861) & SLAAC option parsing (RFC 4862 / RFC 8106).

use alloc::collections::BTreeMap;
use alloc::vec::Vec;

use crate::addr::{IpAddr, Ipv6Addr, MacAddr};
use crate::checksum::transport_checksum;

pub const ICMPV6_PROTO: u8 = 58;
pub const ICMPV6_ECHO_REQUEST: u8 = 128;
pub const ICMPV6_ECHO_REPLY: u8 = 129;
pub const ICMPV6_ROUTER_SOLICIT: u8 = 133;
pub const ICMPV6_ROUTER_ADVERT: u8 = 134;
pub const ICMPV6_NEIGHBOR_SOLICIT: u8 = 135;
pub const ICMPV6_NEIGHBOR_ADVERT: u8 = 136;

const OPT_SRC_LLADDR: u8 = 1;
const OPT_TGT_LLADDR: u8 = 2;
const OPT_PREFIX_INFO: u8 = 3;
const OPT_RDNSS: u8 = 25;

const NDP_TTL_MS: u64 = 300_000;
const MAX_PENDING_PER_IP: usize = 4;

/// Parsed Router Advertisement info for IPv6 SLAAC.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RouterAdvertInfo {
    pub router_ip: Ipv6Addr,
    pub router_mac: Option<MacAddr>,
    pub router_lifetime_s: u16,
    pub prefixes: Vec<(Ipv6Addr, u8)>,
    pub dns_servers: Vec<Ipv6Addr>,
}

/// Encodes an `ICMPv6` Neighbor Solicitation (type 135) with Source Link-Layer Address option.
#[must_use]
pub fn encode_neighbor_solicit(src: Ipv6Addr, target: Ipv6Addr, src_mac: MacAddr) -> Vec<u8> {
    let dst = target.solicited_node_multicast();
    let mut msg = Vec::with_capacity(32);
    msg.push(ICMPV6_NEIGHBOR_SOLICIT);
    msg.push(0); // code
    msg.extend_from_slice(&[0, 0]); // checksum placeholder
    msg.extend_from_slice(&[0; 4]); // reserved
    msg.extend_from_slice(&target.0);
    // Option 1: Source Link-Layer Address (length = 1 * 8 bytes).
    msg.push(OPT_SRC_LLADDR);
    msg.push(1);
    msg.extend_from_slice(&src_mac.0);
    let csum = transport_checksum(IpAddr::V6(src), IpAddr::V6(dst), ICMPV6_PROTO, &msg);
    msg[2..4].copy_from_slice(&csum.to_be_bytes());
    msg
}

/// Encodes an `ICMPv6` Neighbor Advertisement (type 136) with Target Link-Layer Address option.
#[must_use]
pub fn encode_neighbor_advert(
    src: Ipv6Addr,
    dst: Ipv6Addr,
    target: Ipv6Addr,
    target_mac: MacAddr,
    solicited: bool,
) -> Vec<u8> {
    let mut msg = Vec::with_capacity(32);
    msg.push(ICMPV6_NEIGHBOR_ADVERT);
    msg.push(0);
    msg.extend_from_slice(&[0, 0]);
    let flags: u32 = if solicited { 0x6000_0000 } else { 0x2000_0000 }; // Solicited + Override
    msg.extend_from_slice(&flags.to_be_bytes());
    msg.extend_from_slice(&target.0);
    msg.push(OPT_TGT_LLADDR);
    msg.push(1);
    msg.extend_from_slice(&target_mac.0);
    let csum = transport_checksum(IpAddr::V6(src), IpAddr::V6(dst), ICMPV6_PROTO, &msg);
    msg[2..4].copy_from_slice(&csum.to_be_bytes());
    msg
}

/// Encodes an `ICMPv6` Router Solicitation (type 133).
#[must_use]
pub fn encode_router_solicit(src: Ipv6Addr, src_mac: MacAddr) -> Vec<u8> {
    let dst = Ipv6Addr::ALL_ROUTERS_LINK_LOCAL;
    let mut msg = Vec::with_capacity(16);
    msg.push(ICMPV6_ROUTER_SOLICIT);
    msg.push(0);
    msg.extend_from_slice(&[0, 0]);
    msg.extend_from_slice(&[0; 4]);
    if !src.is_unspecified() {
        msg.push(OPT_SRC_LLADDR);
        msg.push(1);
        msg.extend_from_slice(&src_mac.0);
    }
    let csum = transport_checksum(IpAddr::V6(src), IpAddr::V6(dst), ICMPV6_PROTO, &msg);
    msg[2..4].copy_from_slice(&csum.to_be_bytes());
    msg
}

/// Extracts `(target_ip, optional_src_mac)` from an `ICMPv6` Neighbor Solicitation.
#[must_use]
pub fn parse_neighbor_solicit(payload: &[u8]) -> Option<(Ipv6Addr, Option<MacAddr>)> {
    if payload.len() < 24 || payload[0] != ICMPV6_NEIGHBOR_SOLICIT {
        return None;
    }
    let target = Ipv6Addr(payload[8..24].try_into().ok()?);
    let src_mac = find_lladdr_option(&payload[24..], OPT_SRC_LLADDR);
    Some((target, src_mac))
}

/// Extracts `(target_ip, optional_target_mac)` from an `ICMPv6` Neighbor Advertisement.
#[must_use]
pub fn parse_neighbor_advert(payload: &[u8]) -> Option<(Ipv6Addr, Option<MacAddr>)> {
    if payload.len() < 24 || payload[0] != ICMPV6_NEIGHBOR_ADVERT {
        return None;
    }
    let target = Ipv6Addr(payload[8..24].try_into().ok()?);
    let mac = find_lladdr_option(&payload[24..], OPT_TGT_LLADDR);
    Some((target, mac))
}

/// Parses an `ICMPv6` Router Advertisement (prefixes, RDNSS, router LLADDR).
#[must_use]
pub fn parse_router_advert(router_ip: Ipv6Addr, payload: &[u8]) -> Option<RouterAdvertInfo> {
    if payload.len() < 16 || payload[0] != ICMPV6_ROUTER_ADVERT {
        return None;
    }
    let router_lifetime_s = u16::from_be_bytes([payload[6], payload[7]]);
    let mut info = RouterAdvertInfo {
        router_ip,
        router_mac: None,
        router_lifetime_s,
        prefixes: Vec::new(),
        dns_servers: Vec::new(),
    };
    let mut opts = &payload[16..];
    while opts.len() >= 2 {
        let ty = opts[0];
        let units = usize::from(opts[1]);
        if units == 0 || units * 8 > opts.len() {
            break;
        }
        let opt = &opts[..units * 8];
        match ty {
            OPT_SRC_LLADDR if opt.len() >= 8 => {
                info.router_mac = Some(MacAddr(opt[2..8].try_into().ok()?));
            }
            OPT_PREFIX_INFO if opt.len() >= 32 => {
                let prefix_len = opt[2];
                let flags = opt[3];
                let auto_flag = (flags & 0x40) != 0;
                if auto_flag && prefix_len == 64 {
                    let pfx = Ipv6Addr(opt[16..32].try_into().ok()?);
                    info.prefixes.push((pfx, prefix_len));
                }
            }
            OPT_RDNSS if opt.len() >= 24 => {
                let mut off = 8;
                while off + 16 <= opt.len() {
                    info.dns_servers.push(Ipv6Addr(opt[off..off + 16].try_into().ok()?));
                    off += 16;
                }
            }
            _ => {}
        }
        opts = &opts[units * 8..];
    }
    Some(info)
}

fn find_lladdr_option(mut opts: &[u8], want_type: u8) -> Option<MacAddr> {
    while opts.len() >= 2 {
        let ty = opts[0];
        let units = usize::from(opts[1]);
        if units == 0 || units * 8 > opts.len() {
            break;
        }
        if ty == want_type && units * 8 >= 8 {
            return Some(MacAddr(opts[2..8].try_into().ok()?));
        }
        opts = &opts[units * 8..];
    }
    None
}

#[derive(Debug, Clone)]
struct NdpEntry {
    mac: MacAddr,
    expires_ms: u64,
}

/// IPv6 Neighbor Cache with pending-packet queue.
#[derive(Debug, Default)]
pub struct NdpCache {
    entries: BTreeMap<Ipv6Addr, NdpEntry>,
    pending: BTreeMap<Ipv6Addr, Vec<(usize, Vec<u8>)>>,
}

impl NdpCache {
    #[must_use]
    pub const fn new() -> Self {
        Self {
            entries: BTreeMap::new(),
            pending: BTreeMap::new(),
        }
    }

    #[must_use]
    pub fn lookup(&self, ip: Ipv6Addr, now_ms: u64) -> Option<MacAddr> {
        let e = self.entries.get(&ip)?;
        (now_ms <= e.expires_ms).then_some(e.mac)
    }

    pub fn insert(&mut self, ip: Ipv6Addr, mac: MacAddr, now_ms: u64) -> Vec<(usize, Vec<u8>)> {
        self.entries.insert(
            ip,
            NdpEntry {
                mac,
                expires_ms: now_ms.saturating_add(NDP_TTL_MS),
            },
        );
        self.pending.remove(&ip).unwrap_or_default()
    }

    pub fn queue_pending(&mut self, next_hop: Ipv6Addr, iface_id: usize, ip_pkt: Vec<u8>) {
        let list = self.pending.entry(next_hop).or_default();
        if list.len() >= MAX_PENDING_PER_IP {
            list.remove(0);
        }
        list.push((iface_id, ip_pkt));
    }

    pub fn expire(&mut self, now_ms: u64) {
        self.entries.retain(|_, e| now_ms <= e.expires_ms);
    }

    #[must_use]
    pub fn snapshot(&self) -> Vec<(Ipv6Addr, MacAddr)> {
        self.entries.iter().map(|(&ip, e)| (ip, e.mac)).collect()
    }
}

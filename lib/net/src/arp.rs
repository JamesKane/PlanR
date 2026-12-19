//! ARP (RFC 826) packet codec and IPv4 neighbor cache.

use alloc::collections::BTreeMap;
use alloc::vec::Vec;

use crate::addr::{Ipv4Addr, MacAddr};

pub const ARP_OP_REQUEST: u16 = 1;
pub const ARP_OP_REPLY: u16 = 2;

const ARP_TTL_MS: u64 = 300_000;
const MAX_PENDING_PER_IP: usize = 4;

/// Parsed IPv4-over-Ethernet ARP packet.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ArpPacket {
    pub op: u16,
    pub sender_mac: MacAddr,
    pub sender_ip: Ipv4Addr,
    pub target_mac: MacAddr,
    pub target_ip: Ipv4Addr,
}

impl ArpPacket {
    pub const LEN: usize = 28;

    #[must_use]
    pub fn parse(buf: &[u8]) -> Option<Self> {
        if buf.len() < Self::LEN {
            return None;
        }
        let htype = u16::from_be_bytes([buf[0], buf[1]]);
        let ptype = u16::from_be_bytes([buf[2], buf[3]]);
        if htype != 1 || ptype != 0x0800 || buf[4] != 6 || buf[5] != 4 {
            return None;
        }
        Some(Self {
            op: u16::from_be_bytes([buf[6], buf[7]]),
            sender_mac: MacAddr(buf[8..14].try_into().ok()?),
            sender_ip: Ipv4Addr(buf[14..18].try_into().ok()?),
            target_mac: MacAddr(buf[18..24].try_into().ok()?),
            target_ip: Ipv4Addr(buf[24..28].try_into().ok()?),
        })
    }

    #[must_use]
    pub fn encode(self) -> [u8; Self::LEN] {
        let mut out = [0u8; Self::LEN];
        out[0..2].copy_from_slice(&1u16.to_be_bytes());
        out[2..4].copy_from_slice(&0x0800u16.to_be_bytes());
        out[4] = 6;
        out[5] = 4;
        out[6..8].copy_from_slice(&self.op.to_be_bytes());
        out[8..14].copy_from_slice(&self.sender_mac.0);
        out[14..18].copy_from_slice(&self.sender_ip.0);
        out[18..24].copy_from_slice(&self.target_mac.0);
        out[24..28].copy_from_slice(&self.target_ip.0);
        out
    }
}

#[derive(Debug, Clone)]
struct ArpEntry {
    mac: MacAddr,
    expires_ms: u64,
}

/// IPv4 ARP cache with pending-packet queue.
#[derive(Debug, Default)]
pub struct ArpCache {
    entries: BTreeMap<Ipv4Addr, ArpEntry>,
    pending: BTreeMap<Ipv4Addr, Vec<(usize, Vec<u8>)>>,
}

impl ArpCache {
    #[must_use]
    pub const fn new() -> Self {
        Self {
            entries: BTreeMap::new(),
            pending: BTreeMap::new(),
        }
    }

    #[must_use]
    pub fn lookup(&self, ip: Ipv4Addr, now_ms: u64) -> Option<MacAddr> {
        let e = self.entries.get(&ip)?;
        (now_ms <= e.expires_ms).then_some(e.mac)
    }

    /// Whether packets are queued waiting to learn `ip`'s MAC.
    #[must_use]
    pub fn is_awaited(&self, ip: Ipv4Addr) -> bool {
        self.pending.contains_key(&ip)
    }

    /// Inserts or refreshes an ARP mapping and returns any packets queued for `ip`.
    pub fn insert(&mut self, ip: Ipv4Addr, mac: MacAddr, now_ms: u64) -> Vec<(usize, Vec<u8>)> {
        self.entries.insert(
            ip,
            ArpEntry {
                mac,
                expires_ms: now_ms.saturating_add(ARP_TTL_MS),
            },
        );
        self.pending.remove(&ip).unwrap_or_default()
    }

    /// Queues an IPv4 packet waiting for ARP resolution of `next_hop`.
    pub fn queue_pending(&mut self, next_hop: Ipv4Addr, iface_id: usize, ip_pkt: Vec<u8>) {
        let list = self.pending.entry(next_hop).or_default();
        if list.len() >= MAX_PENDING_PER_IP {
            list.remove(0);
        }
        list.push((iface_id, ip_pkt));
    }

    /// Drops expired entries.
    pub fn expire(&mut self, now_ms: u64) {
        self.entries.retain(|_, e| now_ms <= e.expires_ms);
    }

    /// Returns all active `(ip, mac)` entries for `/net/arp`.
    #[must_use]
    pub fn snapshot(&self) -> Vec<(Ipv4Addr, MacAddr)> {
        self.entries.iter().map(|(&ip, e)| (ip, e.mac)).collect()
    }
}

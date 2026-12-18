//! Unified dual-stack IPv4/IPv6 network stack (`NetStack`).

use alloc::string::String;
use alloc::vec::Vec;

use crate::addr::{IpAddr, IpCidr, Ipv4Addr, Ipv6Addr, MacAddr, SocketAddr};
use crate::arp::{ARP_OP_REPLY, ARP_OP_REQUEST, ArpCache, ArpPacket};
use crate::eth::{ETHERTYPE_ARP, ETHERTYPE_IPV4, ETHERTYPE_IPV6, EthHeader};
use crate::icmp::{
    ICMPV4_ECHO_REPLY, ICMPV4_ECHO_REQUEST, IcmpSocket, encode_icmpv4_echo, encode_icmpv6_echo, parse_icmpv4,
    parse_icmpv6_echo,
};
use crate::ip::{
    Interface, Ipv4Header, Ipv6Header, PROTO_ICMP, PROTO_ICMPV6, PROTO_UDP, Reassembler, Route, RouteTable,
};
use crate::ndp::{
    ICMPV6_ECHO_REPLY, ICMPV6_ECHO_REQUEST, ICMPV6_NEIGHBOR_ADVERT, ICMPV6_NEIGHBOR_SOLICIT, ICMPV6_ROUTER_ADVERT,
    NdpCache, RouterAdvertInfo, encode_neighbor_advert, encode_neighbor_solicit, encode_router_solicit,
    parse_neighbor_advert, parse_neighbor_solicit, parse_router_advert,
};
use crate::udp::{UdpDatagram, UdpHeader, UdpSocket};

const MAX_SOCKET_QUEUE: usize = 64;

/// Core dual-stack IPv4/IPv6 stack (Ethernet, ARP, NDP/SLAAC, IP, ICMP, UDP).
#[derive(Debug)]
pub struct NetStack {
    pub ifaces: Vec<Interface>,
    pub routes: RouteTable,
    pub arp: ArpCache,
    pub ndp: NdpCache,
    pub reasm: Reassembler,
    pub udp: Vec<UdpSocket>,
    pub icmp: Vec<IcmpSocket>,
    pub last_ra: Vec<(usize, RouterAdvertInfo)>,
    tx_queue: Vec<(usize, Vec<u8>)>,
    next_ip_id: u16,
    next_ephemeral: u16,
}

impl Default for NetStack {
    fn default() -> Self {
        Self::new()
    }
}

impl NetStack {
    #[must_use]
    pub fn new() -> Self {
        let mut s = Self {
            ifaces: Vec::new(),
            routes: RouteTable::new(),
            arp: ArpCache::new(),
            ndp: NdpCache::new(),
            reasm: Reassembler::new(),
            udp: Vec::new(),
            icmp: Vec::new(),
            last_ra: Vec::new(),
            tx_queue: Vec::new(),
            next_ip_id: 1,
            next_ephemeral: 49152,
        };
        // Auto-configure loopback interface 0 (127.0.0.1/8 and ::1/128).
        let lo = s.add_interface("loopback", "/dev/null", MacAddr::ZERO, 65_535, true);
        s.add_addr(lo, IpCidr::v4(Ipv4Addr::LOOPBACK, 8));
        s.add_addr(lo, IpCidr::v6(Ipv6Addr::LOOPBACK, 128));
        s
    }

    /// Registers a new network interface and returns its `iface_id`.
    pub fn add_interface(&mut self, name: &str, device: &str, mac: MacAddr, mtu: usize, is_loopback: bool) -> usize {
        let id = self.ifaces.len();
        let mut addrs = Vec::new();
        if !is_loopback && mac != MacAddr::ZERO {
            // RFC 4862: automatically assign EUI-64 link-local IPv6 address.
            let ll = IpCidr::v6(mac.eui64_link_local(), 64);
            addrs.push(ll);
            self.routes.add(Route {
                dest: IpCidr::v6(Ipv6Addr([0xfe, 0x80, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0]), 64),
                gateway: None,
                iface_id: id,
            });
        }
        self.ifaces.push(Interface {
            id,
            name: String::from(name),
            device: String::from(device),
            mac,
            mtu: mtu.max(576),
            is_loopback,
            addrs,
        });
        id
    }

    /// Adds an IPv4 or IPv6 CIDR address to `iface_id` and installs its on-link subnet route.
    pub fn add_addr(&mut self, iface_id: usize, cidr: IpCidr) -> bool {
        let Some(ifc) = self.ifaces.get_mut(iface_id) else {
            return false;
        };
        if !ifc.addrs.contains(&cidr) {
            ifc.addrs.push(cidr);
        }
        self.routes.add(Route {
            dest: IpCidr {
                addr: cidr.network(),
                prefix: cidr.prefix,
            },
            gateway: None,
            iface_id,
        });
        true
    }

    pub fn remove_addr(&mut self, iface_id: usize, addr: IpAddr) {
        if let Some(ifc) = self.ifaces.get_mut(iface_id) {
            ifc.addrs.retain(|c| c.addr != addr);
        }
    }

    #[must_use]
    pub fn is_local_ip(&self, ip: IpAddr) -> bool {
        self.ifaces.iter().any(|ifc| ifc.has_addr(ip))
    }

    pub fn alloc_ephemeral_port(&mut self) -> u16 {
        let p = self.next_ephemeral;
        self.next_ephemeral = if p >= 65_500 { 49152 } else { p + 1 };
        p
    }

    /// Drains all queued outgoing `(iface_id, raw_ethernet_frame)` frames.
    pub fn take_tx_frames(&mut self) -> Vec<(usize, Vec<u8>)> {
        core::mem::take(&mut self.tx_queue)
    }

    /// Periodic maintenance (ages ARP/NDP caches and IPv4 reassembly buffers).
    pub fn tick(&mut self, now_ms: u64) {
        self.arp.expire(now_ms);
        self.ndp.expire(now_ms);
        self.reasm.expire(now_ms);
    }

    /// Sends an `ICMPv6` Router Solicitation on `iface_id` to trigger SLAAC RA.
    pub fn send_router_solicit(&mut self, iface_id: usize) {
        let Some(ifc) = self.ifaces.get(iface_id) else { return };
        let src = ifc
            .v6_source_for(Ipv6Addr::ALL_ROUTERS_LINK_LOCAL)
            .unwrap_or(Ipv6Addr::UNSPECIFIED);
        let mac = ifc.mac;
        let icmp = encode_router_solicit(src, mac);
        let pkt = Ipv6Header {
            next_header: PROTO_ICMPV6,
            hop_limit: 255,
            src,
            dst: Ipv6Addr::ALL_ROUTERS_LINK_LOCAL,
        }
        .encode_packet(&icmp);
        let dst_mac = MacAddr::from_ipv6_multicast(Ipv6Addr::ALL_ROUTERS_LINK_LOCAL);
        let frame = EthHeader {
            dst: dst_mac,
            src: mac,
            ethertype: ETHERTYPE_IPV6,
        }
        .encode_frame(&pkt);
        self.tx_queue.push((iface_id, frame));
    }

    // ---- Socket management ----

    pub fn open_udp(&mut self) -> usize {
        let idx = self.udp.len();
        self.udp.push(UdpSocket::new());
        idx
    }

    pub fn open_icmp(&mut self, is_v6: bool) -> usize {
        let idx = self.icmp.len();
        self.icmp.push(IcmpSocket::new(is_v6));
        idx
    }

    /// Sends a UDP datagram from `sock_id` to `dst` (defaults to connected remote).
    pub fn udp_send(
        &mut self,
        sock_id: usize,
        dst: Option<SocketAddr>,
        payload: &[u8],
        now_ms: u64,
    ) -> Result<(), &'static str> {
        let (local_ip, local_port, target) = {
            let s = self.udp.get_mut(sock_id).ok_or("bad udp socket")?;
            let target = dst.or(s.remote).ok_or("udp destination unset")?;
            if s.local_port == 0 {
                s.local_port = self.next_ephemeral;
                self.next_ephemeral = if self.next_ephemeral >= 65_500 {
                    49152
                } else {
                    self.next_ephemeral + 1
                };
            }
            (s.local_ip, s.local_port, target)
        };
        let src_ip = self.select_source_ip(local_ip, target.ip)?;
        let udp_pkt = UdpHeader::encode(src_ip, target.ip, local_port, target.port, payload);
        self.send_ip(src_ip, target.ip, PROTO_UDP, &udp_pkt, now_ms)
    }

    /// Sends an `ICMPv4` or `ICMPv6` Echo Request from `sock_id`.
    pub fn icmp_send_echo(
        &mut self,
        sock_id: usize,
        dst: IpAddr,
        seq: u16,
        payload: &[u8],
        now_ms: u64,
    ) -> Result<(), &'static str> {
        let (is_v6, id) = {
            let s = self.icmp.get_mut(sock_id).ok_or("bad icmp socket")?;
            if s.local_port == 0 {
                s.local_port = self.next_ephemeral;
                self.next_ephemeral = if self.next_ephemeral >= 65_500 {
                    49152
                } else {
                    self.next_ephemeral + 1
                };
            }
            (s.is_v6, s.local_port)
        };
        let src = self.select_source_ip(None, dst)?;
        match (is_v6, src, dst) {
            (false, IpAddr::V4(_), IpAddr::V4(_)) => {
                let msg = encode_icmpv4_echo(ICMPV4_ECHO_REQUEST, id, seq, payload);
                self.send_ip(src, dst, PROTO_ICMP, &msg, now_ms)
            }
            (true, IpAddr::V6(s6), IpAddr::V6(d6)) => {
                let msg = encode_icmpv6_echo(s6, d6, ICMPV6_ECHO_REQUEST, id, seq, payload);
                self.send_ip(src, dst, PROTO_ICMPV6, &msg, now_ms)
            }
            _ => Err("address family mismatch"),
        }
    }

    pub fn select_source_ip(&self, preferred: Option<IpAddr>, dst: IpAddr) -> Result<IpAddr, &'static str> {
        if let Some(ip) = preferred
            && !ip.is_unspecified()
            && ip.is_v4() == dst.is_v4()
        {
            return Ok(ip);
        }
        if dst.is_loopback() || self.is_local_ip(dst) {
            return Ok(dst);
        }
        if let Some(rt) = self.routes.lookup(dst)
            && let Some(ifc) = self.ifaces.get(rt.iface_id)
        {
            match dst {
                IpAddr::V4(_) => {
                    if let Some(v4) = ifc.first_v4() {
                        return Ok(IpAddr::V4(v4));
                    }
                }
                IpAddr::V6(d6) => {
                    if let Some(v6) = ifc.v6_source_for(d6) {
                        return Ok(IpAddr::V6(v6));
                    }
                }
            }
        }
        // Broadcast / DHCP fallback before address assignment: allow 0.0.0.0.
        if matches!(dst, IpAddr::V4(v) if v.is_broadcast()) {
            return Ok(IpAddr::V4(Ipv4Addr::UNSPECIFIED));
        }
        Err("no route to host")
    }

    /// Sends an IPv4 or IPv6 transport payload, handling loopback, routing,
    /// fragmentation, and ARP/NDP resolution.
    #[allow(clippy::too_many_lines)]
    pub fn send_ip(
        &mut self,
        src: IpAddr,
        dst: IpAddr,
        proto: u8,
        payload: &[u8],
        now_ms: u64,
    ) -> Result<(), &'static str> {
        // Local/loopback delivery bypasses L2 entirely.
        if dst.is_loopback() || self.is_local_ip(dst) {
            match (src, dst) {
                (IpAddr::V4(s4), IpAddr::V4(d4)) => {
                    let pkt = Ipv4Header {
                        id: self.next_ip_id,
                        flags_frag: 0,
                        ttl: 64,
                        proto,
                        src: s4,
                        dst: d4,
                    }
                    .encode_packet(payload);
                    self.next_ip_id = self.next_ip_id.wrapping_add(1);
                    self.ingest_ipv4(0, &pkt, now_ms);
                    return Ok(());
                }
                (IpAddr::V6(s6), IpAddr::V6(d6)) => {
                    let pkt = Ipv6Header {
                        next_header: proto,
                        hop_limit: 64,
                        src: s6,
                        dst: d6,
                    }
                    .encode_packet(payload);
                    self.ingest_ipv6(0, &pkt, now_ms);
                    return Ok(());
                }
                _ => return Err("address family mismatch"),
            }
        }

        let (iface_id, next_hop) = if let Some(rt) = self.routes.lookup(dst) {
            (rt.iface_id, rt.gateway.unwrap_or(dst))
        } else if matches!(dst, IpAddr::V4(v) if v.is_broadcast()) {
            let id = self
                .ifaces
                .iter()
                .find(|i| !i.is_loopback)
                .map(|i| i.id)
                .ok_or("no ethernet interface")?;
            (id, dst)
        } else {
            return Err("no route to host");
        };

        let (src_mac, mtu) = {
            let ifc = self.ifaces.get(iface_id).ok_or("missing interface")?;
            (ifc.mac, ifc.mtu)
        };

        match (src, dst, next_hop) {
            (IpAddr::V4(s4), IpAddr::V4(d4), IpAddr::V4(nh4)) => {
                let id = self.next_ip_id;
                self.next_ip_id = self.next_ip_id.wrapping_add(1);
                let pkts = Ipv4Header {
                    id,
                    flags_frag: 0,
                    ttl: 64,
                    proto,
                    src: s4,
                    dst: d4,
                }
                .encode_fragmented(payload, mtu);

                for pkt in pkts {
                    if d4.is_broadcast() {
                        let frame = EthHeader {
                            dst: MacAddr::BROADCAST,
                            src: src_mac,
                            ethertype: ETHERTYPE_IPV4,
                        }
                        .encode_frame(&pkt);
                        self.tx_queue.push((iface_id, frame));
                    } else if let Some(dst_mac) = self.arp.lookup(nh4, now_ms) {
                        let frame = EthHeader {
                            dst: dst_mac,
                            src: src_mac,
                            ethertype: ETHERTYPE_IPV4,
                        }
                        .encode_frame(&pkt);
                        self.tx_queue.push((iface_id, frame));
                    } else {
                        self.arp.queue_pending(nh4, iface_id, pkt);
                        let arp = ArpPacket {
                            op: ARP_OP_REQUEST,
                            sender_mac: src_mac,
                            sender_ip: s4,
                            target_mac: MacAddr::ZERO,
                            target_ip: nh4,
                        }
                        .encode();
                        let frame = EthHeader {
                            dst: MacAddr::BROADCAST,
                            src: src_mac,
                            ethertype: ETHERTYPE_ARP,
                        }
                        .encode_frame(&arp);
                        self.tx_queue.push((iface_id, frame));
                    }
                }
                Ok(())
            }
            (IpAddr::V6(s6), IpAddr::V6(d6), IpAddr::V6(nh6)) => {
                let pkt = Ipv6Header {
                    next_header: proto,
                    hop_limit: 64,
                    src: s6,
                    dst: d6,
                }
                .encode_packet(payload);
                if d6.is_multicast() {
                    let frame = EthHeader {
                        dst: MacAddr::from_ipv6_multicast(d6),
                        src: src_mac,
                        ethertype: ETHERTYPE_IPV6,
                    }
                    .encode_frame(&pkt);
                    self.tx_queue.push((iface_id, frame));
                } else if let Some(dst_mac) = self.ndp.lookup(nh6, now_ms) {
                    let frame = EthHeader {
                        dst: dst_mac,
                        src: src_mac,
                        ethertype: ETHERTYPE_IPV6,
                    }
                    .encode_frame(&pkt);
                    self.tx_queue.push((iface_id, frame));
                } else {
                    self.ndp.queue_pending(nh6, iface_id, pkt);
                    let ns_src = self
                        .ifaces
                        .get(iface_id)
                        .and_then(|i| i.v6_source_for(nh6))
                        .unwrap_or(s6);
                    let ns_icmp = encode_neighbor_solicit(ns_src, nh6, src_mac);
                    let snm = nh6.solicited_node_multicast();
                    let ns_ip = Ipv6Header {
                        next_header: PROTO_ICMPV6,
                        hop_limit: 255,
                        src: ns_src,
                        dst: snm,
                    }
                    .encode_packet(&ns_icmp);
                    let frame = EthHeader {
                        dst: MacAddr::from_ipv6_multicast(snm),
                        src: src_mac,
                        ethertype: ETHERTYPE_IPV6,
                    }
                    .encode_frame(&ns_ip);
                    self.tx_queue.push((iface_id, frame));
                }
                Ok(())
            }
            _ => Err("address family mismatch"),
        }
    }

    // ---- Ingress pipeline ----

    /// Ingests one raw Ethernet II frame received on `iface_id`.
    pub fn ingest_frame(&mut self, iface_id: usize, frame: &[u8], now_ms: u64) {
        let Some((eth, payload)) = EthHeader::parse(frame) else {
            return;
        };
        let Some(ifc_mac) = self.ifaces.get(iface_id).map(|i| i.mac) else {
            return;
        };
        if eth.dst != ifc_mac && !eth.dst.is_broadcast() && !eth.dst.is_multicast() {
            return;
        }
        match eth.ethertype {
            ETHERTYPE_ARP => self.ingest_arp(iface_id, payload, now_ms),
            ETHERTYPE_IPV4 => self.ingest_ipv4(iface_id, payload, now_ms),
            ETHERTYPE_IPV6 => self.ingest_ipv6(iface_id, payload, now_ms),
            _ => {}
        }
    }

    fn ingest_arp(&mut self, iface_id: usize, payload: &[u8], now_ms: u64) {
        let Some(arp) = ArpPacket::parse(payload) else {
            return;
        };
        let queued = self.arp.insert(arp.sender_ip, arp.sender_mac, now_ms);
        if let Some(src_mac) = self.ifaces.get(iface_id).map(|i| i.mac) {
            for (q_ifc, ip_pkt) in queued {
                let frame = EthHeader {
                    dst: arp.sender_mac,
                    src: src_mac,
                    ethertype: ETHERTYPE_IPV4,
                }
                .encode_frame(&ip_pkt);
                self.tx_queue.push((q_ifc, frame));
            }
        }
        if arp.op == ARP_OP_REQUEST
            && let Some(ifc) = self.ifaces.get(iface_id)
            && ifc.has_addr(IpAddr::V4(arp.target_ip))
        {
            let reply = ArpPacket {
                op: ARP_OP_REPLY,
                sender_mac: ifc.mac,
                sender_ip: arp.target_ip,
                target_mac: arp.sender_mac,
                target_ip: arp.sender_ip,
            }
            .encode();
            let frame = EthHeader {
                dst: arp.sender_mac,
                src: ifc.mac,
                ethertype: ETHERTYPE_ARP,
            }
            .encode_frame(&reply);
            self.tx_queue.push((iface_id, frame));
        }
    }

    fn ingest_ipv4(&mut self, _iface_id: usize, pkt: &[u8], now_ms: u64) {
        let Some((hdr, frag)) = Ipv4Header::parse(pkt) else {
            return;
        };
        if !hdr.dst.is_broadcast() && !hdr.dst.is_multicast() && !self.is_local_ip(IpAddr::V4(hdr.dst)) {
            return;
        }
        let Some(payload) = self.reasm.feed(hdr, frag, now_ms) else {
            return;
        };
        match hdr.proto {
            PROTO_ICMP => self.ingest_icmpv4(hdr.src, hdr.dst, &payload, now_ms),
            PROTO_UDP => self.ingest_udp(IpAddr::V4(hdr.src), IpAddr::V4(hdr.dst), &payload),
            _ => {}
        }
    }

    fn ingest_ipv6(&mut self, iface_id: usize, pkt: &[u8], now_ms: u64) {
        let Some((hdr, payload)) = Ipv6Header::parse(pkt) else {
            return;
        };
        if !hdr.dst.is_multicast() && !self.is_local_ip(IpAddr::V6(hdr.dst)) {
            return;
        }
        match hdr.next_header {
            PROTO_ICMPV6 => self.ingest_icmpv6(iface_id, hdr.src, hdr.dst, payload, now_ms),
            PROTO_UDP => self.ingest_udp(IpAddr::V6(hdr.src), IpAddr::V6(hdr.dst), payload),
            _ => {}
        }
    }

    fn ingest_icmpv4(&mut self, src: Ipv4Addr, dst: Ipv4Addr, payload: &[u8], now_ms: u64) {
        let Some((ty, _code, id, seq, data)) = parse_icmpv4(payload) else {
            return;
        };
        if ty == ICMPV4_ECHO_REQUEST {
            let reply = encode_icmpv4_echo(ICMPV4_ECHO_REPLY, id, seq, data);
            let reply_src = if self.is_local_ip(IpAddr::V4(dst)) {
                IpAddr::V4(dst)
            } else {
                let Ok(s) = self.select_source_ip(None, IpAddr::V4(src)) else {
                    return;
                };
                s
            };
            let _ = self.send_ip(reply_src, IpAddr::V4(src), PROTO_ICMP, &reply, now_ms);
        }
        for sock in &mut self.icmp {
            if !sock.is_v6
                && (sock.local_port == 0 || sock.local_port == id)
                && sock.remote.is_none_or(|r| r == IpAddr::V4(src))
                && sock.rx.len() < MAX_SOCKET_QUEUE
            {
                sock.rx.push_back((IpAddr::V4(src), payload.to_vec()));
            }
        }
    }

    fn ingest_icmpv6(&mut self, iface_id: usize, src: Ipv6Addr, dst: Ipv6Addr, payload: &[u8], now_ms: u64) {
        if payload.len() < 4 {
            return;
        }
        match payload[0] {
            ICMPV6_ECHO_REQUEST | ICMPV6_ECHO_REPLY => {
                let Some((ty, _code, id, seq, data)) = parse_icmpv6_echo(src, dst, payload) else {
                    return;
                };
                if ty == ICMPV6_ECHO_REQUEST {
                    let reply_src = if self.is_local_ip(IpAddr::V6(dst)) {
                        dst
                    } else if let Ok(IpAddr::V6(s)) = self.select_source_ip(None, IpAddr::V6(src)) {
                        s
                    } else {
                        return;
                    };
                    let reply = encode_icmpv6_echo(reply_src, src, ICMPV6_ECHO_REPLY, id, seq, data);
                    let _ = self.send_ip(IpAddr::V6(reply_src), IpAddr::V6(src), PROTO_ICMPV6, &reply, now_ms);
                }
                for sock in &mut self.icmp {
                    if sock.is_v6
                        && (sock.local_port == 0 || sock.local_port == id)
                        && sock.remote.is_none_or(|r| r == IpAddr::V6(src))
                        && sock.rx.len() < MAX_SOCKET_QUEUE
                    {
                        sock.rx.push_back((IpAddr::V6(src), payload.to_vec()));
                    }
                }
            }
            ICMPV6_NEIGHBOR_SOLICIT => {
                let Some((target, src_mac)) = parse_neighbor_solicit(payload) else {
                    return;
                };
                if let Some(mac) = src_mac
                    && !src.is_unspecified()
                {
                    self.flush_ndp_pending(iface_id, src, mac, now_ms);
                }
                let Some(ifc) = self.ifaces.get(iface_id) else { return };
                if ifc.has_addr(IpAddr::V6(target)) {
                    let na_dst = if src.is_unspecified() {
                        Ipv6Addr::ALL_NODES_LINK_LOCAL
                    } else {
                        src
                    };
                    let na = encode_neighbor_advert(target, na_dst, target, ifc.mac, !src.is_unspecified());
                    let ip_pkt = Ipv6Header {
                        next_header: PROTO_ICMPV6,
                        hop_limit: 255,
                        src: target,
                        dst: na_dst,
                    }
                    .encode_packet(&na);
                    let dst_mac = src_mac.unwrap_or_else(|| MacAddr::from_ipv6_multicast(na_dst));
                    let frame = EthHeader {
                        dst: dst_mac,
                        src: ifc.mac,
                        ethertype: ETHERTYPE_IPV6,
                    }
                    .encode_frame(&ip_pkt);
                    self.tx_queue.push((iface_id, frame));
                }
            }
            ICMPV6_NEIGHBOR_ADVERT => {
                if let Some((target, Some(mac))) = parse_neighbor_advert(payload) {
                    self.flush_ndp_pending(iface_id, target, mac, now_ms);
                }
            }
            ICMPV6_ROUTER_ADVERT => {
                if let Some(ra) = parse_router_advert(src, payload) {
                    if let Some(rmac) = ra.router_mac {
                        self.flush_ndp_pending(iface_id, src, rmac, now_ms);
                    }
                    self.last_ra.retain(|(id, _)| *id != iface_id);
                    self.last_ra.push((iface_id, ra));
                }
            }
            _ => {}
        }
    }

    fn flush_ndp_pending(&mut self, iface_id: usize, ip: Ipv6Addr, mac: MacAddr, now_ms: u64) {
        let queued = self.ndp.insert(ip, mac, now_ms);
        if let Some(src_mac) = self.ifaces.get(iface_id).map(|i| i.mac) {
            for (q_ifc, ip_pkt) in queued {
                let frame = EthHeader {
                    dst: mac,
                    src: src_mac,
                    ethertype: ETHERTYPE_IPV6,
                }
                .encode_frame(&ip_pkt);
                self.tx_queue.push((q_ifc, frame));
            }
        }
    }

    fn ingest_udp(&mut self, src: IpAddr, dst: IpAddr, payload: &[u8]) {
        let Some((hdr, data)) = UdpHeader::parse(src, dst, payload) else {
            return;
        };
        let src_addr = SocketAddr::new(src, hdr.src_port);
        let dst_addr = SocketAddr::new(dst, hdr.dst_port);
        for sock in &mut self.udp {
            if sock.matches(hdr.dst_port, src_addr) && sock.rx.len() < MAX_SOCKET_QUEUE {
                sock.rx.push_back(UdpDatagram {
                    src: src_addr,
                    dst: dst_addr,
                    data: data.to_vec(),
                });
            }
        }
    }
}

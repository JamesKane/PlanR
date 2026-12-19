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
    Interface, Ipv4Header, Ipv6Header, PROTO_ICMP, PROTO_ICMPV6, PROTO_TCP, PROTO_UDP, Reassembler, Route, RouteTable,
};
use crate::ndp::{
    ICMPV6_ECHO_REPLY, ICMPV6_ECHO_REQUEST, ICMPV6_NEIGHBOR_ADVERT, ICMPV6_NEIGHBOR_SOLICIT, ICMPV6_ROUTER_ADVERT,
    NdpCache, RouterAdvertInfo, encode_neighbor_advert, encode_neighbor_solicit, encode_router_solicit,
    parse_neighbor_advert, parse_neighbor_solicit, parse_router_advert,
};
use crate::tcp::{
    CubicState, DEFAULT_MSS, OUR_WSCALE, OutSegment, TCP_ACK, TCP_FIN, TCP_RST, TCP_SYN, TcpHeader, TcpSocket,
    TcpState, seq_gt, seq_le, seq_lt,
};
use crate::udp::{UdpDatagram, UdpHeader, UdpSocket};

const MAX_SOCKET_QUEUE: usize = 64;

/// `SipHash-2-4` (Aumasson and Bernstein) of `data` under `key`: the keyed
/// function behind initial sequence numbers and ephemeral ports.
fn siphash24(key: &[u8; 16], data: &[u8]) -> u64 {
    let k0 = u64::from_le_bytes(key[0..8].try_into().expect("8"));
    let k1 = u64::from_le_bytes(key[8..16].try_into().expect("8"));
    let mut v0 = k0 ^ 0x736f_6d65_7073_6575;
    let mut v1 = k1 ^ 0x646f_7261_6e64_6f6d;
    let mut v2 = k0 ^ 0x6c79_6765_6e65_7261;
    let mut v3 = k1 ^ 0x7465_6462_7974_6573;
    macro_rules! round {
        () => {
            v0 = v0.wrapping_add(v1);
            v1 = v1.rotate_left(13);
            v1 ^= v0;
            v0 = v0.rotate_left(32);
            v2 = v2.wrapping_add(v3);
            v3 = v3.rotate_left(16);
            v3 ^= v2;
            v0 = v0.wrapping_add(v3);
            v3 = v3.rotate_left(21);
            v3 ^= v0;
            v2 = v2.wrapping_add(v1);
            v1 = v1.rotate_left(17);
            v1 ^= v2;
            v2 = v2.rotate_left(32);
        };
    }
    let (words, rest) = data.as_chunks::<8>();
    for c in words {
        let m = u64::from_le_bytes(*c);
        v3 ^= m;
        round!();
        round!();
        v0 ^= m;
    }
    let mut last = (data.len() as u64) << 56;
    for (i, &b) in rest.iter().enumerate() {
        last |= u64::from(b) << (8 * i);
    }
    v3 ^= last;
    round!();
    round!();
    v0 ^= last;
    v2 ^= 0xff;
    round!();
    round!();
    round!();
    round!();
    v0 ^ v1 ^ v2 ^ v3
}

fn ip_bytes(ip: IpAddr, out: &mut Vec<u8>) {
    match ip {
        IpAddr::V4(a) => out.extend_from_slice(&a.0),
        IpAddr::V6(a) => out.extend_from_slice(&a.0),
    }
}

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
    pub tcp: Vec<TcpSocket>,
    pub last_ra: Vec<(usize, RouterAdvertInfo)>,
    tx_queue: Vec<(usize, Vec<u8>)>,
    next_ip_id: u16,
    next_ephemeral: u16,
    /// Secret for initial sequence numbers and ephemeral ports. Unseeded
    /// (all zero) it is predictable: the kernel calls `seed_secret` first.
    secret: [u8; 16],
    port_counter: u64,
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
            tcp: Vec::new(),
            last_ra: Vec::new(),
            tx_queue: Vec::new(),
            next_ip_id: 1,
            next_ephemeral: 49152,
            secret: [0; 16],
            port_counter: 0,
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

    /// Installs the secret behind initial sequence numbers and ephemeral
    /// ports. Call once with bytes from a cryptographic generator.
    pub fn seed_secret(&mut self, secret: [u8; 16]) {
        self.secret = secret;
    }

    /// Picks an unused local port from 49152..=65535 at random (RFC 6056):
    /// a sequential port is a free guess for an off-path attacker.
    pub fn alloc_ephemeral_port(&mut self) -> u16 {
        for _ in 0..64 {
            self.port_counter = self.port_counter.wrapping_add(1);
            let h = siphash24(&self.secret, &self.port_counter.to_le_bytes());
            #[allow(clippy::cast_possible_truncation)]
            let p = 49_152 + (h % 16_384) as u16;
            let used = self.tcp.iter().any(|s| s.local_port == p) || self.udp.iter().any(|s| s.local_port == p);
            if !used {
                self.next_ephemeral = p;
                return p;
            }
        }
        let p = self.next_ephemeral;
        self.next_ephemeral = if p >= 65_500 { 49_152 } else { p + 1 };
        p
    }

    /// Drains all queued outgoing `(iface_id, raw_ethernet_frame)` frames.
    pub fn take_tx_frames(&mut self) -> Vec<(usize, Vec<u8>)> {
        core::mem::take(&mut self.tx_queue)
    }

    /// Periodic maintenance (ages ARP/NDP caches, IPv4 reassembly, and TCP `RTO`/`TIME_WAIT`).
    pub fn tick(&mut self, now_ms: u64) {
        self.arp.expire(now_ms);
        self.ndp.expire(now_ms);
        self.reasm.expire(now_ms);
        self.tcp_tick(now_ms);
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
        if let Some(idx) = self.udp.iter().position(|s| s.reusable) {
            self.udp[idx] = UdpSocket::new();
            return idx;
        }
        let idx = self.udp.len();
        self.udp.push(UdpSocket::new());
        idx
    }

    pub fn open_icmp(&mut self, is_v6: bool) -> usize {
        if let Some(idx) = self.icmp.iter().position(|s| s.reusable) {
            self.icmp[idx] = IcmpSocket::new(is_v6);
            return idx;
        }
        let idx = self.icmp.len();
        self.icmp.push(IcmpSocket::new(is_v6));
        idx
    }

    fn alloc_tcp_slot(&mut self, sock: TcpSocket) -> usize {
        if let Some(idx) = self
            .tcp
            .iter()
            .position(|s| s.reusable && s.state == TcpState::Closed)
            .or_else(|| {
                self.tcp
                    .iter()
                    .position(|s| s.reusable && s.state == TcpState::TimeWait)
            })
        {
            self.tcp[idx] = sock;
            return idx;
        }
        let idx = self.tcp.len();
        self.tcp.push(sock);
        idx
    }

    pub fn open_tcp(&mut self) -> usize {
        // The real initial sequence number is chosen at connect or accept,
        // when the four-tuple is known.
        self.alloc_tcp_slot(TcpSocket::new(0))
    }

    /// Initial sequence number for a connection (RFC 6528): a clock that
    /// ticks every 4 microseconds plus a keyed hash of the four-tuple, so it
    /// cannot be guessed from another connection's.
    fn isn_for(&self, local: (IpAddr, u16), remote: (IpAddr, u16), now_ms: u64) -> u32 {
        let mut buf = Vec::with_capacity(40);
        ip_bytes(local.0, &mut buf);
        buf.extend_from_slice(&local.1.to_be_bytes());
        ip_bytes(remote.0, &mut buf);
        buf.extend_from_slice(&remote.1.to_be_bytes());
        #[allow(clippy::cast_possible_truncation)]
        let f = siphash24(&self.secret, &buf) as u32;
        #[allow(clippy::cast_possible_truncation)]
        let m = now_ms.wrapping_mul(250) as u32;
        f.wrapping_add(m)
    }

    pub fn tcp_listen(&mut self, id: usize, local_ip: Option<IpAddr>, port: u16) -> Result<(), &'static str> {
        let port = if port == 0 { self.alloc_ephemeral_port() } else { port };
        let sock = self.tcp.get_mut(id).ok_or("bad tcp socket")?;
        sock.local_ip = local_ip;
        sock.local_port = port;
        sock.state = TcpState::Listen;
        Ok(())
    }

    pub fn tcp_connect(&mut self, id: usize, dst: SocketAddr, now_ms: u64) -> Result<(), &'static str> {
        let local_port = {
            let s = self.tcp.get(id).ok_or("bad tcp socket")?;
            if s.local_port == 0 {
                self.alloc_ephemeral_port()
            } else {
                s.local_port
            }
        };
        let preferred = self.tcp.get(id).and_then(|s| s.local_ip);
        let src_ip = self.select_source_ip(preferred, dst.ip)?;
        let iss = self.isn_for((src_ip, local_port), (dst.ip, dst.port), now_ms);
        let seg = {
            let sock = self.tcp.get_mut(id).ok_or("bad tcp socket")?;
            sock.local_ip = Some(src_ip);
            sock.local_port = local_port;
            sock.remote = Some(dst);
            sock.state = TcpState::SynSent;
            sock.snd_una = iss;
            let syn_seq = iss;
            sock.snd_nxt = syn_seq.wrapping_add(1);
            sock.rto_deadline_ms = Some(now_ms.saturating_add(sock.rto_ms));
            sock.build_segment(TCP_SYN, syn_seq, &[])
        };
        if let Some(s) = seg {
            self.emit_tcp(&s, now_ms);
        }
        Ok(())
    }

    pub fn tcp_accept(&mut self, listener_id: usize) -> Option<usize> {
        self.tcp.get_mut(listener_id)?.accept_queue.pop_front()
    }

    pub fn tcp_send(&mut self, id: usize, data: &[u8], now_ms: u64) -> Result<usize, &'static str> {
        let segs = {
            let sock = self.tcp.get_mut(id).ok_or("bad tcp socket")?;
            if !matches!(sock.state, TcpState::Established | TcpState::CloseWait) {
                return Err("tcp not connected");
            }
            sock.tx_buf.extend(data);
            sock.flush_tx(now_ms)
        };
        for seg in segs {
            self.emit_tcp(&seg, now_ms);
        }
        Ok(data.len())
    }

    pub fn tcp_recv(&mut self, id: usize, out: &mut [u8]) -> Result<usize, &'static str> {
        let sock = self.tcp.get_mut(id).ok_or("bad tcp socket")?;
        let take = sock.rx_buf.len().min(out.len());
        for slot in &mut out[..take] {
            *slot = sock.rx_buf.pop_front().expect("len checked");
        }
        Ok(take)
    }

    pub fn tcp_close(&mut self, id: usize, now_ms: u64) {
        let segs = {
            let Some(sock) = self.tcp.get_mut(id) else { return };
            match sock.state {
                TcpState::Listen | TcpState::SynSent => {
                    sock.state = TcpState::Closed;
                    sock.release_buffers();
                    Vec::new()
                }
                TcpState::Established | TcpState::CloseWait => {
                    sock.tx_fin_queued = true;
                    sock.flush_tx(now_ms)
                }
                _ => Vec::new(),
            }
        };
        for seg in segs {
            self.emit_tcp(&seg, now_ms);
        }
    }

    pub fn tcp_tick(&mut self, now_ms: u64) {
        let mut to_send = Vec::new();
        for sock in &mut self.tcp {
            if let Some(tw) = sock.time_wait_deadline_ms
                && now_ms >= tw
            {
                sock.state = TcpState::Closed;
                sock.time_wait_deadline_ms = None;
                if sock.reusable {
                    sock.release_buffers();
                }
                continue;
            }
            if let Some(dl) = sock.rto_deadline_ms
                && now_ms >= dl
            {
                sock.cubic.on_timeout();
                sock.rto_ms = (sock.rto_ms * 2).min(10_000);
                sock.rto_deadline_ms = Some(now_ms.saturating_add(sock.rto_ms));
                if let Some(seg) = sock.retransmit_head(now_ms) {
                    to_send.push(seg);
                }
            }
        }
        for seg in to_send {
            self.emit_tcp(&seg, now_ms);
        }
    }

    fn emit_tcp(&mut self, seg: &OutSegment, now_ms: u64) {
        let _ = self.send_ip(seg.src, seg.dst, PROTO_TCP, &seg.payload, now_ms);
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
        // What a sender may claim: a real unicast station that is not us.
        // It is cached only when the frame is addressed to one of our
        // addresses, or when we are waiting to resolve exactly that address;
        // an unsolicited reply or broadcast about someone else is ignored,
        // so a neighbour cannot rewrite entries by announcing them.
        if arp.sender_ip.is_unspecified()
            || arp.sender_ip.is_broadcast()
            || arp.sender_ip.is_multicast()
            || arp.sender_mac.is_broadcast()
            || arp.sender_mac.is_multicast()
            || arp.sender_mac.0 == [0; 6]
            || self.is_local_ip(IpAddr::V4(arp.sender_ip))
        {
            return;
        }
        if arp.op != ARP_OP_REQUEST && arp.op != ARP_OP_REPLY {
            return;
        }
        let to_us = self
            .ifaces
            .get(iface_id)
            .is_some_and(|i| i.has_addr(IpAddr::V4(arp.target_ip)));
        let awaited = arp.op == ARP_OP_REPLY && self.arp.is_awaited(arp.sender_ip);
        if !to_us && !awaited {
            return;
        }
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

    fn ingest_ipv4(&mut self, iface_id: usize, pkt: &[u8], now_ms: u64) {
        let Some((hdr, frag)) = Ipv4Header::parse(pkt) else {
            return;
        };
        let is_dhcp_preconfig =
            hdr.proto == PROTO_UDP && self.ifaces.get(iface_id).is_some_and(|i| i.first_v4().is_none());
        if !hdr.dst.is_broadcast()
            && !hdr.dst.is_multicast()
            && !self.is_local_ip(IpAddr::V4(hdr.dst))
            && !is_dhcp_preconfig
        {
            return;
        }
        let Some(payload) = self.reasm.feed(hdr, frag, now_ms) else {
            return;
        };
        match hdr.proto {
            PROTO_ICMP => self.ingest_icmpv4(hdr.src, hdr.dst, &payload, now_ms),
            PROTO_UDP => self.ingest_udp(IpAddr::V4(hdr.src), IpAddr::V4(hdr.dst), &payload),
            PROTO_TCP => self.ingest_tcp(IpAddr::V4(hdr.src), IpAddr::V4(hdr.dst), &payload, now_ms),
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
            PROTO_TCP => self.ingest_tcp(IpAddr::V6(hdr.src), IpAddr::V6(hdr.dst), payload, now_ms),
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

    #[allow(clippy::too_many_lines)]
    fn ingest_tcp(&mut self, src: IpAddr, dst: IpAddr, payload: &[u8], now_ms: u64) {
        let Some((hdr, data)) = TcpHeader::parse(src, dst, payload) else {
            return;
        };
        let peer = SocketAddr::new(src, hdr.src_port);

        // 1. Exact 4-tuple match on an active socket.
        let exact = self.tcp.iter().position(|s| {
            s.state != TcpState::Closed
                && s.state != TcpState::Listen
                && s.local_port == hdr.dst_port
                && s.remote == Some(peer)
                && s.local_ip.is_none_or(|l| l == dst)
        });

        let Some(sock_idx) = exact else {
            if (hdr.flags & TCP_SYN) != 0 && (hdr.flags & TCP_ACK) == 0 {
                // 2. Match a listening socket and spawn a child socket.
                let Some(listener_idx) = self.tcp.iter().position(|s| {
                    s.state == TcpState::Listen
                        && s.local_port == hdr.dst_port
                        && s.local_ip.is_none_or(|l| l.is_unspecified() || l == dst)
                }) else {
                    return;
                };
                let iss = self.isn_for((dst, hdr.dst_port), (peer.ip, peer.port), now_ms);
                let mut child = TcpSocket::new(iss);
                child.local_ip = Some(dst);
                child.local_port = hdr.dst_port;
                child.remote = Some(peer);
                child.parent_listener = Some(listener_idx);
                child.rcv_nxt = hdr.seq.wrapping_add(1);
                if let Some(mss) = hdr.mss {
                    child.peer_mss = mss.clamp(536, DEFAULT_MSS);
                    child.cubic = CubicState::new(child.peer_mss);
                }
                if let Some(ws) = hdr.wscale {
                    child.wscale_enabled = true;
                    child.snd_wscale = ws;
                    child.rcv_wscale = OUR_WSCALE;
                }
                child.sack_enabled = hdr.sack_permitted;
                child.snd_wnd = u32::from(hdr.window);
                child.state = TcpState::SynReceived;
                child.snd_nxt = iss.wrapping_add(1);
                child.rto_deadline_ms = Some(now_ms.saturating_add(child.rto_ms));
                let synack = child.build_segment(TCP_SYN | TCP_ACK, iss, &[]);
                let _ = self.alloc_tcp_slot(child);
                if let Some(s) = synack {
                    self.emit_tcp(&s, now_ms);
                }
            }
            return;
        };

        let mut to_send = Vec::new();
        let mut notify_listener = None;
        {
            let sock = &mut self.tcp[sock_idx];
            if (hdr.flags & TCP_RST) != 0 {
                sock.state = TcpState::Closed;
                sock.rx_eof = true;
                sock.rto_deadline_ms = None;
                if sock.reusable {
                    sock.release_buffers();
                }
                return;
            }

            // Handle SYN-ACK on SynSent.
            if sock.state == TcpState::SynSent {
                if (hdr.flags & (TCP_SYN | TCP_ACK)) == (TCP_SYN | TCP_ACK) && hdr.ack == sock.snd_nxt {
                    sock.snd_una = hdr.ack;
                    sock.rcv_nxt = hdr.seq.wrapping_add(1);
                    if let Some(mss) = hdr.mss {
                        sock.peer_mss = mss.clamp(536, DEFAULT_MSS);
                        sock.cubic = CubicState::new(sock.peer_mss);
                    }
                    if let Some(ws) = hdr.wscale {
                        sock.wscale_enabled = true;
                        sock.snd_wscale = ws;
                        sock.rcv_wscale = OUR_WSCALE;
                    }
                    sock.sack_enabled = hdr.sack_permitted;
                    sock.snd_wnd = u32::from(hdr.window);
                    sock.state = TcpState::Established;
                    sock.rto_deadline_ms = None;
                    if let Some(ack) = sock.build_segment(TCP_ACK, sock.snd_nxt, &[]) {
                        to_send.push(ack);
                    }
                    to_send.extend(sock.flush_tx(now_ms));
                }
                // Drop to send outside borrow.
            } else {
                // Update peer window (scaled when window scaling was negotiated).
                sock.snd_wnd = if sock.wscale_enabled {
                    u32::from(hdr.window) << sock.snd_wscale
                } else {
                    u32::from(hdr.window)
                };

                // Process ACK.
                if (hdr.flags & TCP_ACK) != 0 {
                    if sock.state == TcpState::SynReceived && hdr.ack == sock.snd_nxt {
                        sock.snd_una = hdr.ack;
                        sock.state = TcpState::Established;
                        sock.rto_deadline_ms = None;
                        notify_listener = sock.parent_listener;
                    } else if seq_gt(hdr.ack, sock.snd_una) && seq_le(hdr.ack, sock.snd_nxt) {
                        let newly_acked = hdr.ack.wrapping_sub(sock.snd_una);
                        sock.snd_una = hdr.ack;
                        sock.dup_acks = 0;

                        // Drain ACKed bytes from tx_buf (excluding FIN sequence number).
                        let drain = (newly_acked as usize).min(sock.tx_buf.len());
                        for _ in 0..drain {
                            let _ = sock.tx_buf.pop_front();
                        }
                        // Prune SACK blocks now below snd_una.
                        sock.tx_sacked.retain(|&(_, r)| seq_gt(r, sock.snd_una));
                        // Update RTT (Karn's algorithm) & CUBIC cwnd.
                        if let Some((sample_seq, sent_ms)) = sock.rtt_sample_seq
                            && seq_le(sample_seq, hdr.ack)
                        {
                            sock.update_rtt(now_ms.saturating_sub(sent_ms));
                            sock.rtt_sample_seq = None;
                        }
                        sock.cubic.on_ack(newly_acked, now_ms);

                        if sock.snd_una == sock.snd_nxt {
                            sock.rto_deadline_ms = None;
                            match sock.state {
                                TcpState::FinWait1 => sock.state = TcpState::FinWait2,
                                TcpState::Closing => {
                                    sock.state = TcpState::TimeWait;
                                    sock.time_wait_deadline_ms = Some(now_ms + 2_000);
                                }
                                TcpState::LastAck => sock.state = TcpState::Closed,
                                _ => {}
                            }
                            if sock.reusable {
                                sock.release_buffers();
                            }
                        } else {
                            sock.rto_deadline_ms = Some(now_ms.saturating_add(sock.rto_ms));
                        }
                    } else if hdr.ack == sock.snd_una && seq_lt(sock.snd_una, sock.snd_nxt) && data.is_empty() {
                        // Duplicate ACK / SACK feedback.
                        for &(l, r) in &hdr.sack_blocks {
                            if seq_gt(r, sock.snd_una) && !sock.tx_sacked.contains(&(l, r)) {
                                sock.tx_sacked.push((l, r));
                            }
                        }
                        sock.dup_acks = sock.dup_acks.saturating_add(1);
                        if sock.dup_acks == 3 {
                            sock.cubic.on_loss();
                            if let Some(seg) = sock.retransmit_head(now_ms) {
                                to_send.push(seg);
                            }
                        }
                    }
                }

                // Ingest payload & out-of-order reassembly.
                let mut need_ack = false;
                if !data.is_empty()
                    && matches!(
                        sock.state,
                        TcpState::Established | TcpState::FinWait1 | TcpState::FinWait2
                    )
                {
                    sock.ingest_data(hdr.seq, data);
                    need_ack = true;
                }

                // Process FIN when in sequence.
                #[allow(clippy::cast_possible_truncation)]
                let fin_seq = hdr.seq.wrapping_add(data.len() as u32);
                if (hdr.flags & TCP_FIN) != 0 && fin_seq == sock.rcv_nxt {
                    sock.rcv_nxt = sock.rcv_nxt.wrapping_add(1);
                    sock.rx_eof = true;
                    need_ack = true;
                    match sock.state {
                        TcpState::Established => sock.state = TcpState::CloseWait,
                        TcpState::FinWait1 => sock.state = TcpState::Closing,
                        TcpState::FinWait2 => {
                            sock.state = TcpState::TimeWait;
                            sock.time_wait_deadline_ms = Some(now_ms + 2_000);
                            if sock.reusable {
                                sock.release_buffers();
                            }
                        }
                        _ => {}
                    }
                }

                let tx_segs = sock.flush_tx(now_ms);
                if !tx_segs.is_empty() {
                    to_send.extend(tx_segs);
                } else if need_ack && let Some(ack) = sock.build_segment(TCP_ACK, sock.snd_nxt, &[]) {
                    to_send.push(ack);
                }
            }
        }
        if let Some(lidx) = notify_listener
            && let Some(listener) = self.tcp.get_mut(lidx)
            && !listener.accept_queue.contains(&sock_idx)
        {
            listener.accept_queue.push_back(sock_idx);
        }
        for seg in to_send {
            self.emit_tcp(&seg, now_ms);
        }
    }
}

#[cfg(test)]
mod isn_tests {
    #![allow(clippy::cast_possible_truncation)]
    use super::*;

    #[test]
    fn siphash24_matches_the_reference_vectors() {
        let key: [u8; 16] = core::array::from_fn(|i| i as u8);
        assert_eq!(siphash24(&key, &[]), 0x726f_db47_dd0e_0e31);
        let data: [u8; 15] = core::array::from_fn(|i| i as u8);
        assert_eq!(siphash24(&key, &data), 0xa129_ca61_49be_45e5);
    }

    #[test]
    fn sequence_numbers_and_ports_are_not_guessable() {
        let mut a = NetStack::new();
        a.seed_secret([7; 16]);
        let mut b = NetStack::new();
        b.seed_secret([9; 16]);
        let local = (IpAddr::V4(Ipv4Addr([10, 0, 0, 2])), 50_000);
        let r1 = (IpAddr::V4(Ipv4Addr([10, 0, 0, 1])), 80);
        let r2 = (IpAddr::V4(Ipv4Addr([10, 0, 0, 1])), 81);
        // Same tuple and time: same number (retransmitted SYNs agree). A
        // different tuple or secret gives an unrelated one.
        assert_eq!(a.isn_for(local, r1, 5), a.isn_for(local, r1, 5));
        assert_ne!(a.isn_for(local, r1, 5), a.isn_for(local, r2, 5));
        assert_ne!(a.isn_for(local, r1, 5), b.isn_for(local, r1, 5));
        // The clock term advances by 250 per millisecond.
        assert_eq!(a.isn_for(local, r1, 6).wrapping_sub(a.isn_for(local, r1, 5)), 250);
        // Ephemeral ports are in range, distinct and not sequential.
        let ports: Vec<u16> = (0..32).map(|_| a.alloc_ephemeral_port()).collect();
        assert!(ports.iter().all(|&p| p >= 49_152));
        let sequential = ports.windows(2).filter(|w| w[1] == w[0].wrapping_add(1)).count();
        assert!(sequential < 4, "ports look sequential: {ports:?}");
    }
}

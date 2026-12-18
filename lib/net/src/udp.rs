//! `UDPv4` & `UDPv6` (RFC 768) packet codec and Plan 9 `/net/udp` socket state.

use alloc::collections::VecDeque;
use alloc::vec::Vec;

use crate::addr::{IpAddr, SocketAddr};
use crate::checksum::transport_checksum;
use crate::ip::PROTO_UDP;

/// Parsed UDP header.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct UdpHeader {
    pub src_port: u16,
    pub dst_port: u16,
    pub len: u16,
}

impl UdpHeader {
    pub const LEN: usize = 8;

    #[must_use]
    pub fn parse(src: IpAddr, dst: IpAddr, pkt: &[u8]) -> Option<(Self, &[u8])> {
        if pkt.len() < Self::LEN {
            return None;
        }
        let len = usize::from(u16::from_be_bytes([pkt[4], pkt[5]]));
        if len < Self::LEN || len > pkt.len() {
            return None;
        }
        let csum = u16::from_be_bytes([pkt[6], pkt[7]]);
        // RFC 768: checksum 0 is allowed for IPv4 (no checksum), forbidden for IPv6 (RFC 8200 §8.1).
        if dst.is_v6() && csum == 0 {
            return None;
        }
        if csum != 0 && transport_checksum(src, dst, PROTO_UDP, &pkt[..len]) != 0 {
            return None;
        }
        Some((
            Self {
                src_port: u16::from_be_bytes([pkt[0], pkt[1]]),
                dst_port: u16::from_be_bytes([pkt[2], pkt[3]]),
                #[allow(clippy::cast_possible_truncation)]
                len: len as u16,
            },
            &pkt[Self::LEN..len],
        ))
    }

    #[must_use]
    pub fn encode(src: IpAddr, dst: IpAddr, src_port: u16, dst_port: u16, payload: &[u8]) -> Vec<u8> {
        let len = Self::LEN + payload.len();
        let mut out = Vec::with_capacity(len);
        out.extend_from_slice(&src_port.to_be_bytes());
        out.extend_from_slice(&dst_port.to_be_bytes());
        #[allow(clippy::cast_possible_truncation)]
        out.extend_from_slice(&(len as u16).to_be_bytes());
        out.extend_from_slice(&[0, 0]);
        out.extend_from_slice(payload);
        let csum = transport_checksum(src, dst, PROTO_UDP, &out);
        let csum = if csum == 0 { 0xffff } else { csum };
        out[6..8].copy_from_slice(&csum.to_be_bytes());
        out
    }
}

/// One received UDP datagram.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UdpDatagram {
    pub src: SocketAddr,
    pub dst: SocketAddr,
    pub data: Vec<u8>,
}

/// One Plan 9 `/net/udp/N` conversation.
#[derive(Debug, Clone)]
pub struct UdpSocket {
    pub local_ip: Option<IpAddr>,
    pub local_port: u16,
    pub remote: Option<SocketAddr>,
    /// Plan 9 `headers` mode: prefixes each read/write with a 52-byte `Udphdr`.
    pub headers: bool,
    pub rx: VecDeque<UdpDatagram>,
    pub reusable: bool,
}

impl UdpSocket {
    #[must_use]
    pub const fn new() -> Self {
        Self {
            local_ip: None,
            local_port: 0,
            remote: None,
            headers: false,
            rx: VecDeque::new(),
            reusable: false,
        }
    }

    pub fn release(&mut self) {
        self.local_ip = None;
        self.local_port = 0;
        self.remote = None;
        self.headers = false;
        self.rx = VecDeque::new();
        self.reusable = true;
    }

    #[must_use]
    pub fn matches(&self, dst_port: u16, src: SocketAddr) -> bool {
        if self.local_port == 0 || self.local_port != dst_port {
            return false;
        }
        if let Some(rem) = self.remote
            && rem != src
        {
            return false;
        }
        true
    }
}

impl Default for UdpSocket {
    fn default() -> Self {
        Self::new()
    }
}

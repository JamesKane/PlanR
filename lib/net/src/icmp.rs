//! `ICMPv4` (RFC 792) and `ICMPv6` (RFC 4443) Echo support and socket queues.

use alloc::collections::VecDeque;
use alloc::vec::Vec;

use crate::addr::{IpAddr, Ipv6Addr};
use crate::checksum::{internet_checksum, transport_checksum};
use crate::ip::PROTO_ICMPV6;
use crate::ndp::{ICMPV6_ECHO_REPLY, ICMPV6_ECHO_REQUEST};

pub const ICMPV4_ECHO_REPLY: u8 = 0;
pub const ICMPV4_ECHO_REQUEST: u8 = 8;

/// Encodes an `ICMPv4` Echo Request or Reply.
#[must_use]
pub fn encode_icmpv4_echo(ty: u8, id: u16, seq: u16, data: &[u8]) -> Vec<u8> {
    let mut msg = Vec::with_capacity(8 + data.len());
    msg.push(ty);
    msg.push(0);
    msg.extend_from_slice(&[0, 0]);
    msg.extend_from_slice(&id.to_be_bytes());
    msg.extend_from_slice(&seq.to_be_bytes());
    msg.extend_from_slice(data);
    let csum = internet_checksum(&msg);
    msg[2..4].copy_from_slice(&csum.to_be_bytes());
    msg
}

/// Encodes an `ICMPv6` Echo Request or Reply (with IPv6 pseudo-header checksum).
#[must_use]
pub fn encode_icmpv6_echo(src: Ipv6Addr, dst: Ipv6Addr, ty: u8, id: u16, seq: u16, data: &[u8]) -> Vec<u8> {
    let mut msg = Vec::with_capacity(8 + data.len());
    msg.push(ty);
    msg.push(0);
    msg.extend_from_slice(&[0, 0]);
    msg.extend_from_slice(&id.to_be_bytes());
    msg.extend_from_slice(&seq.to_be_bytes());
    msg.extend_from_slice(data);
    let csum = transport_checksum(IpAddr::V6(src), IpAddr::V6(dst), PROTO_ICMPV6, &msg);
    msg[2..4].copy_from_slice(&csum.to_be_bytes());
    msg
}

/// Verifies checksum and returns `(type, code, id, seq, payload)` for `ICMPv4`.
#[must_use]
pub fn parse_icmpv4(msg: &[u8]) -> Option<(u8, u8, u16, u16, &[u8])> {
    if msg.len() < 8 || internet_checksum(msg) != 0 {
        return None;
    }
    Some((
        msg[0],
        msg[1],
        u16::from_be_bytes([msg[4], msg[5]]),
        u16::from_be_bytes([msg[6], msg[7]]),
        &msg[8..],
    ))
}

/// Verifies checksum and returns `(type, code, id, seq, payload)` for `ICMPv6` Echo.
#[must_use]
pub fn parse_icmpv6_echo(src: Ipv6Addr, dst: Ipv6Addr, msg: &[u8]) -> Option<(u8, u8, u16, u16, &[u8])> {
    if msg.len() < 8 {
        return None;
    }
    if transport_checksum(IpAddr::V6(src), IpAddr::V6(dst), PROTO_ICMPV6, msg) != 0 {
        return None;
    }
    if msg[0] != ICMPV6_ECHO_REQUEST && msg[0] != ICMPV6_ECHO_REPLY {
        return None;
    }
    Some((
        msg[0],
        msg[1],
        u16::from_be_bytes([msg[4], msg[5]]),
        u16::from_be_bytes([msg[6], msg[7]]),
        &msg[8..],
    ))
}

/// One Plan 9 `/net/icmp/N` or `/net/icmpv6/N` conversation.
#[derive(Debug, Clone)]
pub struct IcmpSocket {
    pub is_v6: bool,
    pub local_port: u16,
    pub remote: Option<IpAddr>,
    pub rx: VecDeque<(IpAddr, Vec<u8>)>,
    pub reusable: bool,
}

impl IcmpSocket {
    #[must_use]
    pub const fn new(is_v6: bool) -> Self {
        Self {
            is_v6,
            local_port: 0,
            remote: None,
            rx: VecDeque::new(),
            reusable: false,
        }
    }

    pub fn release(&mut self) {
        self.local_port = 0;
        self.remote = None;
        self.rx = VecDeque::new();
        self.reusable = true;
    }
}

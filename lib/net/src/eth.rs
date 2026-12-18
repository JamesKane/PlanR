//! Ethernet II framing (RFC 894).

use alloc::vec::Vec;

use crate::addr::MacAddr;

pub const ETHERTYPE_IPV4: u16 = 0x0800;
pub const ETHERTYPE_ARP: u16 = 0x0806;
pub const ETHERTYPE_IPV6: u16 = 0x86dd;

/// Parsed Ethernet II header.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct EthHeader {
    pub dst: MacAddr,
    pub src: MacAddr,
    pub ethertype: u16,
}

impl EthHeader {
    pub const LEN: usize = 14;

    #[must_use]
    pub fn parse(frame: &[u8]) -> Option<(Self, &[u8])> {
        if frame.len() < Self::LEN {
            return None;
        }
        let dst = MacAddr(frame[0..6].try_into().ok()?);
        let src = MacAddr(frame[6..12].try_into().ok()?);
        let ethertype = u16::from_be_bytes([frame[12], frame[13]]);
        Some((Self { dst, src, ethertype }, &frame[Self::LEN..]))
    }

    #[must_use]
    pub fn encode_frame(self, payload: &[u8]) -> Vec<u8> {
        let mut out = Vec::with_capacity((Self::LEN + payload.len()).max(60));
        out.extend_from_slice(&self.dst.0);
        out.extend_from_slice(&self.src.0);
        out.extend_from_slice(&self.ethertype.to_be_bytes());
        out.extend_from_slice(payload);
        out
    }
}

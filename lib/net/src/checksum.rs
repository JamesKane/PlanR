//! RFC 1071 Internet checksum helpers for IPv4, ICMP, `ICMPv6`, UDP, and TCP.

use crate::addr::IpAddr;

/// Accumulates big-endian 16-bit words from `data` into `sum`.
#[must_use]
pub fn checksum_add(mut sum: u32, data: &[u8]) -> u32 {
    let (chunks, rem) = data.as_chunks::<2>();
    for c in chunks {
        sum += u32::from(u16::from_be_bytes(*c));
    }
    if let [last] = rem {
        sum += u32::from(u16::from_be_bytes([*last, 0]));
    }
    sum
}

/// Folds carries and returns the one's-complement 16-bit Internet checksum.
#[must_use]
pub fn checksum_finish(mut sum: u32) -> u16 {
    while (sum >> 16) != 0 {
        sum = (sum & 0xffff) + (sum >> 16);
    }
    #[allow(clippy::cast_possible_truncation)]
    !(sum as u16)
}

/// One-shot RFC 1071 checksum over `data`.
#[must_use]
pub fn internet_checksum(data: &[u8]) -> u16 {
    checksum_finish(checksum_add(0, data))
}

/// Accumulates the IPv4 or IPv6 transport pseudo-header into a checksum accumulator.
#[must_use]
pub fn pseudo_header_sum(src: IpAddr, dst: IpAddr, proto: u8, payload_len: usize) -> u32 {
    let mut sum = 0u32;
    match (src, dst) {
        (IpAddr::V4(s), IpAddr::V4(d)) => {
            sum = checksum_add(sum, &s.0);
            sum = checksum_add(sum, &d.0);
            sum += u32::from(proto);
            #[allow(clippy::cast_possible_truncation)]
            {
                sum += u32::from(payload_len as u16);
            }
        }
        (IpAddr::V6(s), IpAddr::V6(d)) => {
            sum = checksum_add(sum, &s.0);
            sum = checksum_add(sum, &d.0);
            #[allow(clippy::cast_possible_truncation)]
            let len32 = payload_len as u32;
            sum = checksum_add(sum, &len32.to_be_bytes());
            sum += u32::from(proto);
        }
        _ => {}
    }
    sum
}

/// Computes transport checksum (TCP/UDP/`ICMPv6`) over pseudo-header + `payload`.
#[must_use]
pub fn transport_checksum(src: IpAddr, dst: IpAddr, proto: u8, payload: &[u8]) -> u16 {
    let sum = pseudo_header_sum(src, dst, proto, payload.len());
    checksum_finish(checksum_add(sum, payload))
}

//! Network address types (`MacAddr`, `Ipv4Addr`, `Ipv6Addr`, `IpAddr`, `IpCidr`, `SocketAddr`).

use alloc::vec::Vec;
use core::fmt;
use core::str::FromStr;

/// 6-byte Ethernet MAC address.
#[derive(Clone, Copy, PartialEq, Eq, Hash, Default)]
pub struct MacAddr(pub [u8; 6]);

impl MacAddr {
    pub const ZERO: Self = Self([0; 6]);
    pub const BROADCAST: Self = Self([0xff; 6]);

    #[must_use]
    pub const fn is_broadcast(self) -> bool {
        matches!(self.0, [0xff, 0xff, 0xff, 0xff, 0xff, 0xff])
    }

    #[must_use]
    pub const fn is_multicast(self) -> bool {
        (self.0[0] & 1) != 0
    }

    /// Derives the IPv6 multicast Ethernet MAC `33:33:xx:xx:xx:xx` (RFC 2464).
    #[must_use]
    pub const fn from_ipv6_multicast(ip: Ipv6Addr) -> Self {
        Self([0x33, 0x33, ip.0[12], ip.0[13], ip.0[14], ip.0[15]])
    }

    /// Derives the EUI-64 link-local IPv6 address `fe80::...` for this MAC (RFC 4291).
    #[must_use]
    pub const fn eui64_link_local(self) -> Ipv6Addr {
        Ipv6Addr([
            0xfe,
            0x80,
            0,
            0,
            0,
            0,
            0,
            0,
            self.0[0] ^ 0x02,
            self.0[1],
            self.0[2],
            0xff,
            0xfe,
            self.0[3],
            self.0[4],
            self.0[5],
        ])
    }
}

impl fmt::Display for MacAddr {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "{:02x}:{:02x}:{:02x}:{:02x}:{:02x}:{:02x}",
            self.0[0], self.0[1], self.0[2], self.0[3], self.0[4], self.0[5]
        )
    }
}

impl fmt::Debug for MacAddr {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Display::fmt(self, f)
    }
}

/// 4-byte IPv4 address.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Default)]
pub struct Ipv4Addr(pub [u8; 4]);

impl Ipv4Addr {
    pub const UNSPECIFIED: Self = Self([0, 0, 0, 0]);
    pub const LOOPBACK: Self = Self([127, 0, 0, 1]);
    pub const BROADCAST: Self = Self([255, 255, 255, 255]);

    #[must_use]
    pub const fn new(a: u8, b: u8, c: u8, d: u8) -> Self {
        Self([a, b, c, d])
    }

    #[must_use]
    pub const fn to_u32(self) -> u32 {
        u32::from_be_bytes(self.0)
    }

    #[must_use]
    pub const fn from_u32(v: u32) -> Self {
        Self(v.to_be_bytes())
    }

    #[must_use]
    pub const fn is_unspecified(self) -> bool {
        self.to_u32() == 0
    }

    #[must_use]
    pub const fn is_loopback(self) -> bool {
        self.0[0] == 127
    }

    #[must_use]
    pub const fn is_broadcast(self) -> bool {
        self.to_u32() == u32::MAX
    }

    #[must_use]
    pub const fn is_multicast(self) -> bool {
        self.0[0] >= 224 && self.0[0] <= 239
    }

    /// Converts an IPv4 dotted mask (e.g. `255.255.255.0`) to a CIDR prefix length (`24`).
    #[must_use]
    pub const fn mask_to_prefix(self) -> Option<u8> {
        let v = self.to_u32();
        let ones = v.leading_ones();
        let expected = if ones == 0 { 0 } else { u32::MAX.wrapping_shl(32 - ones) };
        if v == expected {
            #[allow(clippy::cast_possible_truncation)]
            Some(ones as u8)
        } else {
            None
        }
    }

    /// Converts a CIDR prefix length (`0..=32`) to an IPv4 netmask.
    #[must_use]
    pub const fn prefix_to_mask(prefix: u8) -> Self {
        if prefix == 0 {
            Self::UNSPECIFIED
        } else if prefix >= 32 {
            Self::BROADCAST
        } else {
            Self::from_u32(u32::MAX << (32 - prefix))
        }
    }
}

impl FromStr for Ipv4Addr {
    type Err = ();

    fn from_str(s: &str) -> Result<Self, ()> {
        let mut parts = s.split('.');
        let mut out = [0u8; 4];
        for slot in &mut out {
            let p = parts.next().ok_or(())?;
            *slot = p.parse::<u8>().map_err(|_| ())?;
        }
        if parts.next().is_some() {
            return Err(());
        }
        Ok(Self(out))
    }
}

impl fmt::Display for Ipv4Addr {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}.{}.{}.{}", self.0[0], self.0[1], self.0[2], self.0[3])
    }
}

impl fmt::Debug for Ipv4Addr {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Display::fmt(self, f)
    }
}

/// 16-byte IPv6 address.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Default)]
pub struct Ipv6Addr(pub [u8; 16]);

impl Ipv6Addr {
    pub const UNSPECIFIED: Self = Self([0; 16]);
    pub const LOOPBACK: Self = Self([0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 1]);
    pub const ALL_NODES_LINK_LOCAL: Self = Self([0xff, 0x02, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 1]);
    pub const ALL_ROUTERS_LINK_LOCAL: Self = Self([0xff, 0x02, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 2]);

    #[must_use]
    pub const fn to_u128(self) -> u128 {
        u128::from_be_bytes(self.0)
    }

    #[must_use]
    pub const fn from_u128(v: u128) -> Self {
        Self(v.to_be_bytes())
    }

    #[must_use]
    pub const fn segments(self) -> [u16; 8] {
        [
            u16::from_be_bytes([self.0[0], self.0[1]]),
            u16::from_be_bytes([self.0[2], self.0[3]]),
            u16::from_be_bytes([self.0[4], self.0[5]]),
            u16::from_be_bytes([self.0[6], self.0[7]]),
            u16::from_be_bytes([self.0[8], self.0[9]]),
            u16::from_be_bytes([self.0[10], self.0[11]]),
            u16::from_be_bytes([self.0[12], self.0[13]]),
            u16::from_be_bytes([self.0[14], self.0[15]]),
        ]
    }

    #[must_use]
    pub const fn is_unspecified(self) -> bool {
        self.to_u128() == 0
    }

    #[must_use]
    pub const fn is_loopback(self) -> bool {
        self.to_u128() == 1
    }

    #[must_use]
    pub const fn is_multicast(self) -> bool {
        self.0[0] == 0xff
    }

    #[must_use]
    pub const fn is_link_local(self) -> bool {
        self.0[0] == 0xfe && (self.0[1] & 0xc0) == 0x80
    }

    /// Solicited-node multicast address `ff02::1:ffXX:XXXX` (RFC 4291 §2.7.1).
    #[must_use]
    pub const fn solicited_node_multicast(self) -> Self {
        Self([
            0xff, 0x02, 0, 0, 0, 0, 0, 0, 0, 0, 0, 1, 0xff, self.0[13], self.0[14], self.0[15],
        ])
    }

    /// Forms a SLAAC IPv6 address from a `/64` prefix and an Ethernet MAC (EUI-64).
    #[must_use]
    pub const fn from_slaac_prefix(prefix: Self, mac: MacAddr) -> Self {
        Self([
            prefix.0[0],
            prefix.0[1],
            prefix.0[2],
            prefix.0[3],
            prefix.0[4],
            prefix.0[5],
            prefix.0[6],
            prefix.0[7],
            mac.0[0] ^ 0x02,
            mac.0[1],
            mac.0[2],
            0xff,
            0xfe,
            mac.0[3],
            mac.0[4],
            mac.0[5],
        ])
    }
}

impl FromStr for Ipv6Addr {
    type Err = ();

    fn from_str(s: &str) -> Result<Self, ()> {
        let mut segs = [0u16; 8];
        if let Some((head, tail)) = s.split_once("::") {
            if tail.contains("::") {
                return Err(());
            }
            let h_parts: Vec<u16> = if head.is_empty() {
                Vec::new()
            } else {
                head.split(':')
                    .map(|p| u16::from_str_radix(p, 16).map_err(|_| ()))
                    .collect::<Result<_, _>>()?
            };
            let t_parts: Vec<u16> = if tail.is_empty() {
                Vec::new()
            } else {
                tail.split(':')
                    .map(|p| u16::from_str_radix(p, 16).map_err(|_| ()))
                    .collect::<Result<_, _>>()?
            };
            if h_parts.len() + t_parts.len() > 7 {
                return Err(());
            }
            for (i, &v) in h_parts.iter().enumerate() {
                segs[i] = v;
            }
            let start = 8 - t_parts.len();
            for (i, &v) in t_parts.iter().enumerate() {
                segs[start + i] = v;
            }
        } else {
            let parts: Vec<u16> = s
                .split(':')
                .map(|p| u16::from_str_radix(p, 16).map_err(|_| ()))
                .collect::<Result<_, _>>()?;
            if parts.len() != 8 {
                return Err(());
            }
            segs.copy_from_slice(&parts);
        }
        let mut bytes = [0u8; 16];
        for (i, seg) in segs.iter().enumerate() {
            bytes[i * 2..i * 2 + 2].copy_from_slice(&seg.to_be_bytes());
        }
        Ok(Self(bytes))
    }
}

impl fmt::Display for Ipv6Addr {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let segs = self.segments();
        // Find longest run of zeroes >= 2 for RFC 5952 `::` compression.
        let (mut best_start, mut best_len) = (8usize, 0usize);
        let mut i = 0;
        while i < 8 {
            if segs[i] == 0 {
                let start = i;
                while i < 8 && segs[i] == 0 {
                    i += 1;
                }
                let len = i - start;
                if len >= 2 && len > best_len {
                    best_start = start;
                    best_len = len;
                }
            } else {
                i += 1;
            }
        }
        let mut idx = 0;
        while idx < 8 {
            if idx == best_start {
                f.write_str("::")?;
                idx += best_len;
                continue;
            }
            if idx > 0 && idx != best_start + best_len {
                f.write_str(":")?;
            }
            write!(f, "{:x}", segs[idx])?;
            idx += 1;
        }
        Ok(())
    }
}

impl fmt::Debug for Ipv6Addr {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Display::fmt(self, f)
    }
}

/// Dual-stack IPv4 or IPv6 address.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum IpAddr {
    V4(Ipv4Addr),
    V6(Ipv6Addr),
}

impl IpAddr {
    #[must_use]
    pub const fn is_v4(self) -> bool {
        matches!(self, Self::V4(_))
    }

    #[must_use]
    pub const fn is_v6(self) -> bool {
        matches!(self, Self::V6(_))
    }

    #[must_use]
    pub const fn is_unspecified(self) -> bool {
        match self {
            Self::V4(v) => v.is_unspecified(),
            Self::V6(v) => v.is_unspecified(),
        }
    }

    #[must_use]
    pub const fn is_loopback(self) -> bool {
        match self {
            Self::V4(v) => v.is_loopback(),
            Self::V6(v) => v.is_loopback(),
        }
    }
}

impl FromStr for IpAddr {
    type Err = ();

    fn from_str(s: &str) -> Result<Self, ()> {
        if s.contains(':') {
            s.parse::<Ipv6Addr>().map(Self::V6)
        } else {
            s.parse::<Ipv4Addr>().map(Self::V4)
        }
    }
}

impl fmt::Display for IpAddr {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::V4(v) => fmt::Display::fmt(v, f),
            Self::V6(v) => fmt::Display::fmt(v, f),
        }
    }
}

impl fmt::Debug for IpAddr {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Display::fmt(self, f)
    }
}

/// IP address with prefix length (CIDR).
#[derive(Clone, Copy, PartialEq, Eq, Hash)]
pub struct IpCidr {
    pub addr: IpAddr,
    pub prefix: u8,
}

impl IpCidr {
    #[must_use]
    pub const fn v4(addr: Ipv4Addr, prefix: u8) -> Self {
        Self {
            addr: IpAddr::V4(addr),
            prefix,
        }
    }

    #[must_use]
    pub const fn v6(addr: Ipv6Addr, prefix: u8) -> Self {
        Self {
            addr: IpAddr::V6(addr),
            prefix,
        }
    }

    #[must_use]
    pub const fn contains(self, ip: IpAddr) -> bool {
        match (self.addr, ip) {
            (IpAddr::V4(a), IpAddr::V4(b)) => {
                if self.prefix == 0 {
                    true
                } else if self.prefix >= 32 {
                    a.to_u32() == b.to_u32()
                } else {
                    let mask = u32::MAX << (32 - self.prefix);
                    (a.to_u32() & mask) == (b.to_u32() & mask)
                }
            }
            (IpAddr::V6(a), IpAddr::V6(b)) => {
                if self.prefix == 0 {
                    true
                } else if self.prefix >= 128 {
                    a.to_u128() == b.to_u128()
                } else {
                    let mask = u128::MAX << (128 - self.prefix);
                    (a.to_u128() & mask) == (b.to_u128() & mask)
                }
            }
            _ => false,
        }
    }

    /// Network address with host bits cleared.
    #[must_use]
    pub const fn network(self) -> IpAddr {
        match self.addr {
            IpAddr::V4(a) => {
                let mask = Ipv4Addr::prefix_to_mask(self.prefix).to_u32();
                IpAddr::V4(Ipv4Addr::from_u32(a.to_u32() & mask))
            }
            IpAddr::V6(a) => {
                let mask = if self.prefix == 0 {
                    0
                } else if self.prefix >= 128 {
                    u128::MAX
                } else {
                    u128::MAX << (128 - self.prefix)
                };
                IpAddr::V6(Ipv6Addr::from_u128(a.to_u128() & mask))
            }
        }
    }
}

impl fmt::Display for IpCidr {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}/{}", self.addr, self.prefix)
    }
}

impl fmt::Debug for IpCidr {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Display::fmt(self, f)
    }
}

/// Transport endpoint (`ip!port` in Plan 9 notation).
#[derive(Clone, Copy, PartialEq, Eq, Hash)]
pub struct SocketAddr {
    pub ip: IpAddr,
    pub port: u16,
}

impl SocketAddr {
    #[must_use]
    pub const fn new(ip: IpAddr, port: u16) -> Self {
        Self { ip, port }
    }
}

impl fmt::Display for SocketAddr {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}!{}", self.ip, self.port)
    }
}

impl fmt::Debug for SocketAddr {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Display::fmt(self, f)
    }
}

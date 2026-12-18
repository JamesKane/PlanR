//! `lib/net`: Plan R's pure-Rust `#![no_std]` dual-stack IPv4/IPv6 network stack.
//!
//! Host-testable with zero kernel coupling; wrapped by kernel `#I` (`devip`).

#![cfg_attr(not(test), no_std)]
#![forbid(unsafe_code)]

extern crate alloc;

pub mod addr;
pub mod arp;
pub mod checksum;
pub mod eth;
pub mod icmp;
pub mod ip;
pub mod ndp;
pub mod stack;
pub mod udp;

pub use addr::{IpAddr, IpCidr, Ipv4Addr, Ipv6Addr, MacAddr, SocketAddr};
pub use stack::NetStack;

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ip::{Ipv4Header, PROTO_UDP, Route};

    fn pump_wire(a: &mut NetStack, ifc_a: usize, b: &mut NetStack, ifc_b: usize, now_ms: u64) {
        for _ in 0..8 {
            let fa = a.take_tx_frames();
            let fb = b.take_tx_frames();
            if fa.is_empty() && fb.is_empty() {
                break;
            }
            for (_, frame) in fa {
                b.ingest_frame(ifc_b, &frame, now_ms);
            }
            for (_, frame) in fb {
                a.ingest_frame(ifc_a, &frame, now_ms);
            }
        }
    }

    #[test]
    fn address_parsing_and_formatting() {
        let v4: Ipv4Addr = "10.0.2.15".parse().unwrap();
        assert_eq!(format!("{v4}"), "10.0.2.15");
        assert_eq!(Ipv4Addr::new(255, 255, 255, 0).mask_to_prefix(), Some(24));
        assert_eq!(Ipv4Addr::prefix_to_mask(24), Ipv4Addr::new(255, 255, 255, 0));

        let v6: Ipv6Addr = "2001:db8::1".parse().unwrap();
        assert_eq!(format!("{v6}"), "2001:db8::1");
        assert_eq!("::1".parse::<Ipv6Addr>().unwrap(), Ipv6Addr::LOOPBACK);
        assert_eq!(format!("{}", Ipv6Addr::LOOPBACK), "::1");

        let cidr = IpCidr::v4(Ipv4Addr::new(192, 168, 1, 10), 24);
        assert!(cidr.contains(IpAddr::V4(Ipv4Addr::new(192, 168, 1, 99))));
        assert!(!cidr.contains(IpAddr::V4(Ipv4Addr::new(192, 168, 2, 1))));
    }

    #[test]
    fn two_node_arp_icmpv4_and_udpv4_over_wire() {
        let mut a = NetStack::new();
        let mut b = NetStack::new();
        let ia = a.add_interface("ether0", "/net/ether0", MacAddr([2, 0, 0, 0, 0, 1]), 1500, false);
        let ib = b.add_interface("ether0", "/net/ether0", MacAddr([2, 0, 0, 0, 0, 2]), 1500, false);
        let ipa = Ipv4Addr::new(10, 0, 0, 1);
        let ipb = Ipv4Addr::new(10, 0, 0, 2);
        a.add_addr(ia, IpCidr::v4(ipa, 24));
        b.add_addr(ib, IpCidr::v4(ipb, 24));

        // 1. ICMPv4 ping triggers ARP request/reply + Echo Request/Reply!
        let ping_sock = a.open_icmp(false);
        a.icmp_send_echo(ping_sock, IpAddr::V4(ipb), 7, b"ping-v4", 100)
            .unwrap();
        pump_wire(&mut a, ia, &mut b, ib, 100);
        let (from, reply) = a.icmp[ping_sock].rx.pop_front().expect("icmpv4 reply");
        assert_eq!(from, IpAddr::V4(ipb));
        assert_eq!(reply[0], icmp::ICMPV4_ECHO_REPLY);
        assert_eq!(&reply[8..], b"ping-v4");

        // 2. UDPv4 datagram larger than MTU (2500 B) tests IPv4 fragmentation & reassembly!
        let sb = b.open_udp();
        b.udp[sb].local_port = 5353;
        let sa = a.open_udp();
        let big: Vec<u8> = (0..2500usize).map(|i| u8::try_from(i % 251).unwrap()).collect();
        a.udp_send(sa, Some(SocketAddr::new(IpAddr::V4(ipb), 5353)), &big, 200)
            .unwrap();
        pump_wire(&mut a, ia, &mut b, ib, 200);
        let dgram = b.udp[sb].rx.pop_front().expect("fragmented udpv4");
        assert_eq!(dgram.src.ip, IpAddr::V4(ipa));
        assert_eq!(dgram.data, big);
    }

    #[test]
    fn two_node_ndp_icmpv6_and_udpv6_over_wire() {
        let mut a = NetStack::new();
        let mut b = NetStack::new();
        let ia = a.add_interface("ether0", "/net/ether0", MacAddr([2, 0, 0, 0, 0, 0x11]), 1500, false);
        let ib = b.add_interface("ether0", "/net/ether0", MacAddr([2, 0, 0, 0, 0, 0x22]), 1500, false);
        let ipa: Ipv6Addr = "fd00::1".parse().unwrap();
        let ipb: Ipv6Addr = "fd00::2".parse().unwrap();
        a.add_addr(ia, IpCidr::v6(ipa, 64));
        b.add_addr(ib, IpCidr::v6(ipb, 64));

        // 1. ICMPv6 ping triggers NDP Neighbor Solicitation/Advertisement + Echo Reply!
        let ping6 = a.open_icmp(true);
        a.icmp_send_echo(ping6, IpAddr::V6(ipb), 3, b"ping-v6", 100).unwrap();
        pump_wire(&mut a, ia, &mut b, ib, 100);
        let (from, reply) = a.icmp[ping6].rx.pop_front().expect("icmpv6 reply");
        assert_eq!(from, IpAddr::V6(ipb));
        assert_eq!(reply[0], ndp::ICMPV6_ECHO_REPLY);
        assert_eq!(&reply[8..], b"ping-v6");

        // 2. UDPv6 send & recv
        let sb = b.open_udp();
        b.udp[sb].local_port = 9000;
        let sa = a.open_udp();
        a.udp_send(sa, Some(SocketAddr::new(IpAddr::V6(ipb), 9000)), b"hello-v6", 200)
            .unwrap();
        pump_wire(&mut a, ia, &mut b, ib, 200);
        let dgram = b.udp[sb].rx.pop_front().expect("udpv6");
        assert_eq!(dgram.src.ip, IpAddr::V6(ipa));
        assert_eq!(dgram.data, b"hello-v6");
    }

    #[test]
    fn longest_prefix_route_and_out_of_order_ipv4_reassembly() {
        let mut s = NetStack::new();
        let i1 = s.add_interface("ether0", "/net/ether0", MacAddr([2, 0, 0, 0, 0, 3]), 1500, false);
        let i2 = s.add_interface("ether1", "/net/ether1", MacAddr([2, 0, 0, 0, 0, 4]), 1500, false);
        s.routes.add(Route {
            dest: IpCidr::v4(Ipv4Addr::UNSPECIFIED, 0),
            gateway: Some(IpAddr::V4(Ipv4Addr::new(10, 0, 0, 1))),
            iface_id: i1,
        });
        s.routes.add(Route {
            dest: IpCidr::v4(Ipv4Addr::new(10, 10, 0, 0), 16),
            gateway: Some(IpAddr::V4(Ipv4Addr::new(10, 10, 0, 1))),
            iface_id: i2,
        });
        assert_eq!(
            s.routes
                .lookup(IpAddr::V4(Ipv4Addr::new(10, 10, 5, 5)))
                .unwrap()
                .iface_id,
            i2
        );
        assert_eq!(
            s.routes.lookup(IpAddr::V4(Ipv4Addr::new(1, 1, 1, 1))).unwrap().iface_id,
            i1
        );

        // Out-of-order IPv4 reassembly check.
        let hdr = Ipv4Header {
            id: 42,
            flags_frag: 0,
            ttl: 64,
            proto: PROTO_UDP,
            src: Ipv4Addr::new(10, 0, 0, 1),
            dst: Ipv4Addr::new(10, 0, 0, 2),
        };
        let payload = vec![0xab; 100];
        let frags = hdr.encode_fragmented(&payload, 68);
        assert!(frags.len() >= 2);
        let mut reasm = ip::Reassembler::new();
        // Feed in reverse order.
        let mut done = None;
        for f in frags.iter().rev() {
            let (fh, fdata) = Ipv4Header::parse(f).unwrap();
            if let Some(pkt) = reasm.feed(fh, fdata, 10) {
                done = Some(pkt);
            }
        }
        assert_eq!(done.unwrap(), payload);
    }
}

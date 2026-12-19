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
pub mod tcp;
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
    fn arp_only_learns_what_it_asked_for_or_was_addressed() {
        use crate::arp::{ARP_OP_REPLY, ARP_OP_REQUEST, ArpPacket};
        use crate::eth::{ETHERTYPE_ARP, EthHeader};
        let me = MacAddr([2, 0, 0, 0, 0, 1]);
        let mut a = NetStack::new();
        let ia = a.add_interface("ether0", "/net/ether0", me, 1500, false);
        a.add_addr(ia, IpCidr::v4(Ipv4Addr::new(10, 0, 0, 1), 24));
        let frame = |op, smac: [u8; 6], sip: Ipv4Addr, tip: Ipv4Addr| {
            let p = ArpPacket {
                op,
                sender_mac: MacAddr(smac),
                sender_ip: sip,
                target_mac: MacAddr([0; 6]),
                target_ip: tip,
            }
            .encode();
            EthHeader {
                dst: MacAddr::BROADCAST,
                src: MacAddr(smac),
                ethertype: ETHERTYPE_ARP,
            }
            .encode_frame(&p)
        };
        let gw = Ipv4Addr::new(10, 0, 0, 254);
        let other = Ipv4Addr::new(10, 0, 0, 77);
        // An unsolicited announcement about a third party is ignored.
        a.ingest_frame(ia, &frame(ARP_OP_REPLY, [2, 9, 9, 9, 9, 9], gw, other), 1);
        assert!(a.arp.lookup(gw, 1).is_none());
        // So is one claiming our own address, a broadcast MAC or the zero address.
        a.ingest_frame(
            ia,
            &frame(
                ARP_OP_REQUEST,
                [2, 9, 9, 9, 9, 9],
                Ipv4Addr::new(10, 0, 0, 1),
                Ipv4Addr::new(10, 0, 0, 1),
            ),
            1,
        );
        a.ingest_frame(ia, &frame(ARP_OP_REQUEST, [0xff; 6], gw, Ipv4Addr::new(10, 0, 0, 1)), 1);
        a.ingest_frame(
            ia,
            &frame(
                ARP_OP_REQUEST,
                [2, 9, 9, 9, 9, 9],
                Ipv4Addr::new(0, 0, 0, 0),
                Ipv4Addr::new(10, 0, 0, 1),
            ),
            1,
        );
        assert_eq!(a.arp.snapshot().len(), 0);
        // A request addressed to us is learned.
        a.ingest_frame(
            ia,
            &frame(ARP_OP_REQUEST, [2, 7, 7, 7, 7, 7], gw, Ipv4Addr::new(10, 0, 0, 1)),
            2,
        );
        assert_eq!(a.arp.lookup(gw, 2), Some(MacAddr([2, 7, 7, 7, 7, 7])));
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

    #[test]
    fn tcp_v4_and_v6_handshake_data_and_clean_close() {
        let mut srv = NetStack::new();
        let mut cli = NetStack::new();
        let is = srv.add_interface("ether0", "/net/ether0", MacAddr([2, 0, 0, 0, 1, 1]), 1500, false);
        let ic = cli.add_interface("ether0", "/net/ether0", MacAddr([2, 0, 0, 0, 1, 2]), 1500, false);
        let s4 = Ipv4Addr::new(10, 1, 0, 1);
        let c4 = Ipv4Addr::new(10, 1, 0, 2);
        let s6: Ipv6Addr = "fd01::1".parse().unwrap();
        let c6: Ipv6Addr = "fd01::2".parse().unwrap();
        srv.add_addr(is, IpCidr::v4(s4, 24));
        cli.add_addr(ic, IpCidr::v4(c4, 24));
        srv.add_addr(is, IpCidr::v6(s6, 64));
        cli.add_addr(ic, IpCidr::v6(c6, 64));

        for (port, dst) in [(8080u16, IpAddr::V4(s4)), (8081u16, IpAddr::V6(s6))] {
            let lst = srv.open_tcp();
            srv.tcp_listen(lst, None, port).unwrap();
            let c = cli.open_tcp();
            cli.tcp_connect(c, SocketAddr::new(dst, port), 100).unwrap();
            pump_wire(&mut cli, ic, &mut srv, is, 110);

            assert_eq!(cli.tcp[c].state, tcp::TcpState::Established);
            assert!(cli.tcp[c].wscale_enabled);
            assert!(cli.tcp[c].sack_enabled);
            let accepted = srv.tcp_accept(lst).expect("accepted connection");
            assert_eq!(srv.tcp[accepted].state, tcp::TcpState::Established);

            cli.tcp_send(c, b"hello modern tcp", 120).unwrap();
            pump_wire(&mut cli, ic, &mut srv, is, 130);
            let mut buf = [0u8; 64];
            let n = srv.tcp_recv(accepted, &mut buf).unwrap();
            assert_eq!(&buf[..n], b"hello modern tcp");

            srv.tcp_send(accepted, b"ack from server", 140).unwrap();
            pump_wire(&mut cli, ic, &mut srv, is, 150);
            let n2 = cli.tcp_recv(c, &mut buf).unwrap();
            assert_eq!(&buf[..n2], b"ack from server");

            cli.tcp_close(c, 160);
            pump_wire(&mut cli, ic, &mut srv, is, 170);
            assert!(srv.tcp[accepted].rx_eof);
            srv.tcp_close(accepted, 180);
            pump_wire(&mut cli, ic, &mut srv, is, 190);
            assert_eq!(srv.tcp[accepted].state, tcp::TcpState::Closed);
            assert_eq!(cli.tcp[c].state, tcp::TcpState::TimeWait);
        }
    }

    #[test]
    fn tcp_window_scaling_sack_and_cubic_over_lossy_reordering_wire() {
        let mut srv = NetStack::new();
        let mut cli = NetStack::new();
        let is = srv.add_interface("ether0", "/net/ether0", MacAddr([2, 0, 0, 0, 2, 1]), 1500, false);
        let ic = cli.add_interface("ether0", "/net/ether0", MacAddr([2, 0, 0, 0, 2, 2]), 1500, false);
        let s4 = Ipv4Addr::new(10, 2, 0, 1);
        let c4 = Ipv4Addr::new(10, 2, 0, 2);
        srv.add_addr(is, IpCidr::v4(s4, 24));
        cli.add_addr(ic, IpCidr::v4(c4, 24));

        let lst = srv.open_tcp();
        srv.tcp_listen(lst, None, 9999).unwrap();
        let c = cli.open_tcp();
        cli.tcp_connect(c, SocketAddr::new(IpAddr::V4(s4), 9999), 0).unwrap();
        pump_wire(&mut cli, ic, &mut srv, is, 10);
        let accepted = srv.tcp_accept(lst).unwrap();

        // Send 96 KiB (> 64 KiB to exercise Window Scaling) through a deterministic
        // lossy + reordering link (~5% drops + adjacent frame swaps).
        let payload: Vec<u8> = (0..98_304usize)
            .map(|i| u8::try_from((i * 37) % 251).unwrap())
            .collect();
        cli.tcp_send(c, &payload, 20).unwrap();

        let mut received = Vec::with_capacity(payload.len());
        let mut pkt_counter = 0u64;
        let mut now_ms = 20u64;
        let mut scratch = [0u8; 8192];

        for _ in 0..400 {
            let mut from_cli = cli.take_tx_frames();
            // Swap pairs of frames to exercise out-of-order reassembly & SACK blocks!
            if from_cli.len() >= 2 {
                from_cli.swap(0, 1);
            }
            for (_, frame) in from_cli {
                pkt_counter += 1;
                // Drop every 19th data packet (~5% loss) to trigger SACK fast-retransmit & CUBIC!
                if pkt_counter.is_multiple_of(19) && frame.len() > 100 {
                    continue;
                }
                srv.ingest_frame(is, &frame, now_ms);
            }
            for (_, frame) in srv.take_tx_frames() {
                cli.ingest_frame(ic, &frame, now_ms);
            }
            loop {
                let n = srv.tcp_recv(accepted, &mut scratch).unwrap();
                if n == 0 {
                    break;
                }
                received.extend_from_slice(&scratch[..n]);
            }
            if received.len() == payload.len() {
                break;
            }
            now_ms += 50;
            cli.tick(now_ms);
            srv.tick(now_ms);
        }

        assert_eq!(received.len(), payload.len(), "incomplete TCP transfer under loss");
        assert_eq!(received, payload, "corrupted TCP transfer under loss");
    }
}

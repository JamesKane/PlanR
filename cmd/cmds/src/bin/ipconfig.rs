//! `ip/ipconfig`: configure Plan R network interfaces (static IPv4/IPv6,
//! `DHCPv4`, and IPv6 SLAAC RA).
//!
//! Usage:
//! - `ip/ipconfig [-D] [-g gw] [-x netdir] [ether /net/ether0] [dhcp]`
//! - `ip/ipconfig [-D] [-g gw] [-x netdir] [ether /net/ether0] [add] <ip> [mask]`
//! - `ip/ipconfig [-D] [-x netdir] [ether /net/ether0] ra6`

#![no_std]
#![no_main]

extern crate alloc;

use alloc::format;
use alloc::string::{String, ToString};
use alloc::vec::Vec;

use net::addr::{IpAddr, Ipv4Addr};
use r::{Access, OpenFlags, OpenMode};

r::main!(run);

const RDWR: OpenMode = OpenMode {
    access: Access::ReadWrite,
    flags: OpenFlags::empty(),
};

const READ: OpenMode = OpenMode {
    access: Access::Read,
    flags: OpenFlags::empty(),
};

const UDPHDR_LEN: usize = 52;
const DHCP_MAGIC: [u8; 4] = [99, 130, 83, 99];

fn parse_mac(hex: &str) -> Option<[u8; 6]> {
    let s = hex.trim();
    if s.len() < 12 {
        return None;
    }
    let mut mac = [0u8; 6];
    for i in 0..6 {
        mac[i] = u8::from_str_radix(&s[i * 2..i * 2 + 2], 16).ok()?;
    }
    Some(mac)
}

fn read_ether_mac(dev: &str) -> [u8; 6] {
    let unit = dev.rsplit('/').next().unwrap_or("ether0");
    for path in [
        format!("{dev}/addr"),
        format!("#l0/{unit}/addr"),
        String::from("#l0/ether0/addr"),
    ] {
        if let Ok(cp) = r::cstr(path.as_bytes())
            && let Ok(bytes) = r::read_all(&cp)
            && let Ok(s) = core::str::from_utf8(&bytes)
            && let Some(m) = parse_mac(s)
        {
            return m;
        }
    }
    [0x52, 0x54, 0x00, 0x12, 0x34, 0x56]
}

/// Finds an existing `ipifc` bound to `dev` or clones & binds a new one.
/// Returns `(ctl_fd, ifc_num)`.
fn ensure_ipifc(netdir: &str, dev: &str) -> Result<(r::Fd, String), &'static str> {
    let unit = dev.rsplit('/').next().unwrap_or(dev);
    let ipifc_dir = format!("{netdir}/ipifc");
    if let Ok(cdir) = r::cstr(ipifc_dir.as_bytes())
        && let Ok(dfd) = r::open(&cdir, READ)
    {
        let entries = r::dirreadall(dfd).unwrap_or_default();
        let _ = r::close(dfd);
        for e in entries {
            if e.name.bytes().all(|b| b.is_ascii_digit()) && !e.name.is_empty() {
                let st_path = format!("{ipifc_dir}/{}/status", e.name);
                if let Ok(cst) = r::cstr(st_path.as_bytes())
                    && let Ok(bytes) = r::read_all(&cst)
                    && let Ok(s) = core::str::from_utf8(&bytes)
                    && s.contains(unit)
                {
                    let ctl_path = format!("{ipifc_dir}/{}/ctl", e.name);
                    let cctl = r::cstr(ctl_path.as_bytes()).map_err(|_| "bad ctl path")?;
                    let fd = r::open(&cctl, RDWR).map_err(|_| "open ipifc ctl failed")?;
                    return Ok((fd, e.name));
                }
            }
        }
    }

    let clone_path = format!("{netdir}/ipifc/clone");
    let cclone = r::cstr(clone_path.as_bytes()).map_err(|_| "bad clone path")?;
    let ctl = r::open(&cclone, RDWR).map_err(|_| "open /net/ipifc/clone failed")?;
    let mut buf = [0u8; 32];
    let n = r::read(ctl, &mut buf).map_err(|_| "read ipifc clone failed")?;
    let num = core::str::from_utf8(&buf[..n]).unwrap_or("1").trim().to_string();
    let bind_cmd = format!("bind ether {dev}");
    if r::write(ctl, bind_cmd.as_bytes()).is_err() {
        let _ = r::close(ctl);
        return Err("bind ether failed");
    }
    Ok((ctl, num))
}

fn add_route(netdir: &str, dest: &str, mask: &str, gw: &str) -> Result<(), &'static str> {
    let path = format!("{netdir}/iproute");
    let cpath = r::cstr(path.as_bytes()).map_err(|_| "bad iproute path")?;
    let fd = r::open(&cpath, RDWR).map_err(|_| "open /net/iproute failed")?;
    let cmd = format!("add {dest} {mask} {gw}");
    let res = r::write(fd, cmd.as_bytes());
    let _ = r::close(fd);
    res.map(drop).map_err(|_| "add route failed")
}

fn build_dhcp_packet(
    xid: u32,
    mac: [u8; 6],
    msg_type: u8,
    req_ip: Option<Ipv4Addr>,
    srv_id: Option<Ipv4Addr>,
    ciaddr: Option<Ipv4Addr>,
) -> Vec<u8> {
    let mut pkt = alloc::vec![0u8; 240];
    pkt[0] = 1; // BOOTREQUEST
    pkt[1] = 1; // Ethernet
    pkt[2] = 6; // MAC len
    pkt[4..8].copy_from_slice(&xid.to_be_bytes());
    pkt[10..12].copy_from_slice(&0x8000u16.to_be_bytes()); // BROADCAST flag
    if let Some(ip) = ciaddr {
        pkt[12..16].copy_from_slice(&ip.0);
    }
    pkt[28..34].copy_from_slice(&mac);
    pkt[236..240].copy_from_slice(&DHCP_MAGIC);

    // Option 53: DHCP Message Type
    pkt.extend_from_slice(&[53, 1, msg_type]);
    // Option 61: Client Identifier
    pkt.extend_from_slice(&[61, 7, 1]);
    pkt.extend_from_slice(&mac);
    if let Some(ip) = req_ip {
        pkt.extend_from_slice(&[50, 4]);
        pkt.extend_from_slice(&ip.0);
    }
    if let Some(sid) = srv_id {
        pkt.extend_from_slice(&[54, 4]);
        pkt.extend_from_slice(&sid.0);
    }
    // Option 55: Parameter Request List (subnet, router, dns, domain)
    pkt.extend_from_slice(&[55, 4, 1, 3, 6, 15]);
    // Option 255: End
    pkt.push(255);
    while pkt.len() < 300 {
        pkt.push(0);
    }
    pkt
}

struct DhcpReply {
    msg_type: u8,
    yiaddr: Ipv4Addr,
    subnet: Ipv4Addr,
    router: Option<Ipv4Addr>,
    dns: Option<Ipv4Addr>,
    server_id: Option<Ipv4Addr>,
    lease_secs: u32,
}

fn parse_dhcp_reply(xid: u32, pkt: &[u8]) -> Option<DhcpReply> {
    if pkt.len() < 240 || pkt[0] != 2 || pkt[4..8] != xid.to_be_bytes() || pkt[236..240] != DHCP_MAGIC {
        return None;
    }
    let yiaddr = Ipv4Addr([pkt[16], pkt[17], pkt[18], pkt[19]]);
    let mut msg_type = 0u8;
    let mut subnet = Ipv4Addr([255, 255, 255, 0]);
    let mut router = None;
    let mut dns = None;
    let mut server_id = None;
    let mut lease_secs = 0u32;

    let mut i = 240usize;
    while i < pkt.len() {
        let opt = pkt[i];
        i += 1;
        if opt == 0 {
            continue;
        }
        if opt == 255 {
            break;
        }
        if i >= pkt.len() {
            break;
        }
        let len = usize::from(pkt[i]);
        i += 1;
        if i + len > pkt.len() {
            break;
        }
        let val = &pkt[i..i + len];
        match opt {
            1 if len >= 4 => subnet = Ipv4Addr([val[0], val[1], val[2], val[3]]),
            3 if len >= 4 => router = Some(Ipv4Addr([val[0], val[1], val[2], val[3]])),
            6 if len >= 4 => dns = Some(Ipv4Addr([val[0], val[1], val[2], val[3]])),
            53 if len >= 1 => msg_type = val[0],
            51 if len >= 4 => lease_secs = u32::from_be_bytes([val[0], val[1], val[2], val[3]]),
            54 if len >= 4 => server_id = Some(Ipv4Addr([val[0], val[1], val[2], val[3]])),
            _ => {}
        }
        i += len;
    }
    if msg_type == 0 {
        return None;
    }
    Some(DhcpReply {
        msg_type,
        yiaddr,
        subnet,
        router,
        dns,
        server_id,
        lease_secs,
    })
}

fn send_udp_bcast(data_fd: r::Fd, payload: &[u8]) -> Result<(), &'static str> {
    let mut msg = alloc::vec![0u8; UDPHDR_LEN + payload.len()];
    // IPv4-mapped 255.255.255.255
    msg[10] = 0xff;
    msg[11] = 0xff;
    msg[12..16].copy_from_slice(&[255, 255, 255, 255]);
    // rport = 67, lport = 68
    msg[48..50].copy_from_slice(&67u16.to_be_bytes());
    msg[50..52].copy_from_slice(&68u16.to_be_bytes());
    msg[UDPHDR_LEN..].copy_from_slice(payload);
    r::write(data_fd, &msg).map(drop).map_err(|_| "dhcp udp send failed")
}

fn run_dhcp(netdir: &str, ifc_ctl: r::Fd, mac: [u8; 6], debug: bool) -> Result<Lease, &'static str> {
    let clone_path = format!("{netdir}/udp/clone");
    let cclone = r::cstr(clone_path.as_bytes()).map_err(|_| "bad udp clone")?;
    let ctl = r::open(&cclone, RDWR).map_err(|_| "open udp clone failed")?;
    let mut cbuf = [0u8; 32];
    let n = r::read(ctl, &mut cbuf).map_err(|_| "read udp clone failed")?;
    let conv = core::str::from_utf8(&cbuf[..n]).unwrap_or("0").trim();
    if r::write(ctl, b"announce *!68").is_err() || r::write(ctl, b"headers").is_err() {
        let _ = r::close(ctl);
        return Err("udp announce 68 failed");
    }
    let data_path = format!("{netdir}/udp/{conv}/data");
    let cdata = r::cstr(data_path.as_bytes()).map_err(|_| "bad udp data path")?;
    let Ok(data_fd) = r::open(&cdata, RDWR) else {
        let _ = r::close(ctl);
        return Err("open udp data failed");
    };

    let mut xid_bytes = [0u8; 4];
    let _ = r::getrandom(&mut xid_bytes);
    let xid = u32::from_be_bytes(xid_bytes);

    let discover = build_dhcp_packet(xid, mac, 1, None, None, None);
    let mut offer: Option<DhcpReply> = None;
    let mut rx = [0u8; 1024];

    for _attempt in 0..3 {
        send_udp_bcast(data_fd, &discover)?;
        r::alarm(1500);
        let got = r::read(data_fd, &mut rx);
        r::alarm(0);
        if let Ok(rn) = got
            && rn > UDPHDR_LEN
            && let Some(rep) = parse_dhcp_reply(xid, &rx[UDPHDR_LEN..rn])
            && rep.msg_type == 2
        {
            offer = Some(rep);
            break;
        }
    }

    let Some(off) = offer else {
        let _ = r::close(data_fd);
        let _ = r::close(ctl);
        return Err("dhcp: no DHCPOFFER received");
    };
    if debug {
        r::eprintln!("dhcp: offer {} mask {}", off.yiaddr, off.subnet);
    }

    let request = build_dhcp_packet(xid, mac, 3, Some(off.yiaddr), off.server_id, None);
    let mut ack: Option<DhcpReply> = None;
    for _attempt in 0..3 {
        send_udp_bcast(data_fd, &request)?;
        r::alarm(1500);
        let got = r::read(data_fd, &mut rx);
        r::alarm(0);
        if let Ok(rn) = got
            && rn > UDPHDR_LEN
            && let Some(rep) = parse_dhcp_reply(xid, &rx[UDPHDR_LEN..rn])
            && rep.msg_type == 5
        {
            ack = Some(rep);
            break;
        }
    }

    let _ = r::close(data_fd);
    let _ = r::close(ctl);

    let Some(lease) = ack else {
        return Err("dhcp: no DHCPACK received");
    };

    let add_cmd = format!("add {} {}", lease.yiaddr, lease.subnet);
    r::write(ifc_ctl, add_cmd.as_bytes()).map_err(|_| "dhcp: ipifc add failed")?;
    if let Some(gw) = lease.router {
        let _ = add_route(netdir, "0.0.0.0", "/0", &format!("{gw}"));
    }
    if debug {
        r::eprintln!(
            "dhcp: configured {} mask {} gw {:?} dns {:?}",
            lease.yiaddr,
            lease.subnet,
            lease.router,
            lease.dns
        );
    }
    Ok(Lease {
        yiaddr: lease.yiaddr,
        secs: lease.lease_secs,
    })
}

/// What the server granted: the address and how long it is ours.
struct Lease {
    yiaddr: Ipv4Addr,
    secs: u32,
}

/// One DHCPREQUEST in the RENEWING/REBINDING form (RFC 2131 4.3.2): our
/// address in `ciaddr`, no requested-IP or server-id option, broadcast so any
/// server that holds the lease may answer. `Some(ack)` on a DHCPACK for the
/// same address; `None` on silence, a NAK or a different address.
fn renew_once(netdir: &str, mac: [u8; 6], have: Ipv4Addr) -> Option<DhcpReply> {
    let clone = r::cstr(format!("{netdir}/udp/clone").as_bytes()).ok()?;
    let ctl = r::open(&clone, RDWR).ok()?;
    let mut cbuf = [0u8; 32];
    let n = r::read(ctl, &mut cbuf).ok()?;
    let conv = core::str::from_utf8(&cbuf[..n]).unwrap_or("0").trim().to_string();
    if r::write(ctl, b"announce *!68").is_err() || r::write(ctl, b"headers").is_err() {
        let _ = r::close(ctl);
        return None;
    }
    let data = r::cstr(format!("{netdir}/udp/{conv}/data").as_bytes()).ok();
    let data_fd = data.and_then(|p| r::open(&p, RDWR).ok());
    let mut ack = None;
    if let Some(fd) = data_fd {
        let mut xb = [0u8; 4];
        let _ = r::getrandom(&mut xb);
        let xid = u32::from_be_bytes(xb);
        let req = build_dhcp_packet(xid, mac, 3, None, None, Some(have));
        let mut rx = [0u8; 1024];
        for _ in 0..3 {
            if send_udp_bcast(fd, &req).is_err() {
                break;
            }
            r::alarm(1500);
            let got = r::read(fd, &mut rx);
            r::alarm(0);
            if let Ok(rn) = got
                && rn > UDPHDR_LEN
                && let Some(rep) = parse_dhcp_reply(xid, &rx[UDPHDR_LEN..rn])
            {
                if rep.msg_type == 5 && rep.yiaddr == have {
                    ack = Some(rep);
                }
                // A NAK (6) or another address ends the attempt too.
                break;
            }
        }
        let _ = r::close(fd);
    }
    let _ = r::close(ctl);
    ack
}

const RETRY_MS: u64 = 30_000;

/// The background lease keeper: renew at half the lease, retry every 30 s
/// until it runs out, then drop the address and start again from DISCOVER.
fn keep_lease(netdir: &str, dev: &str, mac: [u8; 6], first: &Lease, debug: bool) -> ! {
    let mut lease = Lease {
        yiaddr: first.yiaddr,
        secs: first.secs,
    };
    loop {
        let secs = u64::from(lease.secs.max(60));
        let granted = r::nsec() / 1_000_000;
        let _ = r::sleep(secs * 500);
        loop {
            if let Some(ack) = renew_once(netdir, mac, lease.yiaddr) {
                if debug {
                    r::eprintln!("dhcp: renewed {} for {} s", lease.yiaddr, ack.lease_secs);
                }
                lease.secs = if ack.lease_secs == 0 {
                    lease.secs
                } else {
                    ack.lease_secs
                };
                break;
            }
            if r::nsec() / 1_000_000 >= granted + secs * 1000 {
                r::eprintln!("dhcp: lease on {} expired; starting over", lease.yiaddr);
                if let Ok((ifc, _)) = ensure_ipifc(netdir, dev) {
                    let _ = r::write(ifc, format!("remove {}", lease.yiaddr).as_bytes());
                    loop {
                        match run_dhcp(netdir, ifc, mac, debug) {
                            Ok(l) => {
                                lease = l;
                                break;
                            }
                            Err(e) => {
                                r::eprintln!("dhcp: {e}");
                                let _ = r::sleep(RETRY_MS);
                            }
                        }
                    }
                    let _ = r::close(ifc);
                } else {
                    let _ = r::sleep(RETRY_MS);
                }
                break;
            }
            let _ = r::sleep(RETRY_MS);
        }
        if lease.secs == 0 || lease.secs == u32::MAX {
            r::exits(None);
        }
    }
}

/// Leaves a keeper running after a successful DHCP, unless the lease is
/// infinite. The parent returns at once.
fn start_keeper(netdir: &str, dev: &str, mac: [u8; 6], lease: &Lease, debug: bool) {
    if lease.secs == 0 || lease.secs == u32::MAX {
        return;
    }
    if let Ok(0) = r::rfork(
        r::RforkFlags::PROC | r::RforkFlags::FDG | r::RforkFlags::NAMEG | r::RforkFlags::NOTEG | r::RforkFlags::NOWAIT,
    ) {
        keep_lease(netdir, dev, mac, lease, debug);
    }
}

fn dhcp_and_keep(netdir: &str, dev: &str, ifc_ctl: r::Fd, debug: bool) -> Result<(), &'static str> {
    let mac = read_ether_mac(dev);
    let lease = run_dhcp(netdir, ifc_ctl, mac, debug)?;
    start_keeper(netdir, dev, mac, &lease, debug);
    Ok(())
}

extern "C" fn alarm_handler(_: *mut r::Ureg, _: *const u8) {
    let _ = r::noted(r::NoteHow::Cont);
}

fn run(args: r::Args) -> Result<(), &'static str> {
    let _ = r::notify(Some(alarm_handler));
    let mut opts = r::Opts::new(args.iter());
    let mut netdir = String::from("/net");
    let mut gw: Option<String> = None;
    let mut debug = false;

    while let Some(opt) = opts.next() {
        match opt {
            'D' => debug = true,
            'g' => {
                let v = opts.arg().ok_or("usage: ip/ipconfig [-D] [-g gw] [-x net] ...")?;
                gw = Some(String::from_utf8_lossy(v).into_owned());
            }
            'x' => {
                let v = opts.arg().ok_or("usage: ip/ipconfig [-D] [-g gw] [-x net] ...")?;
                netdir = String::from_utf8_lossy(v).into_owned();
            }
            _ => return Err("usage: ip/ipconfig [-D] [-g gw] [-x net] [ether dev] [dhcp|ra6|add ip [mask]]"),
        }
    }

    let rest: Vec<String> = opts
        .rest()
        .into_iter()
        .map(|b| String::from_utf8_lossy(b).into_owned())
        .collect();

    let mut idx = 0usize;
    let mut dev = format!("{netdir}/ether0");
    if rest.get(idx).map(String::as_str) == Some("ether") {
        idx += 1;
        if let Some(d) = rest.get(idx) {
            dev.clone_from(d);
            idx += 1;
        }
    }

    let (ifc_ctl, _ifc_num) = ensure_ipifc(&netdir, &dev)?;
    let tail = &rest[idx..];

    let res = match tail {
        [] => dhcp_and_keep(&netdir, &dev, ifc_ctl, debug),
        [verb] if verb == "dhcp" => dhcp_and_keep(&netdir, &dev, ifc_ctl, debug),
        [verb] if verb == "ra6" => r::write(ifc_ctl, b"ra6").map(drop).map_err(|_| "ra6 failed"),
        [verb, ip, rest_mask @ ..] if verb == "add" => {
            let cmd = if let Some(m) = rest_mask.first() {
                format!("add {ip} {m}")
            } else {
                format!("add {ip}")
            };
            r::write(ifc_ctl, cmd.as_bytes())
                .map(drop)
                .map_err(|_| "ipifc add failed")
        }
        [ip, rest_mask @ ..] => {
            let cmd = if let Some(m) = rest_mask.first() {
                format!("add {ip} {m}")
            } else {
                format!("add {ip}")
            };
            r::write(ifc_ctl, cmd.as_bytes())
                .map(drop)
                .map_err(|_| "ipifc add failed")
        }
    };

    if res.is_ok()
        && let Some(gw_ip) = gw
    {
        if gw_ip.parse::<IpAddr>().is_ok_and(IpAddr::is_v6) {
            let _ = add_route(&netdir, "::", "/0", &gw_ip);
        } else {
            let _ = add_route(&netdir, "0.0.0.0", "/0", &gw_ip);
        }
    }

    let _ = r::close(ifc_ctl);
    res
}

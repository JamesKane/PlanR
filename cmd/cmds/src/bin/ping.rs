//! `ip/ping`: send `ICMPv4` / `ICMPv6` Echo Requests via `/net/icmp` or `/net/icmpv6`.
//!
//! Usage: `ip/ping [-n count] [-i ms] [-s bytes] [-q] destination`

#![no_std]
#![no_main]

extern crate alloc;

use alloc::format;
use alloc::string::{String, ToString};
use alloc::vec::Vec;

use net::addr::IpAddr;
use r::{Access, OpenFlags, OpenMode};

r::main!(run);

const RDWR: OpenMode = OpenMode {
    access: Access::ReadWrite,
    flags: OpenFlags::empty(),
};

fn resolve_target(dest: &str) -> Result<IpAddr, &'static str> {
    if let Ok(ip) = dest.parse::<IpAddr>() {
        return Ok(ip);
    }
    if dest == "localhost" {
        return Ok(IpAddr::V4(net::addr::Ipv4Addr::LOOPBACK));
    }
    // Try /net/cs for hostname translation.
    if let Ok(fd) = r::open(c"/net/cs", RDWR) {
        let q = format!("icmp!{dest}!0");
        if r::write(fd, q.as_bytes()).is_ok() {
            let mut buf = [0u8; 256];
            if let Ok(n) = r::read(fd, &mut buf)
                && let Ok(s) = core::str::from_utf8(&buf[..n])
                && let Some(line) = s.lines().next()
                && let Some((_, rhs)) = line.split_once(' ')
            {
                let ip_s = rhs.split('!').next().unwrap_or(rhs).trim();
                let _ = r::close(fd);
                if let Ok(ip) = ip_s.parse::<IpAddr>() {
                    return Ok(ip);
                }
            }
        }
        let _ = r::close(fd);
    }
    Err("ping: cannot resolve destination")
}

extern "C" fn alarm_handler(_: *mut r::Ureg, _: *const u8) {
    let _ = r::noted(r::NoteHow::Cont);
}

#[allow(clippy::too_many_lines)]
fn run(args: r::Args) -> Result<(), &'static str> {
    let _ = r::notify(Some(alarm_handler));
    let mut opts = r::Opts::new(args.iter());
    let mut count: u16 = 4;
    let mut interval_ms: u64 = 100;
    let mut payload_len: usize = 32;
    let mut quiet = false;

    while let Some(opt) = opts.next() {
        match opt {
            'n' => {
                let v = opts
                    .arg()
                    .ok_or("usage: ip/ping [-n count] [-i ms] [-s size] [-q] host")?;
                count = core::str::from_utf8(v)
                    .ok()
                    .and_then(|s| s.parse().ok())
                    .ok_or("bad -n count")?;
            }
            'i' => {
                let v = opts
                    .arg()
                    .ok_or("usage: ip/ping [-n count] [-i ms] [-s size] [-q] host")?;
                interval_ms = core::str::from_utf8(v)
                    .ok()
                    .and_then(|s| s.parse().ok())
                    .ok_or("bad -i interval")?;
            }
            's' => {
                let v = opts
                    .arg()
                    .ok_or("usage: ip/ping [-n count] [-i ms] [-s size] [-q] host")?;
                payload_len = core::str::from_utf8(v)
                    .ok()
                    .and_then(|s| s.parse().ok())
                    .ok_or("bad -s size")?;
            }
            'q' => quiet = true,
            _ => return Err("usage: ip/ping [-n count] [-i ms] [-s size] [-q] host"),
        }
    }

    let rest: Vec<String> = opts
        .rest()
        .into_iter()
        .map(|b| String::from_utf8_lossy(b).into_owned())
        .collect();
    let Some(dest) = rest.first() else {
        r::eprintln!("usage: ip/ping [-n count] [-i ms] [-s size] [-q] host");
        return Err("usage");
    };

    let ip = resolve_target(dest)?;
    let proto = if ip.is_v6() { "icmpv6" } else { "icmp" };
    let clone_path = format!("/net/{proto}/clone");
    let cclone = r::cstr(clone_path.as_bytes()).map_err(|_| "bad clone path")?;
    let ctl = r::open(&cclone, RDWR).map_err(|_| "open icmp clone failed")?;
    let mut cbuf = [0u8; 32];
    let n = r::read(ctl, &mut cbuf).map_err(|_| "read icmp clone failed")?;
    let conv = core::str::from_utf8(&cbuf[..n]).unwrap_or("0").trim().to_string();

    let cmd = format!("connect {ip}");
    if r::write(ctl, cmd.as_bytes()).is_err() {
        let _ = r::close(ctl);
        return Err("icmp connect failed");
    }

    let data_path = format!("/net/{proto}/{conv}/data");
    let cdata = r::cstr(data_path.as_bytes()).map_err(|_| "bad data path")?;
    let Ok(data) = r::open(&cdata, RDWR) else {
        let _ = r::close(ctl);
        return Err("open icmp data failed");
    };

    if !quiet {
        r::println!(
            "sending {count} {} byte messages {} ms apart to {ip}",
            8 + payload_len,
            interval_ms
        );
    }

    let mut received: u16 = 0;
    let mut pkt = alloc::vec![0u8; 8 + payload_len];
    for (i, b) in pkt[8..].iter_mut().enumerate() {
        #[allow(clippy::cast_possible_truncation)]
        {
            *b = (i as u8).wrapping_add(b'a');
        }
    }
    let mut rx = [0u8; 1500];

    for seq in 1..=count {
        pkt[6..8].copy_from_slice(&seq.to_be_bytes());
        let t0 = r::nsec();
        if r::write(data, &pkt).is_err() {
            continue;
        }
        r::alarm(1500);
        let got = r::read(data, &mut rx);
        r::alarm(0);
        let dt_us = r::nsec().saturating_sub(t0) / 1000;
        if let Ok(rn) = got
            && rn >= 8
        {
            let rseq = u16::from_be_bytes([rx[6], rx[7]]);
            received += 1;
            if !quiet {
                r::println!("reply {rseq}: {rn} bytes from {ip}, rtt {dt_us} us");
            }
        }
        if seq < count && interval_ms > 0 {
            let _ = r::sleep(interval_ms);
        }
    }

    let _ = r::close(data);
    let _ = r::close(ctl);

    let lost = count.saturating_sub(received);
    r::println!("round trip: {received} received, {lost} lost of {count}");
    if received > 0 { Ok(()) } else { Err("ping: no replies") }
}

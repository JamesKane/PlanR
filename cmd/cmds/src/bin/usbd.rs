//! `usb/usbd [-l] [-f]`: user-space USB device enumerator and hot-plug daemon
//! watching `#u/usb/epN.0`, querying Device/Configuration descriptors, setting
//! configurations, opening HID interrupt endpoints (including multi-interface
//! composite devices), and launching `usb/kb` for HID boot keyboards and
//! `usb/kb -m` for HID boot mice.

#![no_std]
#![no_main]
#![allow(clippy::result_large_err)]

extern crate alloc;

use alloc::collections::{BTreeMap, BTreeSet};
use alloc::format;
use alloc::string::String;
use alloc::vec::Vec;
use core::fmt::Write as _;

use abi::DMDIR;
use r::{Access, OpenFlags, OpenMode, RforkFlags as F};

r::main!(run);

const POLL_MS: u64 = 250;
const MAX_RETRIES: u8 = 3;

const fn rdonly() -> OpenMode {
    OpenMode {
        access: Access::Read,
        flags: OpenFlags::empty(),
    }
}

const fn rdwr() -> OpenMode {
    OpenMode {
        access: Access::ReadWrite,
        flags: OpenFlags::empty(),
    }
}

const fn wronly() -> OpenMode {
    OpenMode {
        access: Access::Write,
        flags: OpenFlags::empty(),
    }
}

/// Adds a line to the kernel's kept console output (`cat /dev/kmesg`). The
/// daemon's own output goes to /dev/null, and the screen is the window
/// system's, so this is how a hot-plug is followed on a board with no serial.
fn klog(msg: &str) {
    let Ok(path) = r::cstr(b"#c/kmesg") else {
        return;
    };
    let Ok(fd) = r::open(&path, wronly()) else {
        return;
    };
    let line = format!("usbd: {msg}\n");
    let _ = r::write(fd, line.as_bytes());
    let _ = r::close(fd);
}

fn control_in(fd: r::Fd, setup: [u8; 8], out: &mut [u8]) -> Result<usize, String> {
    r::write(fd, &setup).map_err(|e| format!("setup write: {e}"))?;
    r::read(fd, out).map_err(|e| format!("data read: {e}"))
}

fn control_out(fd: r::Fd, setup: [u8; 8]) -> Result<(), String> {
    r::write(fd, &setup).map_err(|e| format!("setup write: {e}"))?;
    Ok(())
}

#[derive(Clone, Copy)]
struct IfaceEp {
    iface_num: u8,
    cls: (u8, u8, u8),
    ep_num: u8,
    maxpkt: u16,
    interval: u8,
}

/// An interface's number, class triple and report descriptor.
type HidReport = (u8, (u8, u8, u8), Vec<u8>);

/// Starts `usb/kb -m -d <report descriptor>` on `intr_dir`: a mouse whose reports are laid out by
/// its report descriptor, as a mouse that has a report-protocol interface of its own is.
fn spawn_report_mouse(intr_dir: &str, desc: &[u8]) {
    spawn_report_driver("-m", intr_dir, desc);
}

/// Starts `usb/kb -k -d <report descriptor>` on `intr_dir`: a keyboard with no boot interface,
/// whose reports are laid out by its report descriptor.
fn spawn_report_keyboard(intr_dir: &str, desc: &[u8]) {
    spawn_report_driver("-k", intr_dir, desc);
}

fn spawn_report_driver(mode: &str, intr_dir: &str, desc: &[u8]) {
    let mut hex = String::new();
    for b in desc {
        let _ = write!(hex, "{b:02x}");
    }
    if let Ok(0) = r::rfork(F::PROC | F::FDG | F::NOWAIT) {
        let prog = r::cstr(b"/bin/usb/kb").expect("cstr");
        let arg0 = r::cstr(b"kb").expect("cstr");
        let arg1 = r::cstr(mode.as_bytes()).expect("cstr");
        let arg2 = r::cstr(b"-d").expect("cstr");
        let arg3 = r::cstr(hex.as_bytes()).expect("cstr");
        let arg4 = r::cstr(intr_dir.as_bytes()).expect("cstr");
        let _ = r::exec(&prog, &[&arg0, &arg1, &arg2, &arg3, &arg4]);
        r::exits(Some(b"exec usb/kb -m -d"));
    }
}

/// Whether a report descriptor opens a Generic Desktop Mouse application collection.
fn has_mouse(desc: &[u8]) -> bool {
    desc.windows(6).any(|w| w == [0x05, 0x01, 0x09, 0x02, 0xa1, 0x01])
}

/// Whether a report descriptor opens a Generic Desktop Keyboard application collection.
fn has_keyboard(desc: &[u8]) -> bool {
    desc.windows(6).any(|w| w == [0x05, 0x01, 0x09, 0x06, 0xa1, 0x01])
}

/// Whether a report descriptor opens a Consumer Control application collection (media keys).
fn has_consumer(desc: &[u8]) -> bool {
    desc.windows(6).any(|w| w == [0x05, 0x0c, 0x09, 0x01, 0xa1, 0x01])
}

fn spawn_hid_driver(intr_dir: &str, proto: u8) {
    if proto == 1 {
        // HID Boot Keyboard
        if let Ok(0) = r::rfork(F::PROC | F::FDG | F::NOWAIT) {
            let prog = r::cstr(b"/bin/usb/kb").expect("cstr");
            let arg0 = r::cstr(b"kb").expect("cstr");
            let arg1 = r::cstr(intr_dir.as_bytes()).expect("cstr");
            let _ = r::exec(&prog, &[&arg0, &arg1]);
            r::exits(Some(b"exec usb/kb"));
        }
    } else if proto == 2 {
        // HID Boot Mouse
        if let Ok(0) = r::rfork(F::PROC | F::FDG | F::NOWAIT) {
            let prog = r::cstr(b"/bin/usb/kb").expect("cstr");
            let arg0 = r::cstr(b"kb").expect("cstr");
            let arg1 = r::cstr(b"-m").expect("cstr");
            let arg2 = r::cstr(intr_dir.as_bytes()).expect("cstr");
            let _ = r::exec(&prog, &[&arg0, &arg1, &arg2]);
            r::exits(Some(b"exec usb/kb -m"));
        }
    }
}

/// Log each device's configuration and report descriptors as hex, for a board with only a serial
/// cable. Off; the one-line summary per interface is always logged.
const DUMP_DESCRIPTORS: bool = false;

/// `bytes` as hex lines of 32, each logged with `what`, so a descriptor can be read off the
/// serial console.
fn klog_hex(ep_name: &str, what: &str, bytes: &[u8]) {
    if !DUMP_DESCRIPTORS {
        return;
    }
    for (i, chunk) in bytes.chunks(32).enumerate() {
        let mut line = String::new();
        for b in chunk {
            let _ = write!(line, "{b:02x}");
        }
        klog(&format!("{ep_name}: {what} +{:03}: {line}", i * 32));
    }
}

/// The HID interfaces of a configuration descriptor: interface number, class triple and the
/// length of its report descriptor (from the HID descriptor, type 0x21).
fn hid_interfaces(cfg: &[u8]) -> Vec<(u8, (u8, u8, u8), u16)> {
    let mut out: Vec<(u8, (u8, u8, u8), u16)> = Vec::new();
    let mut cur: Option<(u8, (u8, u8, u8))> = None;
    let mut off = 0usize;
    while off + 2 <= cfg.len() {
        let len = usize::from(cfg[off]);
        if len < 2 || off + len > cfg.len() {
            break;
        }
        match cfg[off + 1] {
            4 if len >= 9 => cur = Some((cfg[off + 2], (cfg[off + 5], cfg[off + 6], cfg[off + 7]))),
            0x21 if len >= 9 => {
                if let Some((n, cls)) = cur
                    && cls.0 == 3
                {
                    out.push((n, cls, u16::from_le_bytes([cfg[off + 7], cfg[off + 8]])));
                }
            }
            _ => {}
        }
        off += len;
    }
    out
}

fn list_ep0s() -> Vec<String> {
    let Ok(c) = r::cstr(b"#u/usb") else {
        return Vec::new();
    };
    let Ok(fd) = r::open(&c, rdonly()) else {
        return Vec::new();
    };
    let dirs = r::dirreadall(fd).unwrap_or_default();
    let _ = r::close(fd);

    let mut ep0s: Vec<String> = dirs
        .into_iter()
        .filter(|d| d.mode & DMDIR != 0 && d.name.starts_with("ep") && d.name.ends_with(".0"))
        .map(|d| d.name)
        .collect();
    ep0s.sort();
    ep0s
}

fn parse_intr_eps(cfg: &[u8], dev_cls: (u8, u8, u8)) -> Vec<IfaceEp> {
    let mut cur_iface_num = 0u8;
    let mut cur_cls = dev_cls;
    let mut intr_eps: Vec<IfaceEp> = Vec::new();
    let mut off = 0usize;
    while off + 2 <= cfg.len() {
        let len = usize::from(cfg[off]);
        let dtype = cfg[off + 1];
        if len < 2 || off + len > cfg.len() {
            break;
        }
        if dtype == 4 && len >= 9 {
            cur_iface_num = cfg[off + 2];
            cur_cls = (cfg[off + 5], cfg[off + 6], cfg[off + 7]);
        } else if dtype == 5 && len >= 7 {
            let addr = cfg[off + 2];
            let attrs = cfg[off + 3];
            let maxpkt = u16::from_le_bytes([cfg[off + 4], cfg[off + 5]]) & 0x07ff;
            let interval = cfg[off + 6];
            let ep_num = addr & 0x0f;
            if (addr & 0x80) != 0 && (attrs & 0x03) == 3 && ep_num != 0 && !intr_eps.iter().any(|e| e.ep_num == ep_num)
            {
                intr_eps.push(IfaceEp {
                    iface_num: cur_iface_num,
                    cls: cur_cls,
                    ep_num,
                    maxpkt: maxpkt.max(8),
                    interval,
                });
            }
        }
        off += len;
    }
    intr_eps
}

#[allow(clippy::too_many_lines)]
fn enumerate_ep0(ep_name: &str, list_only: bool) -> Result<(), String> {
    let data_path = format!("#u/usb/{ep_name}/data");
    let c = r::cstr(data_path.as_bytes()).map_err(|_| String::from("bad path"))?;
    let fd = r::open(&c, rdwr()).map_err(|e| format!("{data_path}: {e}"))?;

    let mut dev = [0u8; 18];
    let dn = control_in(fd, [0x80, 0x06, 0x00, 0x01, 0x00, 0x00, 18, 0x00], &mut dev)?;
    if dn < 18 || dev[1] != 1 {
        let _ = r::close(fd);
        return Err(format!("{ep_name}: short device descriptor ({dn} bytes)"));
    }
    let vid = u16::from_le_bytes([dev[8], dev[9]]);
    let pid = u16::from_le_bytes([dev[10], dev[11]]);

    // Read 9-byte config header first to get wTotalLength, then read full config.
    let mut cfg_hdr = [0u8; 9];
    let hn = control_in(fd, [0x80, 0x06, 0x00, 0x02, 0x00, 0x00, 9, 0x00], &mut cfg_hdr)?;
    let total_len = if hn >= 4 && cfg_hdr[1] == 2 {
        usize::from(u16::from_le_bytes([cfg_hdr[2], cfg_hdr[3]])).clamp(9, 1024)
    } else {
        256
    };
    let mut cfg = alloc::vec![0u8; total_len];
    let len_le = u16::try_from(total_len).unwrap_or(256).to_le_bytes();
    let cn = control_in(fd, [0x80, 0x06, 0x00, 0x02, 0x00, 0x00, len_le[0], len_le[1]], &mut cfg)?;
    let cfg_val = if cn >= 6 && cfg[1] == 2 { cfg[5] } else { 1 };

    let dev_cls = (dev[4], dev[5], dev[6]);
    let intr_eps = parse_intr_eps(&cfg[..cn], dev_cls);
    if !list_only {
        klog(&format!(
            "{ep_name}: vid={vid:04x} pid={pid:04x} class={:02x}/{:02x}/{:02x} config {cfg_val}, {} interrupt endpoint(s)",
            dev_cls.0,
            dev_cls.1,
            dev_cls.2,
            intr_eps.len()
        ));
    }

    let is_hub = dev_cls.0 == 0x09;
    if !list_only && !is_hub {
        // SET_CONFIGURATION
        let _ = control_out(fd, [0x00, 0x09, cfg_val, 0x00, 0x00, 0x00, 0x00, 0x00]);
        // For every HID boot interface (keyboard 3/1/1 or mouse 3/1/2), switch to
        // Boot Protocol (SET_PROTOCOL=0) and silence idle repeats (SET_IDLE=0).
        // A mouse is left in its report protocol, the default, as FreeBSD leaves it: a Corsair
        // mouse answers boot protocol with an empty packet and then nothing.
        for ep in &intr_eps {
            if ep.cls.0 == 3 && ep.cls.1 == 1 && (ep.cls.2 == 1 || ep.cls.2 == 2) {
                if ep.cls.2 == 1 {
                    let _ = control_out(fd, [0x21, 0x0b, 0x00, 0x00, ep.iface_num, 0x00, 0x00, 0x00]);
                }
                let _ = control_out(fd, [0x21, 0x0a, 0x00, 0x00, ep.iface_num, 0x00, 0x00, 0x00]);
            }
        }
    }
    let mut reports: Vec<HidReport> = Vec::new();
    if !list_only && !is_hub {
        // What the device says it is: the whole configuration, then each HID interface's report
        // descriptor, one request at a time (set idle first, as FreeBSD does), so a board with only
        // a serial cable shows where a mouse's reports come from and how they are laid out.
        klog_hex(ep_name, "config", &cfg[..cn]);
        reports.clear();
        for (n, cls, rlen) in hid_interfaces(&cfg[..cn]) {
            let _ = control_out(fd, [0x21, 0x0a, 0x00, 0x00, n, 0x00, 0x00, 0x00]);
            let want = usize::from(rlen).clamp(1, 512);
            let mut rd = alloc::vec![0u8; want];
            let w = want.to_le_bytes();
            match control_in(fd, [0x81, 0x06, 0x00, 0x22, n, 0x00, w[0], w[1]], &mut rd) {
                Ok(got) => {
                    klog(&format!(
                        "{ep_name}: interface {n} HID {}/{}/{}: report descriptor {got} of {rlen} bytes",
                        cls.0, cls.1, cls.2
                    ));
                    klog_hex(ep_name, &format!("report {n}"), &rd[..got]);
                    reports.push((n, cls, rd[..got].to_vec()));
                }
                Err(e) => klog(&format!("{ep_name}: interface {n}: report descriptor failed: {e}")),
            }
        }
    }
    let _ = r::close(fd);

    if intr_eps.is_empty() || is_hub {
        r::println!(
            "{ep_name}: vid={vid:04x} pid={pid:04x} class={:02x}/{:02x}/{:02x}",
            dev_cls.0,
            dev_cls.1,
            dev_cls.2
        );
        return Ok(());
    }

    let prefix = ep_name.strip_suffix(".0").unwrap_or(ep_name);
    let has_boot_keyboard = intr_eps.iter().any(|e| e.cls == (3, 1, 1));
    for ep in &intr_eps {
        r::println!(
            "{ep_name}: vid={vid:04x} pid={pid:04x} class={:02x}/{:02x}/{:02x} ep=0x{:02x}",
            ep.cls.0,
            ep.cls.1,
            ep.cls.2,
            0x80 | ep.ep_num
        );
        if list_only {
            continue;
        }
        // Configure the interrupt IN endpoint in the kernel xHCI driver.
        let ctl_path = format!("#u/usb/{ep_name}/ctl");
        if let Ok(cc) = r::cstr(ctl_path.as_bytes())
            && let Ok(cfd) = r::open(&cc, rdwr())
        {
            let cmd = format!("open_ep {} {} {}\n", ep.ep_num, ep.maxpkt, ep.interval);
            match r::write(cfd, cmd.as_bytes()) {
                Ok(_) => klog(&format!(
                    "{ep_name}: open_ep {} ok (max packet {}, interval {})",
                    ep.ep_num, ep.maxpkt, ep.interval
                )),
                Err(e) => klog(&format!("{ep_name}: open_ep {} failed: {e}", ep.ep_num)),
            }
            let _ = r::close(cfd);
        } else {
            klog(&format!("{ep_name}: cannot open {ctl_path}"));
        }
        // A HID interface that is not a boot keyboard and whose report descriptor has a mouse in
        // it: the reports are decoded by the descriptor (a gaming mouse's movement is on its
        // report-protocol interface, not the boot one).
        let mouse_desc = reports
            .iter()
            .find(|(n, _, _)| *n == ep.iface_num)
            .map(|(_, _, d)| d)
            .filter(|d| ep.cls.0 == 3 && !(ep.cls.1 == 1 && ep.cls.2 == 1) && has_mouse(d));
        if let Some(d) = mouse_desc {
            let intr_dir = format!("#u/usb/{prefix}.{}", ep.ep_num);
            klog(&format!(
                "{ep_name}: HID {}/{}/{} (interface {}) on {intr_dir}: starting usb/kb -m with its report descriptor",
                ep.cls.0, ep.cls.1, ep.cls.2, ep.iface_num
            ));
            spawn_report_mouse(&intr_dir, d);
        } else if let Some(d) = (!has_boot_keyboard)
            .then(|| {
                reports
                    .iter()
                    .find(|(n, _, _)| *n == ep.iface_num)
                    .map(|(_, _, d)| d)
                    .filter(|d| ep.cls.0 == 3 && !(ep.cls.1 == 1 && ep.cls.2 == 2) && has_keyboard(d))
            })
            .flatten()
        {
            // A keyboard with no boot interface; with one, that interface carries the keys and
            // a second keyboard interface (n-key rollover, media keys) would type them twice.
            let intr_dir = format!("#u/usb/{prefix}.{}", ep.ep_num);
            klog(&format!(
                "{ep_name}: HID {}/{}/{} (interface {}) on {intr_dir}: starting usb/kb -k with its report descriptor",
                ep.cls.0, ep.cls.1, ep.cls.2, ep.iface_num
            ));
            spawn_report_keyboard(&intr_dir, d);
        } else if let Some(d) = reports
            .iter()
            .find(|(n, _, _)| *n == ep.iface_num)
            .map(|(_, _, d)| d)
            .filter(|d| ep.cls.0 == 3 && !(ep.cls.1 == 1 && ep.cls.2 > 0) && has_consumer(d) && !has_mouse(d))
        {
            // Media keys: alone on an interface of their own, or on a second keyboard interface
            // whose keys the boot interface already types (so only the media keys are read).
            let intr_dir = format!("#u/usb/{prefix}.{}", ep.ep_num);
            klog(&format!(
                "{ep_name}: HID {}/{}/{} (interface {}) on {intr_dir}: starting usb/kb -c with its report descriptor",
                ep.cls.0, ep.cls.1, ep.cls.2, ep.iface_num
            ));
            spawn_report_driver("-c", &intr_dir, d);
        } else if ep.cls.0 == 3 && ep.cls.1 == 1 {
            let intr_dir = format!("#u/usb/{prefix}.{}", ep.ep_num);
            klog(&format!(
                "{ep_name}: HID {}/{}/{} on {intr_dir}: starting {}",
                ep.cls.0,
                ep.cls.1,
                ep.cls.2,
                match ep.cls.2 {
                    1 => "usb/kb",
                    2 => "usb/kb -m",
                    _ => "nothing (not a boot keyboard or mouse)",
                }
            ));
            spawn_hid_driver(&intr_dir, ep.cls.2);
        }
    }
    Ok(())
}

fn scan_once(seen: &mut BTreeSet<String>, failures: &mut BTreeMap<String, u8>) {
    let ep0s = list_ep0s();
    let current: BTreeSet<String> = ep0s.iter().cloned().collect();
    seen.retain(|ep| current.contains(ep));
    failures.retain(|ep, _| current.contains(ep));

    for ep in &ep0s {
        if seen.contains(ep) {
            continue;
        }
        match enumerate_ep0(ep, false) {
            Ok(()) => {
                failures.remove(ep);
                seen.insert(ep.clone());
            }
            Err(e) => {
                r::eprintln!("usb/usbd: {e}");
                klog(&format!("{ep}: enumeration failed: {e}"));
                let tries = failures.entry(ep.clone()).or_insert(0);
                *tries = tries.saturating_add(1);
                if *tries >= MAX_RETRIES {
                    seen.insert(ep.clone());
                }
            }
        }
    }
}

fn watch_loop(mut seen: BTreeSet<String>, mut failures: BTreeMap<String, u8>) -> ! {
    loop {
        let _ = r::sleep(POLL_MS);
        scan_once(&mut seen, &mut failures);
    }
}

fn run(args: r::Args) -> Result<(), &'static str> {
    let mut list_only = false;
    let mut foreground = false;
    for arg in args.iter().skip(1) {
        if arg == b"-l" {
            list_only = true;
        } else if arg == b"-f" {
            foreground = true;
        } else {
            r::eprintln!("usage: usb/usbd [-l] [-f]");
            return Err("usage");
        }
    }

    if list_only {
        for ep in &list_ep0s() {
            if let Err(e) = enumerate_ep0(ep, true) {
                r::eprintln!("usb/usbd: {e}");
            }
        }
        return Ok(());
    }

    // Enumerate devices present at startup synchronously so boot HID input is
    // live before callers (such as termrc) continue, then keep watching for
    // hot-plugged devices.
    let mut seen = BTreeSet::new();
    let mut failures = BTreeMap::new();
    scan_once(&mut seen, &mut failures);

    if foreground {
        watch_loop(seen, failures);
    }

    match r::rfork(F::PROC | F::FDG | F::NAMEG | F::NOTEG | F::NOWAIT) {
        Ok(0) => watch_loop(seen, failures),
        Ok(_) => Ok(()),
        Err(_) => Err("rfork failed"),
    }
}

//! `usb/usbd [-l]`: user-space USB device enumerator reading `#u/usb/epN.0`,
//! querying Device/Configuration descriptors, setting configurations, opening
//! HID interrupt endpoints (including multi-interface composite devices), and
//! launching `usb/kb` for HID boot keyboards and `usb/kb -m` for HID boot mice.

#![no_std]
#![no_main]
#![allow(clippy::result_large_err)]

extern crate alloc;

use alloc::format;
use alloc::string::String;
use alloc::vec::Vec;

use abi::DMDIR;
use r::{Access, OpenFlags, OpenMode};

r::main!(run);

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

fn spawn_hid_driver(intr_dir: &str, proto: u8) {
    if proto == 1 {
        // HID Boot Keyboard
        if let Ok(0) = r::rfork(r::RforkFlags::PROC) {
            let prog = r::cstr(b"/bin/usb/kb").expect("cstr");
            let arg0 = r::cstr(b"kb").expect("cstr");
            let arg1 = r::cstr(intr_dir.as_bytes()).expect("cstr");
            let _ = r::exec(&prog, &[&arg0, &arg1]);
            r::exits(Some(b"exec usb/kb"));
        }
    } else if proto == 2 {
        // HID Boot Mouse
        if let Ok(0) = r::rfork(r::RforkFlags::PROC) {
            let prog = r::cstr(b"/bin/usb/kb").expect("cstr");
            let arg0 = r::cstr(b"kb").expect("cstr");
            let arg1 = r::cstr(b"-m").expect("cstr");
            let arg2 = r::cstr(intr_dir.as_bytes()).expect("cstr");
            let _ = r::exec(&prog, &[&arg0, &arg1, &arg2]);
            r::exits(Some(b"exec usb/kb -m"));
        }
    }
}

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
    let mut cur_iface_num = 0u8;
    let mut cur_cls = dev_cls;
    let mut intr_eps: Vec<IfaceEp> = Vec::new();
    let mut off = 0usize;
    while off + 2 <= cn {
        let len = usize::from(cfg[off]);
        let dtype = cfg[off + 1];
        if len < 2 || off + len > cn {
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

    // SET_CONFIGURATION
    let _ = control_out(fd, [0x00, 0x09, cfg_val, 0x00, 0x00, 0x00, 0x00, 0x00]);
    // For every HID boot interface (keyboard 3/1/1 or mouse 3/1/2), switch to
    // Boot Protocol (SET_PROTOCOL=0) and silence idle repeats (SET_IDLE=0).
    for ep in &intr_eps {
        if ep.cls.0 == 3 && ep.cls.1 == 1 && (ep.cls.2 == 1 || ep.cls.2 == 2) {
            let _ = control_out(fd, [0x21, 0x0b, 0x00, 0x00, ep.iface_num, 0x00, 0x00, 0x00]);
            let _ = control_out(fd, [0x21, 0x0a, 0x00, 0x00, ep.iface_num, 0x00, 0x00, 0x00]);
        }
    }
    let _ = r::close(fd);

    if intr_eps.is_empty() {
        r::println!(
            "{ep_name}: vid={vid:04x} pid={pid:04x} class={:02x}/{:02x}/{:02x}",
            dev_cls.0,
            dev_cls.1,
            dev_cls.2
        );
        return Ok(());
    }

    let prefix = ep_name.strip_suffix(".0").unwrap_or(ep_name);
    for ep in &intr_eps {
        r::println!(
            "{ep_name}: vid={vid:04x} pid={pid:04x} class={:02x}/{:02x}/{:02x} ep=0x{:02x}",
            ep.cls.0,
            ep.cls.1,
            ep.cls.2,
            0x80 | ep.ep_num
        );
        // Configure the interrupt IN endpoint in the kernel xHCI driver.
        let ctl_path = format!("#u/usb/{ep_name}/ctl");
        if let Ok(cc) = r::cstr(ctl_path.as_bytes())
            && let Ok(cfd) = r::open(&cc, rdwr())
        {
            let cmd = format!("open_ep {} {} {}\n", ep.ep_num, ep.maxpkt, ep.interval);
            let _ = r::write(cfd, cmd.as_bytes());
            let _ = r::close(cfd);
        }
        if !list_only && ep.cls.0 == 3 && ep.cls.1 == 1 {
            let intr_dir = format!("#u/usb/{prefix}.{}", ep.ep_num);
            spawn_hid_driver(&intr_dir, ep.cls.2);
        }
    }
    Ok(())
}

fn run(args: r::Args) -> Result<(), &'static str> {
    let mut list_only = false;
    for arg in args.iter().skip(1) {
        if arg == b"-l" {
            list_only = true;
        } else {
            r::eprintln!("usage: usb/usbd [-l]");
            return Err("usage");
        }
    }

    let Ok(c) = r::cstr(b"#u/usb") else {
        return Err("bad path");
    };
    let Ok(fd) = r::open(&c, rdonly()) else {
        return Ok(());
    };
    let dirs = r::dirreadall(fd).unwrap_or_default();
    let _ = r::close(fd);

    let mut ep0s: Vec<String> = dirs
        .into_iter()
        .filter(|d| d.mode & DMDIR != 0 && d.name.starts_with("ep") && d.name.ends_with(".0"))
        .map(|d| d.name)
        .collect();
    ep0s.sort();

    for ep in &ep0s {
        if let Err(e) = enumerate_ep0(ep, list_only) {
            r::eprintln!("usb/usbd: {e}");
        }
    }
    Ok(())
}

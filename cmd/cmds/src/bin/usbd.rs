//! `usb/usbd [-l]`: user-space USB device enumerator reading `#u/usb/epN.0`,
//! querying Device/Configuration descriptors, setting configurations, opening
//! HID interrupt endpoints, and launching `usb/kb` for HID boot keyboards.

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

    let mut cfg = [0u8; 256];
    let cn = control_in(fd, [0x80, 0x06, 0x00, 0x02, 0x00, 0x00, 0x00, 0x01], &mut cfg)?;
    let cfg_val = if cn >= 6 && cfg[1] == 2 { cfg[5] } else { 1 };

    let mut iface_cls = (dev[4], dev[5], dev[6]);
    let mut intr_ep: Option<(u8, u16, u8)> = None;
    let mut off = 0usize;
    while off + 2 <= cn {
        let len = usize::from(cfg[off]);
        let dtype = cfg[off + 1];
        if len < 2 || off + len > cn {
            break;
        }
        if dtype == 4 && len >= 9 {
            iface_cls = (cfg[off + 5], cfg[off + 6], cfg[off + 7]);
        } else if dtype == 5 && len >= 7 {
            let addr = cfg[off + 2];
            let attrs = cfg[off + 3];
            let maxpkt = u16::from_le_bytes([cfg[off + 4], cfg[off + 5]]) & 0x07ff;
            let interval = cfg[off + 6];
            if (addr & 0x80) != 0 && (attrs & 0x03) == 3 && intr_ep.is_none() {
                intr_ep = Some((addr & 0x0f, maxpkt, interval));
            }
        }
        off += len;
    }

    // SET_CONFIGURATION
    let _ = control_out(fd, [0x00, 0x09, cfg_val, 0x00, 0x00, 0x00, 0x00, 0x00]);
    let _ = r::close(fd);

    if let Some((ep_num, maxpkt, interval)) = intr_ep {
        r::println!(
            "{ep_name}: vid={vid:04x} pid={pid:04x} class={:02x}/{:02x}/{:02x} ep=0x{:02x}",
            iface_cls.0,
            iface_cls.1,
            iface_cls.2,
            0x80 | ep_num
        );
        // Configure the interrupt IN endpoint in the kernel xHCI driver.
        let ctl_path = format!("#u/usb/{ep_name}/ctl");
        if let Ok(cc) = r::cstr(ctl_path.as_bytes())
            && let Ok(cfd) = r::open(&cc, rdwr())
        {
            let cmd = format!("open_ep {ep_num} {maxpkt} {interval}\n");
            let _ = r::write(cfd, cmd.as_bytes());
            let _ = r::close(cfd);
        }
        // HID Boot Keyboard (class 3, subclass 1, protocol 1): spawn usb/kb when running daemon mode.
        if !list_only && iface_cls == (3, 1, 1) {
            let prefix = ep_name.strip_suffix(".0").unwrap_or(ep_name);
            let intr_dir = format!("#u/usb/{prefix}.{ep_num}");
            if let Ok(0) = r::rfork(r::RforkFlags::PROC) {
                let prog = r::cstr(b"/bin/usb/kb").expect("cstr");
                let arg0 = r::cstr(b"kb").expect("cstr");
                let arg1 = r::cstr(intr_dir.as_bytes()).expect("cstr");
                let _ = r::exec(&prog, &[&arg0, &arg1]);
                r::exits(Some(b"exec usb/kb"));
            }
        }
    } else {
        r::println!(
            "{ep_name}: vid={vid:04x} pid={pid:04x} class={:02x}/{:02x}/{:02x}",
            iface_cls.0,
            iface_cls.1,
            iface_cls.2
        );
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

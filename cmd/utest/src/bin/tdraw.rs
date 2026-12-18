//! `tdraw`: user-mode smoke test for kernel `#i` (`devdraw`) and `/dev/screen`.

#![no_std]
#![no_main]
#![allow(clippy::result_large_err)]

extern crate alloc;

use alloc::format;
use alloc::vec::Vec;

use memdraw::{Chan, CtlInfo, DpiInfo, DrawMsg, DrawOp, Point, Rectangle, Refresh, encode_msg};
use r::{Access, OpenFlags, OpenMode};

r::main!(run);

fn open_rw(path: &str) -> Result<r::Fd, &'static str> {
    let c = r::cstr(path.as_bytes()).map_err(|_| "bad path")?;
    r::open(
        &c,
        OpenMode {
            access: Access::ReadWrite,
            flags: OpenFlags::empty(),
        },
    )
    .map_err(|_| "open rw failed")
}

fn open_ro(path: &str) -> Result<r::Fd, &'static str> {
    let c = r::cstr(path.as_bytes()).map_err(|_| "bad path")?;
    r::open(
        &c,
        OpenMode {
            access: Access::Read,
            flags: OpenFlags::empty(),
        },
    )
    .map_err(|_| "open ro failed")
}

#[allow(clippy::too_many_lines)]
fn run(_args: r::Args) -> Result<(), &'static str> {
    // 1. Check /dev/draw/dpi.
    let dpi_fd = open_ro("/dev/draw/dpi")?;
    let mut dpi_buf = [0u8; 64];
    let n = r::read(dpi_fd, &mut dpi_buf).map_err(|_| "read dpi failed")?;
    let _ = r::close(dpi_fd);
    let dpi_str = core::str::from_utf8(&dpi_buf[..n]).map_err(|_| "dpi utf8")?;
    let dpi = DpiInfo::parse(dpi_str).ok_or("dpi parse failed")?;
    if dpi.dpi < 72 {
        return Err("dpi out of range");
    }

    // 2. Open /dev/draw/new and parse 144-byte ctl header.
    let ctl_fd = open_ro("/dev/draw/new")?;
    let mut ctl_buf = [0u8; 160];
    let cn = r::read(ctl_fd, &mut ctl_buf).map_err(|_| "read draw/new failed")?;
    let ctl_str = core::str::from_utf8(&ctl_buf[..cn]).map_err(|_| "ctl utf8")?;
    let ctl = CtlInfo::parse(ctl_str).ok_or("ctl parse failed")?;
    if ctl.r.dx() < 64 || ctl.r.dy() < 64 {
        let _ = r::close(ctl_fd);
        return Err("screen rect too small");
    }

    // 3. Open /dev/draw/<n>/data and draw an alpha-blended rect + read back pixels.
    let data_path = format!("/dev/draw/{}/data", ctl.client_id);
    let data_fd = open_rw(&data_path)?;

    let mut batch = Vec::new();
    // Solid blue background rect (id 1) and semi-transparent red (id 2).
    encode_msg(
        &DrawMsg::AllocImage {
            id: 1,
            screen_id: 0,
            refresh: Refresh::Backup,
            chan: Chan::RGBA32,
            repl: true,
            r: Rectangle::new(0, 0, 1, 1),
            clipr: Rectangle::new(0, 0, 1, 1),
            color: 0x0000_ffff,
        },
        &mut batch,
    );
    encode_msg(
        &DrawMsg::AllocImage {
            id: 2,
            screen_id: 0,
            refresh: Refresh::Backup,
            chan: Chan::RGBA32,
            repl: true,
            r: Rectangle::new(0, 0, 1, 1),
            clipr: Rectangle::new(0, 0, 1, 1),
            color: 0xff00_0080,
        },
        &mut batch,
    );
    // Paint [0..32, 0..32] blue, then blend 50% red over [8..24, 8..24], flush, and read (10,10).
    encode_msg(&DrawMsg::SetOp { op: DrawOp::S }, &mut batch);
    encode_msg(
        &DrawMsg::Draw {
            dst_id: 0,
            src_id: 1,
            mask_id: 0,
            dstr: Rectangle::new(0, 0, 32, 32),
            srcp: Point::ZERO,
            maskp: Point::ZERO,
        },
        &mut batch,
    );
    encode_msg(&DrawMsg::SetOp { op: DrawOp::SoverD }, &mut batch);
    encode_msg(
        &DrawMsg::Draw {
            dst_id: 0,
            src_id: 2,
            mask_id: 0,
            dstr: Rectangle::new(8, 8, 24, 24),
            srcp: Point::ZERO,
            maskp: Point::ZERO,
        },
        &mut batch,
    );
    encode_msg(&DrawMsg::Flush, &mut batch);
    encode_msg(
        &DrawMsg::ReadPixels {
            id: 0,
            r: Rectangle::new(10, 10, 11, 11),
        },
        &mut batch,
    );

    r::write(data_fd, &batch).map_err(|_| "write draw/data failed")?;
    let mut px = [0u8; 4];
    let pn = r::read(data_fd, &mut px).map_err(|_| "read draw/data reply failed")?;
    if pn != 4 {
        let _ = r::close(data_fd);
        let _ = r::close(ctl_fd);
        return Err("expected 4 pixel bytes");
    }
    // Screen is XRGB32: wire bytes are [b, g, r, x].
    if px[0] < 120 || px[0] > 135 || px[1] != 0 || px[2] < 120 || px[2] > 135 {
        let _ = r::close(data_fd);
        let _ = r::close(ctl_fd);
        return Err("alpha-blended pixel mismatch");
    }

    // 4. Verify /dev/screen header.
    let scr_fd = open_ro("/dev/screen")?;
    let mut shdr = [0u8; 60];
    let sn = r::read(scr_fd, &mut shdr).map_err(|_| "read /dev/screen failed")?;
    let _ = r::close(scr_fd);
    if sn != 60 || !core::str::from_utf8(&shdr).is_ok_and(|s| s.contains("x8r8g8b8")) {
        let _ = r::close(data_fd);
        let _ = r::close(ctl_fd);
        return Err("/dev/screen header mismatch");
    }

    let _ = r::close(data_fd);
    let _ = r::close(ctl_fd);
    Ok(())
}

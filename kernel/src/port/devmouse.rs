//! `#m`, the Plan 9 mouse & cursor device (`mouse(3)`):
//! - `/dev/mouse`: blocking 49-byte `m %11d %11d %11d %11d ` stream; writable to warp.
//! - `/dev/mousein`: host-owner event injection (`m dx dy b` relative, `A x y b` absolute).
//! - `/dev/mousectl`: `buttonmap`, `swap`, `scrollswap`, `accelerated`, `linear`, `reset`.
//! - `/dev/cursor`: 72-byte Plan 9 cursor image (`Point offset`, `clr[32]`, `set[32]`).

use alloc::format;
use alloc::string::String;
use alloc::sync::Arc;
use alloc::vec::Vec;

use abi::{DMDIR, OpenMode, QTDIR, QTFILE, Qid};

use crate::port::chan::{self, Chan, Walkqid};
use crate::port::dev::{self, Dev, Entry};
use crate::port::error::{EBADARG, EBADCTL, EBADSPEC, ENONEXIST, EPERM, Result};
use crate::port::lock::SpinLock;
use crate::port::proc::{self, Rendez};
use crate::port::{clock, devdraw, display};

const QDIR: u64 = 0;
const QMOUSE: u64 = 1;
const QMOUSEIN: u64 = 2;
const QMOUSECTL: u64 = 3;
const QCURSOR: u64 = 4;

const FILES: &[(&str, u64, u64, u32)] = &[
    ("cursor", QCURSOR, 72, 0o660),
    ("mouse", QMOUSE, 0, 0o660),
    ("mousectl", QMOUSECTL, 0, 0o220),
    ("mousein", QMOUSEIN, 0, 0o660),
];

/// Classic Plan 9 arrow cursor (16×16 white outline + black fill, hotspot (0, 0)).
#[rustfmt::skip]
const DEFAULT_ARROW_CLR: [u8; 32] = [
    0xff, 0xe0, 0xff, 0xe0, 0xff, 0xc0, 0xff, 0x00,
    0xff, 0x00, 0xff, 0x80, 0xff, 0xc0, 0xff, 0xe0,
    0xe7, 0xf0, 0xc3, 0xf8, 0x81, 0xfc, 0x00, 0xfe,
    0x00, 0x7e, 0x00, 0x3c, 0x00, 0x18, 0x00, 0x00,
];
#[rustfmt::skip]
const DEFAULT_ARROW_SET: [u8; 32] = [
    0x00, 0x00, 0x7f, 0xc0, 0x7f, 0x00, 0x7c, 0x00,
    0x7c, 0x00, 0x7e, 0x00, 0x7f, 0x00, 0x67, 0x80,
    0x43, 0xc0, 0x01, 0xe0, 0x00, 0xf0, 0x00, 0x78,
    0x00, 0x3c, 0x00, 0x18, 0x00, 0x00, 0x00, 0x00,
];

fn default_cursor_bytes() -> [u8; 72] {
    let mut b = [0u8; 72];
    b[8..40].copy_from_slice(&DEFAULT_ARROW_CLR);
    b[40..72].copy_from_slice(&DEFAULT_ARROW_SET);
    b
}

/// Snapshot of the current software/hardware cursor state (used by `devdraw`
/// when rendering a software cursor fallback on GOP displays).
#[derive(Debug, Clone, Copy)]
pub(crate) struct CursorSnapshot {
    pub(crate) x: i32,
    pub(crate) y: i32,
    pub(crate) hot_x: i32,
    pub(crate) hot_y: i32,
    pub(crate) clr: [u8; 32],
    pub(crate) set: [u8; 32],
    pub(crate) hw_active: bool,
    pub(crate) seq: u64,
}

struct MouseState {
    x: i32,
    y: i32,
    buttons: u32,
    msec: u64,
    seq: u64,
    cursor_seq: u64,
    last_read_seq: u64,
    buttonmap: [u8; 3],
    scrollswap: bool,
    accel: i32,
    cursor: [u8; 72],
    hw_cursor_ok: bool,
}

static MOUSE: SpinLock<MouseState> = SpinLock::new(MouseState {
    x: 0,
    y: 0,
    buttons: 0,
    msec: 0,
    seq: 0,
    cursor_seq: 0,
    last_read_seq: 0,
    buttonmap: [1, 2, 4],
    scrollswap: false,
    accel: 0,
    cursor: [0; 72],
    hw_cursor_ok: false,
});

static MOUSE_READY: Rendez = Rendez::new();

pub(crate) struct MouseDev;

pub(crate) static MOUSE_DEV: MouseDev = MouseDev;

/// Initializes default arrow cursor and pushes it to the active display backend.
pub(crate) fn init() {
    let cur = default_cursor_bytes();
    {
        let mut st = MOUSE.lock();
        st.cursor = cur;
        if let Some(mode) = display::active_mode() {
            st.x = mode.width.cast_signed() / 2;
            st.y = mode.height.cast_signed() / 2;
        }
    }
    upload_cursor(&cur);
}

pub(crate) fn cursor_snapshot() -> CursorSnapshot {
    let st = MOUSE.lock();
    let hot_x = i32::from_be_bytes([st.cursor[0], st.cursor[1], st.cursor[2], st.cursor[3]]);
    let hot_y = i32::from_be_bytes([st.cursor[4], st.cursor[5], st.cursor[6], st.cursor[7]]);
    let mut clr = [0u8; 32];
    let mut set = [0u8; 32];
    clr.copy_from_slice(&st.cursor[8..40]);
    set.copy_from_slice(&st.cursor[40..72]);
    CursorSnapshot {
        x: st.x,
        y: st.y,
        hot_x,
        hot_y,
        clr,
        set,
        hw_active: st.hw_cursor_ok,
        seq: st.seq.wrapping_add(st.cursor_seq),
    }
}

fn screen_bounds() -> (i32, i32) {
    display::active_mode().map_or((1024, 768), |m| (m.width.cast_signed(), m.height.cast_signed()))
}

fn map_buttons(raw: u32, map: [u8; 3], scrollswap: bool) -> u32 {
    let mut out = 0u32;
    for (bit, &dst) in map.iter().enumerate() {
        if raw & (1 << bit) != 0 {
            out |= u32::from(dst);
        }
    }
    let up = raw & 8 != 0;
    let dn = raw & 16 != 0;
    if scrollswap {
        if up {
            out |= 16;
        }
        if dn {
            out |= 8;
        }
    } else {
        if up {
            out |= 8;
        }
        if dn {
            out |= 16;
        }
    }
    out
}

/// Injects a relative pointer delta `(dx, dy)` and raw button bitmask.
pub(crate) fn inject_rel(dx: i32, dy: i32, raw_buttons: u32) {
    let (w, h) = screen_bounds();
    let now_ms = clock::now_ns() / 1_000_000;
    let (nx, ny) = {
        let mut st = MOUSE.lock();
        let scale = if st.accel > 0 && (dx.abs() + dy.abs()) > 4 {
            1 + st.accel
        } else {
            1
        };
        st.x = (st.x + dx * scale).clamp(0, (w - 1).max(0));
        st.y = (st.y + dy * scale).clamp(0, (h - 1).max(0));
        st.buttons = map_buttons(raw_buttons, st.buttonmap, st.scrollswap);
        st.msec = now_ms;
        st.seq = st.seq.wrapping_add(1);
        (st.x, st.y)
    };
    if let Some(b) = display::active()
        && !b.move_cursor(nx, ny)
    {
        devdraw::sync_software_cursor();
    }
    MOUSE_READY.wakeup();
}

/// Injects an absolute screen position `(x, y)` and raw button bitmask.
pub(crate) fn inject_abs(x: i32, y: i32, raw_buttons: u32) {
    let (w, h) = screen_bounds();
    let now_ms = clock::now_ns() / 1_000_000;
    let (nx, ny) = {
        let mut st = MOUSE.lock();
        st.x = x.clamp(0, (w - 1).max(0));
        st.y = y.clamp(0, (h - 1).max(0));
        st.buttons = map_buttons(raw_buttons, st.buttonmap, st.scrollswap);
        st.msec = now_ms;
        st.seq = st.seq.wrapping_add(1);
        (st.x, st.y)
    };
    if let Some(b) = display::active()
        && !b.move_cursor(nx, ny)
    {
        devdraw::sync_software_cursor();
    }
    MOUSE_READY.wakeup();
}

fn warp(x: i32, y: i32) {
    let (w, h) = screen_bounds();
    let now_ms = clock::now_ns() / 1_000_000;
    let (nx, ny) = {
        let mut st = MOUSE.lock();
        st.x = x.clamp(0, (w - 1).max(0));
        st.y = y.clamp(0, (h - 1).max(0));
        st.msec = now_ms;
        st.seq = st.seq.wrapping_add(1);
        (st.x, st.y)
    };
    if let Some(b) = display::active()
        && !b.move_cursor(nx, ny)
    {
        devdraw::sync_software_cursor();
    }
    MOUSE_READY.wakeup();
}

/// Converts a 72-byte Plan 9 cursor (`offset(8) + clr(32) + set(32)`) into a
/// 64×64 BGRA hardware cursor image and pushes it to the active display backend.
fn upload_cursor(bytes: &[u8; 72]) {
    let hot_x = i32::from_be_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]).abs();
    let hot_y = i32::from_be_bytes([bytes[4], bytes[5], bytes[6], bytes[7]]).abs();
    let clr = &bytes[8..40];
    let set = &bytes[40..72];
    let mut bgra = [0u32; 64 * 64];
    for row in 0..16usize {
        let c_bits = u16::from_be_bytes([clr[row * 2], clr[row * 2 + 1]]);
        let s_bits = u16::from_be_bytes([set[row * 2], set[row * 2 + 1]]);
        for col in 0..16usize {
            let mask = 0x8000u16 >> col;
            let px = if s_bits & mask != 0 {
                0xff00_0000u32 // opaque black
            } else if c_bits & mask != 0 {
                0xffff_ffffu32 // opaque white
            } else {
                0x0000_0000u32 // transparent
            };
            bgra[row * 64 + col] = px;
        }
    }
    let (x, y) = {
        let st = MOUSE.lock();
        (st.x, st.y)
    };
    let ok = if let Some(b) = display::active() {
        let set_ok = b.set_cursor(&bgra, hot_x, hot_y);
        if set_ok {
            let _ = b.move_cursor(x, y);
        }
        set_ok
    } else {
        false
    };
    {
        let mut st = MOUSE.lock();
        st.hw_cursor_ok = ok;
        st.cursor_seq = st.cursor_seq.wrapping_add(1);
    }
    if !ok {
        devdraw::sync_software_cursor();
    }
}

fn format_mouse(x: i32, y: i32, buttons: u32, msec: u64) -> String {
    format!("m{x:>11} {y:>11} {buttons:>11} {msec:>11} ")
}

fn qid(path: u64) -> Qid {
    Qid {
        path,
        vers: 0,
        ty: if path == QDIR { QTDIR } else { QTFILE },
    }
}

fn dirgen(_: &Chan, i: usize) -> Option<Entry> {
    let &(name, path, len, perm) = FILES.get(i)?;
    Some(Entry::new(name, qid(path), len, perm))
}

fn perm(path: u64) -> u32 {
    if path == QDIR {
        return DMDIR | 0o555;
    }
    FILES.iter().find(|f| f.1 == path).map_or(0, |f| f.3)
}

impl Dev for MouseDev {
    fn dc(&self) -> char {
        'm'
    }

    fn name(&self) -> &'static str {
        "mouse"
    }

    fn attach(&self, spec: &str) -> Result<Chan> {
        if !spec.is_empty() {
            return Err(EBADSPEC.into());
        }
        Ok(Chan::new(&MOUSE_DEV, 0, qid(QDIR), String::from("#m")))
    }

    fn walk(&self, c: &Chan, names: &[&str]) -> Result<Walkqid> {
        dev::walk_gen(c, names, &dirgen, &dev::flat(qid(QDIR)))
    }

    fn stat(&self, c: &Chan) -> Result<Vec<u8>> {
        let e = match c.qid.path {
            QDIR => Entry::new(chan::last_elem(c.name()), c.qid, 0, perm(QDIR)),
            p => {
                let f = FILES.iter().find(|f| f.1 == p).ok_or(ENONEXIST)?;
                Entry::new(f.0, c.qid, f.2, f.3)
            }
        };
        Ok(e.encode_chan(c))
    }

    fn open(&self, c: Chan, mode: OpenMode) -> Result<Arc<Chan>> {
        let p = perm(c.qid.path);
        dev::open_checked(c, mode, p)
    }

    fn read(&self, c: &Chan, buf: &mut [u8], offset: u64) -> Result<usize> {
        match c.qid.path {
            QDIR => dev::dirread_gen(c, buf, offset, &dirgen),
            QMOUSE => {
                let s = proc::sleepable().ok_or(EPERM)?;
                MOUSE_READY.sleep(&s, || {
                    let st = MOUSE.lock();
                    st.seq != st.last_read_seq
                });
                let (line, hw_ok) = {
                    let mut st = MOUSE.lock();
                    st.last_read_seq = st.seq;
                    (format_mouse(st.x, st.y, st.buttons, st.msec), st.hw_cursor_ok)
                };
                if !hw_ok {
                    devdraw::sync_software_cursor();
                }
                let bytes = line.as_bytes();
                let n = bytes.len().min(buf.len());
                buf[..n].copy_from_slice(&bytes[..n]);
                Ok(n)
            }
            QMOUSEIN => {
                let line = {
                    let st = MOUSE.lock();
                    format_mouse(st.x, st.y, st.buttons, st.msec)
                };
                Ok(dev::read_bytes(line.as_bytes(), buf, offset))
            }
            QCURSOR => {
                let cur = MOUSE.lock().cursor;
                Ok(dev::read_bytes(&cur, buf, offset))
            }
            _ => Err(EPERM.into()),
        }
    }

    fn write(&self, c: &Chan, buf: &[u8], _offset: u64) -> Result<usize> {
        match c.qid.path {
            QMOUSE => {
                let s = core::str::from_utf8(buf).map_err(|_| EBADARG)?;
                let s = s.strip_prefix('m').unwrap_or(s).trim();
                let mut it = s.split_ascii_whitespace();
                let x: i32 = it.next().ok_or(EBADARG)?.parse().map_err(|_| EBADARG)?;
                let y: i32 = it.next().ok_or(EBADARG)?.parse().map_err(|_| EBADARG)?;
                warp(x, y);
                Ok(buf.len())
            }
            QMOUSEIN => {
                let text = core::str::from_utf8(buf).map_err(|_| EBADARG)?.trim();
                let (abs, rest) = if let Some(r) = text.strip_prefix('A') {
                    (true, r)
                } else if let Some(r) = text.strip_prefix('m') {
                    (false, r)
                } else {
                    return Err(EBADARG.into());
                };
                let mut it = rest.split_ascii_whitespace();
                let px: i32 = it.next().ok_or(EBADARG)?.parse().map_err(|_| EBADARG)?;
                let py: i32 = it.next().ok_or(EBADARG)?.parse().map_err(|_| EBADARG)?;
                let btns: u32 = it.next().and_then(|v| v.parse().ok()).unwrap_or(0);
                if abs {
                    inject_abs(px, py, btns);
                } else {
                    inject_rel(px, py, btns);
                }
                Ok(buf.len())
            }
            QMOUSECTL => {
                let text = core::str::from_utf8(buf).map_err(|_| EBADCTL)?;
                let words: Vec<&str> = text.split_ascii_whitespace().collect();
                let mut st = MOUSE.lock();
                match words.as_slice() {
                    ["swap"] => st.buttonmap.swap(0, 2),
                    ["scrollswap"] => st.scrollswap = !st.scrollswap,
                    ["linear"] => st.accel = 0,
                    ["accelerated"] => st.accel = 1,
                    ["accelerated", n] => st.accel = n.parse().map_err(|_| EBADCTL)?,
                    ["buttonmap"] => st.buttonmap = [1, 2, 4],
                    ["buttonmap", spec] if spec.len() == 3 => {
                        let b = spec.as_bytes();
                        for (i, &ch) in b.iter().enumerate() {
                            if !(b'1'..=b'3').contains(&ch) {
                                return Err(EBADCTL.into());
                            }
                            st.buttonmap[i] = 1 << (ch - b'1');
                        }
                    }
                    ["reset"] => {
                        st.buttonmap = [1, 2, 4];
                        st.scrollswap = false;
                        st.accel = 0;
                    }
                    _ => return Err(EBADCTL.into()),
                }
                Ok(buf.len())
            }
            QCURSOR => {
                let cur = if buf.is_empty() {
                    default_cursor_bytes()
                } else if buf.len() >= 72 {
                    let mut c = [0u8; 72];
                    c.copy_from_slice(&buf[..72]);
                    c
                } else {
                    return Err(EBADARG.into());
                };
                MOUSE.lock().cursor = cur;
                upload_cursor(&cur);
                Ok(buf.len())
            }
            _ => Err(EPERM.into()),
        }
    }
}

//! Mouse, keyboard, cursor, and snarf buffer helpers (`mouse(2)` / `keyboard(2)`).

use alloc::format;
use alloc::string::String;
use alloc::sync::Arc;
use alloc::vec::Vec;

use memdraw::Point;
use r::thread::Channel;
use r::{Access, OpenFlags, OpenMode};

// Plan 9 special key runes (9front `keyboard.h`).
pub const KSOH: char = '\x01';
pub const KEOF: char = '\x04';
pub const KBS: char = '\x08';
pub const KNAK: char = '\x15';
pub const KWORD: char = '\x17';
pub const KESC: char = '\x1b';
pub const KDEL: char = '\x7f';
pub const KHOME: char = '\u{F00D}';
pub const KUP: char = '\u{F00E}';
pub const KPGUP: char = '\u{F00F}';
pub const KLEFT: char = '\u{F011}';
pub const KRIGHT: char = '\u{F012}';
pub const KPGDOWN: char = '\u{F013}';
pub const KINS: char = '\u{F014}';
pub const KEND: char = '\u{F018}';
pub const KDOWN: char = '\u{F800}';
/// Consumer-control (media) keys, as a descriptor keyboard reports them. Plan R has no audio or
/// media service yet, so rio takes and drops them: no window sees them as text.
pub const KMUTE: char = '\u{F0B0}';
pub const KVOLDOWN: char = '\u{F0B1}';
pub const KVOLUP: char = '\u{F0B2}';
pub const KPLAYPAUSE: char = '\u{F0B3}';
pub const KNEXTTRACK: char = '\u{F0B4}';
pub const KPREVTRACK: char = '\u{F0B5}';
pub const KSTOPMEDIA: char = '\u{F0B6}';

/// True for the media keys above.
#[must_use]
pub const fn is_media_key(c: char) -> bool {
    matches!(c, '\u{F0B0}'..='\u{F0B6}')
}

/// Alt-Tab: rio takes it and moves focus to the next window; no window sees it.
pub const KALTTAB: char = '\u{F0A7}';

/// Decoded mouse event from `/dev/mouse`.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct Mouse {
    pub xy: Point,
    pub buttons: u32,
    pub msec: u64,
    /// True if `rio` sent an `'r'` resize notification.
    pub resized: bool,
}

/// Parses a 49-byte Plan 9 `/dev/mouse` record (`m x y buttons msec` or `r ...`).
#[must_use]
pub fn parse_mouse_msg(buf: &[u8]) -> Option<Mouse> {
    let s = core::str::from_utf8(buf).ok()?.trim();
    let (resized, rest) = if let Some(r) = s.strip_prefix('r') {
        (true, r)
    } else {
        (false, s.strip_prefix('m')?)
    };
    let mut it = rest.split_ascii_whitespace();
    let x = it.next()?.parse().ok()?;
    let y = it.next()?.parse().ok()?;
    let buttons = it.next()?.parse().ok()?;
    let msec = it.next().and_then(|v| v.parse().ok()).unwrap_or(0);
    Some(Mouse {
        xy: Point::new(x, y),
        buttons,
        msec,
        resized,
    })
}

/// Parses one 9front `/dev/kbd` rune message (`c<utf8>\0`).
#[must_use]
pub fn parse_kbd_msg(buf: &[u8]) -> Option<char> {
    if buf.len() < 2 || buf[0] != b'c' {
        return None;
    }
    let end = buf[1..].iter().position(|&b| b == 0).map_or(buf.len(), |i| i + 1);
    let s = core::str::from_utf8(&buf[1..end]).ok()?;
    s.chars().next()
}

/// Background `/dev/mouse` reader publishing [`Mouse`] events on a channel.
#[derive(Debug)]
pub struct MouseCtl {
    pub ch: Arc<Channel<Mouse>>,
}

impl MouseCtl {
    pub fn start(path: &str) -> Result<Self, &'static str> {
        let c = r::cstr(path.as_bytes()).map_err(|_| "bad mouse path")?;
        let fd = r::open(
            &c,
            OpenMode {
                access: Access::Read,
                flags: OpenFlags::empty(),
            },
        )
        .map_err(|_| "cannot open /dev/mouse")?;
        let ch = Arc::new(Channel::bounded(32));
        let tx = Arc::clone(&ch);
        r::thread::spawn(move || {
            let mut buf = [0u8; 64];
            loop {
                match r::read(fd, &mut buf) {
                    Ok(0) | Err(_) => break,
                    Ok(n) => {
                        if let Some(m) = parse_mouse_msg(&buf[..n]) {
                            let _ = tx.send(m);
                        }
                    }
                }
            }
            let _ = r::close(fd);
            tx.close();
        })
        .map_err(|_| "spawn mouse reader failed")?;
        Ok(Self { ch })
    }
}

/// Background `/dev/kbd` (with fallback to `/dev/cons`) reader publishing runes.
#[derive(Debug)]
pub struct KeyboardCtl {
    pub ch: Arc<Channel<char>>,
}

impl KeyboardCtl {
    pub fn start(path: &str) -> Result<Self, &'static str> {
        let c = r::cstr(path.as_bytes()).map_err(|_| "bad kbd path")?;
        let fd = r::open(
            &c,
            OpenMode {
                access: Access::Read,
                flags: OpenFlags::empty(),
            },
        )
        .map_err(|_| "cannot open /dev/kbd")?;
        let ch = Arc::new(Channel::bounded(64));
        let tx = Arc::clone(&ch);
        r::thread::spawn(move || {
            let mut buf = [0u8; 64];
            loop {
                match r::read(fd, &mut buf) {
                    Ok(0) | Err(_) => break,
                    Ok(n) => {
                        if let Some(ch_val) = parse_kbd_msg(&buf[..n]) {
                            let _ = tx.send(ch_val);
                        }
                    }
                }
            }
            let _ = r::close(fd);
            tx.close();
        })
        .map_err(|_| "spawn kbd reader failed")?;
        Ok(Self { ch })
    }
}

/// Sets `/dev/cursor` to `cursor` (`None` resets to the default arrow cursor).
pub fn set_cursor(cursor: Option<&[u8; 72]>) {
    let Ok(c) = r::cstr(b"/dev/cursor") else {
        return;
    };
    let Ok(fd) = r::open(
        &c,
        OpenMode {
            access: Access::Write,
            flags: OpenFlags::empty(),
        },
    ) else {
        return;
    };
    match cursor {
        Some(bytes) => {
            let _ = r::write(fd, bytes);
        }
        None => {
            let _ = r::write(fd, &[]);
        }
    }
    let _ = r::close(fd);
}

/// Warps the mouse pointer to `pt`.
pub fn warp_mouse(pt: Point) {
    let Ok(c) = r::cstr(b"/dev/mouse") else {
        return;
    };
    let Ok(fd) = r::open(
        &c,
        OpenMode {
            access: Access::Write,
            flags: OpenFlags::empty(),
        },
    ) else {
        return;
    };
    let msg = format!("m {} {}", pt.x, pt.y);
    let _ = r::write(fd, msg.as_bytes());
    let _ = r::close(fd);
}

/// Reads the global `/dev/snarf` clipboard buffer if present.
#[must_use]
pub fn read_snarf() -> String {
    let Ok(c) = r::cstr(b"/dev/snarf") else {
        return String::new();
    };
    let Ok(fd) = r::open(
        &c,
        OpenMode {
            access: Access::Read,
            flags: OpenFlags::empty(),
        },
    ) else {
        return String::new();
    };
    let mut out = Vec::new();
    let mut buf = [0u8; 4096];
    loop {
        match r::read(fd, &mut buf) {
            Ok(0) | Err(_) => break,
            Ok(n) => out.extend_from_slice(&buf[..n]),
        }
    }
    let _ = r::close(fd);
    String::from_utf8_lossy(&out).into_owned()
}

/// Writes `text` into the global `/dev/snarf` clipboard buffer if present.
pub fn write_snarf(text: &str) {
    let Ok(c) = r::cstr(b"/dev/snarf") else {
        return;
    };
    let Ok(fd) = r::open(
        &c,
        OpenMode {
            access: Access::Write,
            flags: OpenFlags::TRUNC,
        },
    ) else {
        return;
    };
    let _ = r::write(fd, text.as_bytes());
    let _ = r::close(fd);
}

//! Pure-Rust X11 wire client over Unix domain sockets (`$DISPLAY` + `~/.Xauthority`).
//!
//! Zero crates.io dependencies (`#![forbid(unsafe_code)]`). Supports creating a
//! `TrueColor` window, blitting dirty rectangles from a `memdraw::MemImage` via
//! chunked `PutImage` (`ZPixmap`), and decoding keyboard/mouse/expose/resize events.

use std::collections::VecDeque;
use std::env;
use std::fs;
use std::io::{Read, Write};
use std::os::unix::net::UnixStream;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::{Instant, SystemTime, UNIX_EPOCH};

use memdraw::{MemImage, Rectangle};

/// Decoded X11 input/window event forwarded to `GuiState`.
#[derive(Debug, Clone)]
pub(crate) enum X11Event {
    Expose,
    Resize { width: i32, height: i32 },
    Mouse { x: i32, y: i32, buttons: u32, msec: u64 },
    Key { ch: char },
}

/// Active X11 display connection + window/GC resource IDs.
pub(crate) struct X11Window {
    stream: UnixStream,
    win_id: u32,
    gc_id: u32,
    depth: u8,
    width: u16,
    height: u16,
}

impl X11Window {
    /// Connects to `$DISPLAY`, authenticates via `$XAUTHORITY`/`~/.Xauthority`,
    /// creates and maps a `width × height` window titled `"Plan R rterm"`, and
    /// spawns a background event-reader thread pushing into `events`.
    pub(crate) fn open(width: u16, height: u16, events: Arc<Mutex<VecDeque<X11Event>>>) -> Result<Self, String> {
        let display = env::var("DISPLAY").map_err(|_| "DISPLAY environment variable not set")?;
        let display_num = parse_display_num(&display)?;
        let sock_path = format!("/tmp/.X11-unix/X{display_num}");
        let mut stream = UnixStream::connect(&sock_path).map_err(|e| format!("X11 connect {sock_path}: {e}"))?;

        let (auth_name, auth_data) = read_xauthority(&display_num).unwrap_or_default();
        let (xid_base, root_win, root_depth, root_visual) = handshake(&mut stream, &auth_name, &auth_data)?;

        let win_id = xid_base + 1;
        let gc_id = xid_base + 2;

        // CreateWindow (opcode 1) with CWEventMask.
        let event_mask: u32 = 0x0000_0001 // KeyPress
            | 0x0000_0002 // KeyRelease
            | 0x0000_0004 // ButtonPress
            | 0x0000_0008 // ButtonRelease
            | 0x0000_0040 // PointerMotion
            | 0x0000_8000 // Exposure
            | 0x0002_0000; // StructureNotify
        let mut req = Vec::with_capacity(36);
        req.push(1); // CreateWindow
        req.push(root_depth);
        req.extend_from_slice(&9u16.to_le_bytes()); // length = 9 words (36 bytes)
        req.extend_from_slice(&win_id.to_le_bytes());
        req.extend_from_slice(&root_win.to_le_bytes());
        req.extend_from_slice(&0i16.to_le_bytes()); // x
        req.extend_from_slice(&0i16.to_le_bytes()); // y
        req.extend_from_slice(&width.to_le_bytes());
        req.extend_from_slice(&height.to_le_bytes());
        req.extend_from_slice(&0u16.to_le_bytes()); // border_width
        req.extend_from_slice(&1u16.to_le_bytes()); // InputOutput
        req.extend_from_slice(&root_visual.to_le_bytes());
        req.extend_from_slice(&0x0000_0800u32.to_le_bytes()); // CWEventMask
        req.extend_from_slice(&event_mask.to_le_bytes());
        stream.write_all(&req).map_err(|e| format!("X11 CreateWindow: {e}"))?;

        // ChangeProperty (opcode 18): WM_NAME (atom 39) = STRING (atom 31) "Plan R rterm".
        let title = b"Plan R rterm";
        let pad = (4 - (title.len() % 4)) % 4;
        let words = u16::try_from((24 + title.len() + pad) / 4).unwrap_or(6);
        let mut prop = Vec::with_capacity(24 + title.len() + pad);
        prop.push(18); // ChangeProperty
        prop.push(0); // Replace
        prop.extend_from_slice(&words.to_le_bytes());
        prop.extend_from_slice(&win_id.to_le_bytes());
        prop.extend_from_slice(&39u32.to_le_bytes()); // WM_NAME
        prop.extend_from_slice(&31u32.to_le_bytes()); // STRING
        prop.push(8); // format = 8-bit
        prop.extend_from_slice(&[0u8; 3]);
        prop.extend_from_slice(&(u32::try_from(title.len()).unwrap_or(0)).to_le_bytes());
        prop.extend_from_slice(title);
        prop.resize(prop.len() + pad, 0);
        stream
            .write_all(&prop)
            .map_err(|e| format!("X11 ChangeProperty: {e}"))?;

        // CreateGC (opcode 55) with empty value list.
        let mut gc = Vec::with_capacity(16);
        gc.push(55);
        gc.push(0);
        gc.extend_from_slice(&4u16.to_le_bytes());
        gc.extend_from_slice(&gc_id.to_le_bytes());
        gc.extend_from_slice(&win_id.to_le_bytes());
        gc.extend_from_slice(&0u32.to_le_bytes());
        stream.write_all(&gc).map_err(|e| format!("X11 CreateGC: {e}"))?;

        // MapWindow (opcode 8).
        let mut map = Vec::with_capacity(8);
        map.push(8);
        map.push(0);
        map.extend_from_slice(&2u16.to_le_bytes());
        map.extend_from_slice(&win_id.to_le_bytes());
        stream.write_all(&map).map_err(|e| format!("X11 MapWindow: {e}"))?;
        stream.flush().map_err(|e| format!("X11 flush: {e}"))?;

        // Spawn event reader thread on a cloned handle.
        let reader = stream.try_clone().map_err(|e| format!("X11 clone stream: {e}"))?;
        std::thread::spawn(move || event_loop(reader, &events));

        Ok(Self {
            stream,
            win_id,
            gc_id,
            depth: root_depth,
            width,
            height,
        })
    }

    /// Blits dirty rectangle `rect` from `screen` (`RGBA32`/`XRGB32`) to the X11 window.
    pub(crate) fn put_rect(&mut self, screen: &MemImage, rect: Rectangle) -> Result<(), String> {
        let clip = rect.clip(screen.r);
        if clip.is_empty() {
            return Ok(());
        }
        let w = usize::try_from(clip.dx()).unwrap_or(0);
        let h = usize::try_from(clip.dy()).unwrap_or(0);
        if w == 0 || h == 0 {
            return Ok(());
        }

        // Send horizontal strips of at most 32 rows to stay well under the
        // 256 KiB standard X11 request limit (`u16::MAX * 4`).
        let max_rows = (200_000 / (w * 4).max(1)).clamp(1, 32);
        let mut row = 0usize;
        while row < h {
            let chunk_h = (h - row).min(max_rows);
            let data_bytes = w * chunk_h * 4;
            let total_bytes = 24 + data_bytes;
            let words = u16::try_from(total_bytes / 4).map_err(|_| "X11 PutImage chunk too large")?;

            let mut req = Vec::with_capacity(total_bytes);
            req.push(72); // PutImage
            req.push(2); // ZPixmap
            req.extend_from_slice(&words.to_le_bytes());
            req.extend_from_slice(&self.win_id.to_le_bytes());
            req.extend_from_slice(&self.gc_id.to_le_bytes());
            req.extend_from_slice(&(u16::try_from(w).unwrap_or(0)).to_le_bytes());
            req.extend_from_slice(&(u16::try_from(chunk_h).unwrap_or(0)).to_le_bytes());
            let dst_x = i16::try_from(clip.min.x).unwrap_or(0);
            let dst_y = i16::try_from(clip.min.y + i32::try_from(row).unwrap_or(0)).unwrap_or(0);
            req.extend_from_slice(&dst_x.to_le_bytes());
            req.extend_from_slice(&dst_y.to_le_bytes());
            req.push(0); // left_pad
            req.push(self.depth);
            req.extend_from_slice(&[0u8; 2]);

            for dy in 0..chunk_h {
                let sy = clip.min.y + i32::try_from(row + dy).unwrap_or(0);
                for dx in 0..w {
                    let sx = clip.min.x + i32::try_from(dx).unwrap_or(0);
                    let px = screen.get_pixel(sx, sy);
                    // X11 little-endian TrueColor BGRX: [B, G, R, 0].
                    req.push(px.b);
                    req.push(px.g);
                    req.push(px.r);
                    req.push(0);
                }
            }
            self.stream
                .write_all(&req)
                .map_err(|e| format!("X11 PutImage write: {e}"))?;
            row += chunk_h;
        }
        self.stream.flush().map_err(|e| format!("X11 flush: {e}"))?;
        Ok(())
    }

    pub(crate) fn update_size(&mut self, width: i32, height: i32) {
        self.width = u16::try_from(width.max(1)).unwrap_or(self.width);
        self.height = u16::try_from(height.max(1)).unwrap_or(self.height);
    }
}

fn parse_display_num(display: &str) -> Result<String, String> {
    let after_colon = display
        .rsplit_once(':')
        .map(|(_, r)| r)
        .ok_or_else(|| format!("bad DISPLAY {display:?}"))?;
    let num = after_colon.split('.').next().unwrap_or("");
    if num.is_empty() || !num.chars().all(|c| c.is_ascii_digit()) {
        return Err(format!("bad DISPLAY number in {display:?}"));
    }
    Ok(String::from(num))
}

fn read_xauthority(display_num: &str) -> Option<(Vec<u8>, Vec<u8>)> {
    let path = env::var_os("XAUTHORITY")
        .map(PathBuf::from)
        .or_else(|| env::var_os("HOME").map(|h| PathBuf::from(h).join(".Xauthority")))?;
    let data = fs::read(path).ok()?;
    let mut off = 0usize;
    let mut fallback = None;

    while off + 2 <= data.len() {
        let _family = u16::from_be_bytes([data[off], data[off + 1]]);
        off += 2;
        let _addr = read_be_slice(&data, &mut off)?;
        let num = read_be_slice(&data, &mut off)?;
        let name = read_be_slice(&data, &mut off)?;
        let cookie = read_be_slice(&data, &mut off)?;
        if name == b"MIT-MAGIC-COOKIE-1" {
            if num == display_num.as_bytes() {
                return Some((name.to_vec(), cookie.to_vec()));
            }
            if fallback.is_none() {
                fallback = Some((name.to_vec(), cookie.to_vec()));
            }
        }
    }
    fallback
}

fn read_be_slice<'a>(buf: &'a [u8], off: &mut usize) -> Option<&'a [u8]> {
    let hdr = buf.get(*off..*off + 2)?;
    let len = usize::from(u16::from_be_bytes([hdr[0], hdr[1]]));
    *off += 2;
    let slice = buf.get(*off..*off + len)?;
    *off += len;
    Some(slice)
}

fn handshake(stream: &mut UnixStream, auth_name: &[u8], auth_data: &[u8]) -> Result<(u32, u32, u8, u32), String> {
    let pad_n = (4 - (auth_name.len() % 4)) % 4;
    let pad_d = (4 - (auth_data.len() % 4)) % 4;
    let mut req = Vec::with_capacity(12 + auth_name.len() + pad_n + auth_data.len() + pad_d);
    req.push(b'l'); // LSBFirst
    req.push(0);
    req.extend_from_slice(&11u16.to_le_bytes()); // major 11
    req.extend_from_slice(&0u16.to_le_bytes()); // minor 0
    req.extend_from_slice(&(u16::try_from(auth_name.len()).unwrap_or(0)).to_le_bytes());
    req.extend_from_slice(&(u16::try_from(auth_data.len()).unwrap_or(0)).to_le_bytes());
    req.extend_from_slice(&0u16.to_le_bytes());
    req.extend_from_slice(auth_name);
    req.resize(req.len() + pad_n, 0);
    req.extend_from_slice(auth_data);
    req.resize(req.len() + pad_d, 0);

    stream.write_all(&req).map_err(|e| format!("X11 setup write: {e}"))?;
    stream.flush().map_err(|e| format!("X11 setup flush: {e}"))?;

    let mut hdr = [0u8; 8];
    stream
        .read_exact(&mut hdr)
        .map_err(|e| format!("X11 setup read header: {e}"))?;
    let add_words = usize::from(u16::from_le_bytes([hdr[6], hdr[7]]));
    let mut body = vec![0u8; add_words * 4];
    stream
        .read_exact(&mut body)
        .map_err(|e| format!("X11 setup read body: {e}"))?;

    if hdr[0] != 1 {
        let reason_len = usize::from(hdr[1]).min(body.len());
        let reason = String::from_utf8_lossy(&body[..reason_len]);
        return Err(format!("X11 setup rejected (status {}): {reason}", hdr[0]));
    }
    if body.len() < 32 {
        return Err(String::from("X11 setup reply truncated"));
    }

    let xid_base = u32::from_le_bytes([body[4], body[5], body[6], body[7]]);
    let vendor_len = usize::from(u16::from_le_bytes([body[16], body[17]]));
    let num_formats = usize::from(body[21]);
    let vendor_padded = (vendor_len + 3) & !3;
    let screen_off = 32 + vendor_padded + num_formats * 8;
    if screen_off + 40 > body.len() {
        return Err(String::from("X11 setup reply missing root screen"));
    }
    let root_win = u32::from_le_bytes([
        body[screen_off],
        body[screen_off + 1],
        body[screen_off + 2],
        body[screen_off + 3],
    ]);
    let root_visual = u32::from_le_bytes([
        body[screen_off + 32],
        body[screen_off + 33],
        body[screen_off + 34],
        body[screen_off + 35],
    ]);
    let root_depth = body[screen_off + 38];
    Ok((xid_base, root_win, root_depth, root_visual))
}

fn event_loop(mut stream: UnixStream, events: &Arc<Mutex<VecDeque<X11Event>>>) {
    let start = Instant::now();
    let _epoch_ms = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_millis());
    let mut buttons: u32 = 0;
    let mut buf = [0u8; 32];

    while stream.read_exact(&mut buf).is_ok() {
        let code = buf[0] & 0x7f;
        let msec = u64::try_from(start.elapsed().as_millis()).unwrap_or(u64::MAX);
        match code {
            2 => {
                // KeyPress
                let keycode = buf[1];
                let state = u16::from_le_bytes([buf[28], buf[29]]);
                let shift = state & 1 != 0;
                let ctrl = state & 4 != 0;
                if let Some(ch) = x11_keycode_to_char(keycode, shift, ctrl) {
                    events.lock().unwrap().push_back(X11Event::Key { ch });
                }
            }
            4 | 5 => {
                // ButtonPress / ButtonRelease
                let detail = buf[1];
                let x = i32::from(i16::from_le_bytes([buf[24], buf[25]]));
                let y = i32::from(i16::from_le_bytes([buf[26], buf[27]]));
                let bit = match detail {
                    1 => 1,
                    2 => 2,
                    3 => 4,
                    4 => 8,
                    5 => 16,
                    _ => 0,
                };
                if code == 4 {
                    buttons |= bit;
                } else {
                    buttons &= !bit;
                }
                events
                    .lock()
                    .unwrap()
                    .push_back(X11Event::Mouse { x, y, buttons, msec });
            }
            6 => {
                // MotionNotify
                let x = i32::from(i16::from_le_bytes([buf[24], buf[25]]));
                let y = i32::from(i16::from_le_bytes([buf[26], buf[27]]));
                events
                    .lock()
                    .unwrap()
                    .push_back(X11Event::Mouse { x, y, buttons, msec });
            }
            12 => {
                // Expose
                events.lock().unwrap().push_back(X11Event::Expose);
            }
            22 => {
                // ConfigureNotify
                let w = i32::from(u16::from_le_bytes([buf[20], buf[21]]));
                let h = i32::from(u16::from_le_bytes([buf[22], buf[23]]));
                if w > 0 && h > 0 {
                    events
                        .lock()
                        .unwrap()
                        .push_back(X11Event::Resize { width: w, height: h });
                }
            }
            _ => {}
        }
    }
}

/// Maps standard Linux evdev+8 X11 keycodes to Plan 9 UTF-8 runes / PUA keys.
#[allow(clippy::too_many_lines)]
fn x11_keycode_to_char(keycode: u8, shift: bool, ctrl: bool) -> Option<char> {
    let ev = keycode.checked_sub(8)?;
    let ch = match ev {
        1 => '\x1b',
        2 => {
            if shift {
                '!'
            } else {
                '1'
            }
        }
        3 => {
            if shift {
                '@'
            } else {
                '2'
            }
        }
        4 => {
            if shift {
                '#'
            } else {
                '3'
            }
        }
        5 => {
            if shift {
                '$'
            } else {
                '4'
            }
        }
        6 => {
            if shift {
                '%'
            } else {
                '5'
            }
        }
        7 => {
            if shift {
                '^'
            } else {
                '6'
            }
        }
        8 => {
            if shift {
                '&'
            } else {
                '7'
            }
        }
        9 => {
            if shift {
                '*'
            } else {
                '8'
            }
        }
        10 => {
            if shift {
                '('
            } else {
                '9'
            }
        }
        11 => {
            if shift {
                ')'
            } else {
                '0'
            }
        }
        12 => {
            if shift {
                '_'
            } else {
                '-'
            }
        }
        13 => {
            if shift {
                '+'
            } else {
                '='
            }
        }
        14 => '\x08',
        15 => '\t',
        16 => {
            if shift {
                'Q'
            } else {
                'q'
            }
        }
        17 => {
            if shift {
                'W'
            } else {
                'w'
            }
        }
        18 => {
            if shift {
                'E'
            } else {
                'e'
            }
        }
        19 => {
            if shift {
                'R'
            } else {
                'r'
            }
        }
        20 => {
            if shift {
                'T'
            } else {
                't'
            }
        }
        21 => {
            if shift {
                'Y'
            } else {
                'y'
            }
        }
        22 => {
            if shift {
                'U'
            } else {
                'u'
            }
        }
        23 => {
            if shift {
                'I'
            } else {
                'i'
            }
        }
        24 => {
            if shift {
                'O'
            } else {
                'o'
            }
        }
        25 => {
            if shift {
                'P'
            } else {
                'p'
            }
        }
        26 => {
            if shift {
                '{'
            } else {
                '['
            }
        }
        27 => {
            if shift {
                '}'
            } else {
                ']'
            }
        }
        28 => '\n',
        30 => {
            if shift {
                'A'
            } else {
                'a'
            }
        }
        31 => {
            if shift {
                'S'
            } else {
                's'
            }
        }
        32 => {
            if shift {
                'D'
            } else {
                'd'
            }
        }
        33 => {
            if shift {
                'F'
            } else {
                'f'
            }
        }
        34 => {
            if shift {
                'G'
            } else {
                'g'
            }
        }
        35 => {
            if shift {
                'H'
            } else {
                'h'
            }
        }
        36 => {
            if shift {
                'J'
            } else {
                'j'
            }
        }
        37 => {
            if shift {
                'K'
            } else {
                'k'
            }
        }
        38 => {
            if shift {
                'L'
            } else {
                'l'
            }
        }
        39 => {
            if shift {
                ':'
            } else {
                ';'
            }
        }
        40 => {
            if shift {
                '"'
            } else {
                '\''
            }
        }
        41 => {
            if shift {
                '~'
            } else {
                '`'
            }
        }
        43 => {
            if shift {
                '|'
            } else {
                '\\'
            }
        }
        44 => {
            if shift {
                'Z'
            } else {
                'z'
            }
        }
        45 => {
            if shift {
                'X'
            } else {
                'x'
            }
        }
        46 => {
            if shift {
                'C'
            } else {
                'c'
            }
        }
        47 => {
            if shift {
                'V'
            } else {
                'v'
            }
        }
        48 => {
            if shift {
                'B'
            } else {
                'b'
            }
        }
        49 => {
            if shift {
                'N'
            } else {
                'n'
            }
        }
        50 => {
            if shift {
                'M'
            } else {
                'm'
            }
        }
        51 => {
            if shift {
                '<'
            } else {
                ','
            }
        }
        52 => {
            if shift {
                '>'
            } else {
                '.'
            }
        }
        53 => {
            if shift {
                '?'
            } else {
                '/'
            }
        }
        57 => ' ',
        102 => '\u{F00D}', // Home
        103 => '\u{F00E}', // Up
        104 => '\u{F00F}', // PgUp
        105 => '\u{F011}', // Left
        106 => '\u{F012}', // Right
        107 => '\u{F018}', // End
        108 => '\u{F800}', // Down
        109 => '\u{F013}', // PgDn
        111 => '\x7f',     // Delete
        _ => return None,
    };
    if ctrl && ch.is_ascii_alphabetic() {
        let code = (ch.to_ascii_lowercase() as u8) - b'a' + 1;
        return Some(char::from(code));
    }
    Some(ch)
}

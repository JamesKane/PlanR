//! `usb/kb [-t] [-m] <ep_dir>`: user-space USB HID boot-protocol keyboard and
//! mouse (`-m`) driver, decoding 8-byte keyboard reports into Plan 9 `/dev/kbdin`
//! rune events and 3..4-byte mouse reports into `/dev/mousein`.

#![no_std]
#![no_main]
#![allow(clippy::result_large_err)]

extern crate alloc;

use alloc::collections::BTreeMap;
use alloc::format;
use alloc::string::String;
use alloc::vec::Vec;

use r::{Access, OpenFlags, OpenMode};

r::main!(run);

const MOD_CTRL: u8 = 0x11;
const MOD_SHIFT: u8 = 0x22;
const MOD_ALT: u8 = 0x44;
const KEY_TAB: u8 = 0x2b;

/// Translates a USB HID Usage Page 0x07 scancode and modifier mask into a byte.
fn decode_hid_key(mods: u8, code: u8) -> Option<u8> {
    let shift = (mods & MOD_SHIFT) != 0;
    let ctrl = (mods & MOD_CTRL) != 0;
    if (0x04..=0x1d).contains(&code) {
        let base = code - 0x04;
        if ctrl {
            return Some(base + 1);
        }
        return Some(if shift { b'A' + base } else { b'a' + base });
    }
    let (plain, shifted) = match code {
        0x1e => (b'1', b'!'),
        0x1f => (b'2', b'@'),
        0x20 => (b'3', b'#'),
        0x21 => (b'4', b'$'),
        0x22 => (b'5', b'%'),
        0x23 => (b'6', b'^'),
        0x24 => (b'7', b'&'),
        0x25 => (b'8', b'*'),
        0x26 => (b'9', b'('),
        0x27 => (b'0', b')'),
        0x28 => (b'\r', b'\r'),
        0x29 => (0x1b, 0x1b),
        0x2a => (0x08, 0x08),
        0x2b => (b'\t', b'\t'),
        0x2c => (b' ', b' '),
        0x2d => (b'-', b'_'),
        0x2e => (b'=', b'+'),
        0x2f => (b'[', b'{'),
        0x30 => (b']', b'}'),
        0x31 => (b'\\', b'|'),
        0x33 => (b';', b':'),
        0x34 => (b'\'', b'"'),
        0x35 => (b'`', b'~'),
        0x36 => (b',', b'<'),
        0x37 => (b'.', b'>'),
        0x38 => (b'/', b'?'),
        0x4c => (0x7f, 0x7f),
        _ => return None,
    };
    Some(if shift { shifted } else { plain })
}

/// Alt+Tab is not a character: rio takes it as a request to change windows.
fn is_alt_tab(mods: u8, code: u8) -> bool {
    code == KEY_TAB && mods & MOD_ALT != 0
}

/// Translates USB HID navigation/function scancodes to Plan 9 PUA runes.
fn decode_hid_special(code: u8) -> Option<char> {
    Some(match code {
        0x49 => '\u{F014}', // Kins
        0x4a => '\u{F00D}', // Khome
        0x4b => '\u{F00F}', // Kpgup
        0x4d => '\u{F018}', // Kend
        0x4e => '\u{F013}', // Kpgdown
        0x4f => '\u{F012}', // Kright
        0x50 => '\u{F011}', // Kleft
        0x51 => '\u{F800}', // Kdown
        0x52 => '\u{F00E}', // Kup
        _ => return None,
    })
}

/// Decodes a 3- or 4-byte USB HID boot mouse report into a `#m/mousein` line.
fn decode_mouse_report(report: &[u8]) -> Option<alloc::string::String> {
    if report.len() < 3 {
        return None;
    }
    let raw_b = report[0];
    // USB HID boot mouse bits: 0=left(1), 1=right(4), 2=middle(2).
    let mut b = 0u32;
    if raw_b & 1 != 0 {
        b |= 1;
    }
    if raw_b & 4 != 0 {
        b |= 2;
    }
    if raw_b & 2 != 0 {
        b |= 4;
    }
    let dx = i32::from(report[1].cast_signed());
    let dy = i32::from(report[2].cast_signed());
    if report.len() >= 4 {
        let wheel = report[3].cast_signed();
        if wheel > 0 {
            b |= 8;
        } else if wheel < 0 {
            b |= 16;
        }
    }
    Some(format!("m {dx} {dy} {b}"))
}

/// Where one field sits in an input report: bit offset from the start of the report (the report
/// ID's byte included), width in bits, and whether it is signed.
#[derive(Clone, Copy, Default)]
struct Field {
    off: u32,
    size: u32,
    signed: bool,
    present: bool,
}

/// A mouse's input report, as its report descriptor lays it out. `id` is 0 when the report has no
/// Report ID, else the first byte of every report of this kind.
#[derive(Default)]
struct MouseMap {
    id: u8,
    buttons: Field,
    x: Field,
    y: Field,
    wheel: Field,
}

/// A keyboard's input report, as its report descriptor lays it out: the modifier byte, and the
/// pressed keys either as an array of usage codes or as one bit per usage.
#[derive(Default)]
struct KbMap {
    id: u8,
    mods: Field,
    /// An array of `nkeys` one-byte usage codes starting at `keys`.
    keys: Field,
    nkeys: u32,
    /// `nbits` one-bit flags starting at `bitmap`, the first for usage `bit_base`.
    bitmap: Field,
    nbits: u32,
    bit_base: u32,
    /// The consumer-control (media key) report, if the device has one.
    cons: ConsMap,
}

/// A Consumer Control collection's input report: the report ID, one-bit flags each for a usage,
/// and arrays of 16-bit usage codes.
#[derive(Default)]
struct ConsMap {
    id: u8,
    bits: Vec<(u32, u16)>,
    /// `(offset, count)` of arrays of 16-bit usages.
    arrays: Vec<(u32, u32)>,
}

impl ConsMap {
    fn is_empty(&self) -> bool {
        self.bits.is_empty() && self.arrays.is_empty()
    }
}

/// The rune for a consumer-page usage, if it is a media key rio knows (`draw::KMUTE` and friends).
fn consumer_rune(usage: u16) -> Option<char> {
    Some(match usage {
        0xe2 => '\u{F0B0}', // Mute
        0xea => '\u{F0B1}', // Volume Decrement
        0xe9 => '\u{F0B2}', // Volume Increment
        0xcd => '\u{F0B3}', // Play/Pause
        0xb5 => '\u{F0B4}', // Scan Next Track
        0xb6 => '\u{F0B5}', // Scan Previous Track
        0xb7 => '\u{F0B6}', // Stop
        _ => return None,
    })
}

/// Reads the bits `size` wide at bit `off` of `report` (little-endian, LSB first); bits past the
/// end of the report read as 0.
fn extract(report: &[u8], off: u32, size: u32, signed: bool) -> i32 {
    let mut v: u32 = 0;
    for k in 0..size.min(32) {
        let bit = off + k;
        let byte = (bit / 8) as usize;
        if byte < report.len() && (report[byte] >> (bit % 8)) & 1 == 1 {
            v |= 1 << k;
        }
    }
    if signed && size > 0 && size < 32 && v & (1 << (size - 1)) != 0 {
        v |= !0u32 << size;
    }
    v.cast_signed()
}

/// The state a report descriptor's items build up while it is read.
// The four flags are independent: a mouse and a keyboard collection are tracked side by side.
#[derive(Default)]
#[allow(clippy::struct_excessive_bools)]
struct DescState {
    page: u32,
    logical_min: i32,
    size: u32,
    count: u32,
    id: u8,
    /// The usages named since the last main item, each as page << 16 | usage.
    usages: Vec<u32>,
    depth: u32,
    in_mouse: bool,
    found: bool,
    in_kbd: bool,
    kfound: bool,
    in_cons: bool,
    /// Usage Minimum since the last main item.
    umin: Option<u32>,
    kmap: KbMap,
    /// Bit position in the next input item, per report ID.
    pos: BTreeMap<u8, u32>,
    map: MouseMap,
}

impl DescState {
    /// An Input item with `flags` (bit 0 set: constant): records where the mouse's fields are.
    fn input(&mut self, flags: u32) {
        let start = *self.pos.entry(self.id).or_insert(if self.id == 0 { 0 } else { 8 });
        if self.in_mouse && flags & 1 == 0 {
            if self.page == 9 {
                self.map.id = self.id;
                self.map.buttons = Field {
                    off: start,
                    size: self.count * self.size,
                    signed: false,
                    present: true,
                };
            } else if self.page == 1 {
                for n in 0..self.count {
                    let usage = self
                        .usages
                        .get(n as usize)
                        .or(self.usages.last())
                        .map_or(0, |u| u & 0xffff);
                    let field = Field {
                        off: start + n * self.size,
                        size: self.size,
                        signed: self.logical_min < 0,
                        present: true,
                    };
                    match usage {
                        0x30 => {
                            self.map.id = self.id;
                            self.map.x = field;
                        }
                        0x31 => self.map.y = field,
                        0x38 => self.map.wheel = field,
                        _ => {}
                    }
                }
            }
        }
        if self.in_kbd && self.page == 7 && flags & 1 == 0 {
            let first = self.usages.first().map(|u| u & 0xffff).or(self.umin).unwrap_or(0);
            if flags & 2 == 0 && self.size == 8 {
                // An array of usage codes.
                self.kmap.id = self.id;
                self.kmap.keys = Field {
                    off: start,
                    size: 8,
                    signed: false,
                    present: true,
                };
                self.kmap.nkeys = self.count;
            } else if flags & 2 != 0 && self.size == 1 {
                self.kmap.id = self.id;
                let f = Field {
                    off: start,
                    size: self.count,
                    signed: false,
                    present: true,
                };
                if first == 0xe0 {
                    self.kmap.mods = Field { size: 8, ..f };
                } else if first >= 4 {
                    self.kmap.bitmap = f;
                    self.kmap.nbits = self.count;
                    self.kmap.bit_base = first;
                }
            }
        }
        if self.in_cons && flags & 1 == 0 && self.page == 12 {
            self.consumer_input(flags, start);
        }
        self.pos.insert(self.id, start + self.size * self.count);
    }

    /// A non-constant Input item of the Consumer Control collection.
    fn consumer_input(&mut self, flags: u32, start: u32) {
        let cons = &mut self.kmap.cons;
        if cons.is_empty() {
            cons.id = self.id;
        } else if cons.id != self.id {
            return;
        }
        if flags & 2 == 0 && self.size == 16 {
            cons.arrays.push((start, self.count));
        } else if flags & 2 != 0 && self.size == 1 {
            for n in 0..self.count {
                let usage = self
                    .usages
                    .get(n as usize)
                    .map(|u| u & 0xffff)
                    .or(self.umin.map(|m| m + n));
                if let Some(u) = usage.and_then(|u| u16::try_from(u).ok()) {
                    cons.bits.push((start + n, u));
                }
            }
        }
    }

    /// A main item other than Input: collections open and close; the usages are used up.
    fn main_item(&mut self, tag: u8) {
        match tag {
            0xa => {
                if self.depth == 0 {
                    self.in_mouse = !self.found && self.page == 1 && self.usages.last() == Some(&((1 << 16) | 2));
                    self.in_kbd = !self.kfound && self.page == 1 && self.usages.last() == Some(&((1 << 16) | 6));
                    self.in_cons = self.page == 12 && self.usages.last() == Some(&((12 << 16) | 1));
                }
                self.depth += 1;
            }
            0xc => {
                self.depth = self.depth.saturating_sub(1);
                if self.depth == 0 && self.in_mouse {
                    self.in_mouse = false;
                    self.found = self.map.x.present && self.map.y.present;
                }
                if self.depth == 0 {
                    self.in_cons = false;
                }
                if self.depth == 0 && self.in_kbd {
                    self.in_kbd = false;
                    self.kfound = self.kmap.keys.present || self.kmap.bitmap.present;
                }
            }
            _ => {}
        }
    }
}

/// Finds the first Generic Desktop Mouse application collection in a HID report descriptor and
/// where its buttons, X, Y and wheel are in the input report. None if it has no mouse with X and Y.
fn parse_mouse(desc: &[u8]) -> Option<MouseMap> {
    let st = parse_desc(desc);
    st.found.then_some(st.map)
}

/// The first Generic Desktop Keyboard application collection's input layout. None if it has no
/// key array or key bitmap.
fn parse_keyboard(desc: &[u8]) -> Option<KbMap> {
    let st = parse_desc(desc);
    (st.kfound || !st.kmap.cons.is_empty()).then_some(st.kmap)
}

fn parse_desc(desc: &[u8]) -> DescState {
    let mut st = DescState::default();
    let mut at = 0usize;
    while at < desc.len() {
        let prefix = desc[at];
        if prefix == 0xfe {
            // A long item: length byte, tag byte, then the data.
            let Some(&l) = desc.get(at + 1) else { break };
            at += 3 + usize::from(l);
            continue;
        }
        let len = match prefix & 3 {
            0 => 0,
            1 => 1,
            2 => 2,
            _ => 4,
        };
        if at + 1 + len > desc.len() {
            break;
        }
        let mut raw = [0u8; 4];
        raw[..len].copy_from_slice(&desc[at + 1..at + 1 + len]);
        let value = u32::from_le_bytes(raw);
        let signed = match len {
            1 => i32::from(raw[0].cast_signed()),
            2 => i32::from(i16::from_le_bytes([raw[0], raw[1]])),
            4 => i32::from_le_bytes(raw),
            _ => 0,
        };
        at += 1 + len;
        let tag = prefix >> 4;
        match (prefix >> 2) & 3 {
            1 => match tag {
                0 => st.page = value,
                1 => st.logical_min = signed,
                7 => st.size = value,
                8 => st.id = raw[0],
                9 => st.count = value,
                _ => {}
            },
            2 if tag == 0 => st.usages.push((st.page << 16) | (value & 0xffff)),
            2 if tag == 1 => st.umin = Some(value & 0xffff),
            0 => {
                if tag == 0x8 {
                    st.input(value);
                } else {
                    st.main_item(tag);
                }
                st.usages.clear();
                st.umin = None;
            }
            _ => {}
        }
    }
    st
}

/// A report from a mouse with a report descriptor, as a `#m/mousein` line; None for a report of
/// another ID (a mouse's consumer-control or vendor reports share its endpoint).
fn decode_mouse_map(m: &MouseMap, r: &[u8]) -> Option<String> {
    if m.id != 0 && r.first() != Some(&m.id) {
        return None;
    }
    let raw = if m.buttons.present {
        extract(r, m.buttons.off, m.buttons.size, false)
    } else {
        0
    };
    let mut b = 0u32;
    if raw & 1 != 0 {
        b |= 1;
    }
    if raw & 4 != 0 {
        b |= 2;
    }
    if raw & 2 != 0 {
        b |= 4;
    }
    let dx = extract(r, m.x.off, m.x.size, m.x.signed);
    let dy = extract(r, m.y.off, m.y.size, m.y.signed);
    if m.wheel.present {
        let w = extract(r, m.wheel.off, m.wheel.size, m.wheel.signed);
        if w > 0 {
            b |= 8;
        } else if w < 0 {
            b |= 16;
        }
    }
    Some(format!("m {dx} {dy} {b}"))
}

/// `hex` ("05010902…") as bytes; a bad digit ends it.
fn unhex(hex: &[u8]) -> Vec<u8> {
    let nib = |c: u8| match c {
        b'0'..=b'9' => Some(c - b'0'),
        b'a'..=b'f' => Some(c - b'a' + 10),
        b'A'..=b'F' => Some(c - b'A' + 10),
        _ => None,
    };
    hex.as_chunks::<2>()
        .0
        .iter()
        .map_while(|pair| Some(nib(pair[0])? << 4 | nib(pair[1])?))
        .collect()
}

/// Decodes newly pressed keys from an 8-byte USB HID boot keyboard report
/// compared to the previous report's 6-key array.
fn decode_report(prev: [u8; 6], report: [u8; 8]) -> Vec<u8> {
    decode_keys(&prev, report[0], &report[2..8])
}

/// The characters for the keys in `codes` that were not in `prev`, with modifier byte `mods`.
fn decode_keys(prev: &[u8], mods: u8, codes: &[u8]) -> Vec<u8> {
    let mut out = Vec::new();
    for &code in codes {
        if code < 4 || prev.contains(&code) || is_alt_tab(mods, code) {
            continue;
        }
        if let Some(ch) = decode_hid_key(mods, code) {
            out.push(ch);
        }
    }
    out
}

fn self_test() -> Result<(), &'static str> {
    let mut prev = [0u8; 6];
    let r1 = [0x02, 0x00, 0x0b, 0x00, 0x00, 0x00, 0x00, 0x00]; // Shift + H
    if decode_report(prev, r1) != b"H" {
        return Err("hid Shift+H failed");
    }
    prev.copy_from_slice(&r1[2..8]);
    // Held key must not repeat spuriously.
    if !decode_report(prev, r1).is_empty() {
        return Err("hid repeat suppression failed");
    }
    let r2 = [0x00, 0x00, 0x0c, 0x28, 0x00, 0x00, 0x00, 0x00]; // i + Enter
    if decode_report(prev, r2) != b"i\r" {
        return Err("hid i+Enter failed");
    }
    if decode_report([0; 6], [0x04, 0, 0x2b, 0, 0, 0, 0, 0]) != b"" || !is_alt_tab(0x40, 0x2b) {
        return Err("hid Alt+Tab failed");
    }
    if decode_report([0; 6], [0, 0, 0x2b, 0, 0, 0, 0, 0]) != b"\t" {
        return Err("hid Tab failed");
    }
    if decode_hid_special(0x52) != Some('\u{F00E}') {
        return Err("hid Kup failed");
    }
    if decode_mouse_report(&[0x03, 0x05, 0xfb]).as_deref() != Some("m 5 -5 5") {
        return Err("hid mouse decode failed");
    }
    // A Corsair mouse's second interface: Report ID 1, 32 buttons, 16-bit X and Y, 8-bit wheel.
    let corsair = unhex(
        b"05010902a10185010901a1000509190129201500250195207501810205010930\
          093116018026ff7f75109502810609381581257f750895018106c0c0050c0901\
          a1018502150025017501950409e209cd09b509b6816275019504810175089506\
          8101c006c1ff0902a1018503150026ff000902953f75088102c006c2ff0903a1\
          01850e150026ff00953f750809038102c0",
    );
    if corsair.len() != 145 {
        return Err("hid unhex failed");
    }
    let Some(m) = parse_mouse(&corsair) else {
        return Err("hid mouse descriptor not found");
    };
    if m.id != 1 || (m.buttons.off, m.buttons.size) != (8, 32) || (m.x.off, m.x.size) != (40, 16) {
        return Err("hid mouse descriptor layout wrong");
    }
    if (m.y.off, m.wheel.off, m.wheel.size) != (56, 72, 8) {
        return Err("hid mouse descriptor layout wrong (y, wheel)");
    }
    // Left button, +5, -5, wheel up; and a report of another ID.
    let rep = [0x01, 0x01, 0, 0, 0, 0x05, 0x00, 0xfb, 0xff, 0x01];
    if decode_mouse_map(&m, &rep).as_deref() != Some("m 5 -5 9") {
        return Err("hid corsair report decode failed");
    }
    if decode_mouse_map(&m, &[0x03, 0, 0]).is_some() {
        return Err("hid foreign report id not skipped");
    }
    // The same mouse's boot interface: no Report ID, 5 buttons, 8-bit X, Y and wheel.
    let boot = unhex(
        b"05010902a1010901a10005091901290515002501950575018102950175038101\
          05010930093109381581257f750895038106950375088101c0c0",
    );
    let Some(m) = parse_mouse(&boot) else {
        return Err("hid boot mouse descriptor not found");
    };
    if m.id != 0 || (m.buttons.off, m.buttons.size) != (0, 5) || (m.x.off, m.y.off, m.wheel.off) != (8, 16, 24) {
        return Err("hid boot mouse descriptor layout wrong");
    }
    if decode_mouse_map(&m, &[0x01, 0x05, 0xfb, 0x00, 0, 0, 0]).as_deref() != Some("m 5 -5 1") {
        return Err("hid boot report decode failed");
    }
    keyboard_self_test()
}

/// The descriptor-driven keyboard: the standard boot keyboard descriptor, and an NKRO one (a
/// Report ID, modifiers, then one bit per usage).
fn keyboard_self_test() -> Result<(), &'static str> {
    let boot = unhex(
        b"05010906a101050719e029e715002501750195088102950175088101950575010508\
          19012905910295017503910195067508150025650507190029658100c0",
    );
    let Some(k) = parse_keyboard(&boot) else {
        return Err("hid keyboard descriptor not found");
    };
    if k.mods.off != 0 || (k.keys.off, k.nkeys) != (16, 6) || k.bitmap.present {
        return Err("hid keyboard descriptor layout wrong");
    }
    // Shift + H.
    if map_keys(&k, &[0x02, 0, 0x0b, 0, 0, 0, 0, 0]) != Some((0x02, alloc::vec![0x0b])) {
        return Err("hid keyboard report decode failed");
    }
    let nkro = unhex(b"05010906a1018502050719e029e7150025017501950881021904296f956c75018102c0");
    let Some(n) = parse_keyboard(&nkro) else {
        return Err("hid nkro descriptor not found");
    };
    if n.id != 2 || n.bitmap.off != 16 || n.nbits != 108 || n.bit_base != 4 {
        return Err("hid nkro descriptor layout wrong");
    }
    // Usage 0x0b is bit 7 of the map: byte 2, bit 7. Usage 0x04 is bit 0 of byte 2.
    let mut rep = [0u8; 16];
    rep[0] = 2;
    rep[2] = 0x81;
    if map_keys(&n, &rep) != Some((0, alloc::vec![0x04, 0x0b])) {
        return Err("hid nkro report decode failed");
    }
    rep[0] = 3;
    if map_keys(&n, &rep).is_some() {
        return Err("hid nkro foreign report id not skipped");
    }
    // A keyboard (ID 1) with a Consumer Control report of 1-bit flags (ID 2: Volume Up, Volume
    // Down, Mute, Play/Pause) and one of 16-bit usage codes (ID 3).
    let media = unhex(
        b"05010906a1018501050719e029e71500250175019508810295067508150025650507190029658100c0\
          050c0901a1018502150025017501950409e909ea09e209cd810295048101c0\
          050c0901a1018503150026ff037510950219002aff038100c0",
    );
    let Some(m) = parse_keyboard(&media) else {
        return Err("hid consumer descriptor not found");
    };
    if map_consumer(&m, &[2, 0b0101]) != Some(alloc::vec!['\u{F0B0}', '\u{F0B2}']) {
        return Err("hid consumer flags decode failed");
    }
    if map_consumer(&m, &[2, 0]) != Some(Vec::new()) {
        return Err("hid consumer release failed");
    }
    // The array report has its own ID; a flags report is not read as an array.
    if map_consumer(&m, &[3, 0xcd, 0x00, 0, 0]).is_some() {
        return Err("hid consumer second report id not skipped");
    }
    // Consumer Control as an array of 16-bit usages alone: Volume Up, then Play/Pause.
    let arr = unhex(b"050c0901a1018503150026ff037510950219002aff038100c0");
    let Some(a) = parse_keyboard(&arr) else {
        return Err("hid consumer array descriptor not found");
    };
    if map_consumer(&a, &[3, 0xe9, 0x00, 0xcd, 0x00]) != Some(alloc::vec!['\u{F0B2}', '\u{F0B3}']) {
        return Err("hid consumer array decode failed");
    }
    Ok(())
}

/// Adds a line to the kernel's kept console output (`cat /dev/kmesg`), where a
/// driver with no terminal of its own can say what it sees.
fn klog(msg: &str) {
    let Ok(path) = r::cstr(b"#c/kmesg") else {
        return;
    };
    let Ok(fd) = r::open(
        &path,
        OpenMode {
            access: Access::Write,
            flags: OpenFlags::empty(),
        },
    ) else {
        return;
    };
    let line = format!("usb/kb: {msg}\n");
    let _ = r::write(fd, line.as_bytes());
    let _ = r::close(fd);
}

/// `bytes` as hex, for the log.
fn hex(bytes: &[u8]) -> alloc::string::String {
    use core::fmt::Write as _;
    let mut s = alloc::string::String::new();
    for b in bytes {
        let _ = write!(s, "{b:02x} ");
    }
    s
}

fn run_mouse(ep_fd: r::Fd, map: Option<&MouseMap>) -> Result<(), &'static str> {
    let c_min = r::cstr(b"#m/mousein").map_err(|_| "bad mousein path")?;
    let min_fd = r::open(
        &c_min,
        OpenMode {
            access: Access::Write,
            flags: OpenFlags::empty(),
        },
    )
    .map_err(|_| "cannot open #m/mousein")?;
    let mut buf = [0u8; 64];
    let mut last_buttons = 0u8;
    let mut reports = 0u32;
    match map {
        Some(m) => klog(&format!(
            "mouse: report id {}, buttons {}+{}, x {}+{}, y {}+{}, wheel {}+{}",
            m.id, m.buttons.off, m.buttons.size, m.x.off, m.x.size, m.y.off, m.y.size, m.wheel.off, m.wheel.size
        )),
        None => klog("mouse: boot protocol layout"),
    }
    klog("mouse: reading reports");
    loop {
        match r::read(ep_fd, &mut buf) {
            Ok(n) if n >= 3 => {
                last_buttons = buf[0];
                reports += 1;
                // The first few raw reports show what a real mouse sends.
                if reports <= 3 {
                    klog(&format!("mouse: report {reports}: {}", hex(&buf[..n])));
                }
                let msg = match map {
                    Some(m) => decode_mouse_map(m, &buf[..n]),
                    None => decode_mouse_report(&buf[..n]),
                };
                if let Some(msg) = msg {
                    let _ = r::write(min_fd, msg.as_bytes());
                } else if reports <= 3 {
                    klog("mouse: report not decoded");
                }
            }
            Ok(_) => {
                let _ = r::sleep(10);
            }
            Err(e) => {
                klog(&format!("mouse: read ended after {reports} report(s): {e}"));
                if last_buttons != 0 {
                    let _ = r::write(min_fd, b"m 0 0 0");
                }
                let _ = r::close(min_fd);
                let _ = r::close(ep_fd);
                return Ok(());
            }
        }
    }
}

fn run(args: r::Args) -> Result<(), &'static str> {
    let mut ep_dir = None;
    let mut mouse_mode = false;
    let mut media_only = false;
    let mut report_desc: Option<Vec<u8>> = None;
    let mut it = args.iter().skip(1);
    while let Some(arg) = it.next() {
        if arg == b"-t" {
            return self_test();
        }
        if arg == b"-m" {
            mouse_mode = true;
            continue;
        }
        if arg == b"-k" {
            // A keyboard laid out by `-d`'s report descriptor; the default already is a keyboard.
            continue;
        }
        if arg == b"-c" {
            // Only the media keys of `-d`'s descriptor: another interface already types the keys.
            media_only = true;
            continue;
        }
        if arg == b"-d" {
            // The device's report descriptor, in hex, as `usb/usbd` read it.
            report_desc = it.next().map(unhex);
            continue;
        }
        ep_dir = core::str::from_utf8(arg).ok();
    }
    let Some(dir) = ep_dir else {
        r::eprintln!("usage: usb/kb [-t] [-m|-k|-c [-d <report descriptor hex>]] <ep_dir>");
        return Err("usage");
    };

    let data_path = format!("{dir}/data");
    let c_data = r::cstr(data_path.as_bytes()).map_err(|_| "bad ep path")?;
    let ep_fd = r::open(
        &c_data,
        OpenMode {
            access: Access::Read,
            flags: OpenFlags::empty(),
        },
    )
    .map_err(|_| {
        klog(&format!("cannot open {data_path}"));
        "cannot open usb ep data"
    })?;
    klog(&format!("{} on {dir}", if mouse_mode { "mouse" } else { "keyboard" }));

    if mouse_mode {
        let map = report_desc.as_deref().and_then(parse_mouse);
        return run_mouse(ep_fd, map.as_ref());
    }

    let c_kbdin = r::cstr(b"#c/kbdin").map_err(|_| "bad kbdin path")?;
    let kbdin_fd = r::open(
        &c_kbdin,
        OpenMode {
            access: Access::Write,
            flags: OpenFlags::empty(),
        },
    )
    .map_err(|_| "cannot open #c/kbdin")?;

    if let Some(map) = report_desc.as_deref().and_then(parse_keyboard) {
        return run_keyboard_map(ep_fd, kbdin_fd, &map, media_only);
    }

    let mut prev = [0u8; 6];
    let mut buf = [0u8; 8];
    loop {
        match r::read(ep_fd, &mut buf) {
            Ok(n) if n >= 8 => {
                deliver(kbdin_fd, buf[0], &buf[2..8], &prev);
                prev.copy_from_slice(&buf[2..8]);
            }
            Ok(_) => {
                let _ = r::sleep(10);
            }
            Err(_) => {
                let _ = r::close(kbdin_fd);
                let _ = r::close(ep_fd);
                return Ok(());
            }
        }
    }
}

/// Writes to `#c/kbdin` what pressing `codes` (modifiers `mods`) adds to `prev`.
fn deliver(kbdin_fd: r::Fd, mods: u8, codes: &[u8], prev: &[u8]) {
    for b in decode_keys(prev, mods, codes) {
        let ch = if b == b'\r' { b'\n' } else { b };
        let _ = r::write(kbdin_fd, &[b'c', ch, 0]);
    }
    for &code in codes {
        if code >= 4
            && !prev.contains(&code)
            && let Some(sp) = if is_alt_tab(mods, code) {
                Some('\u{F0A7}') // KALTTAB
            } else {
                decode_hid_special(code)
            }
        {
            let mut msg = [0u8; 8];
            msg[0] = b'c';
            let len = 1 + sp.encode_utf8(&mut msg[1..5]).len();
            msg[len] = 0;
            let _ = r::write(kbdin_fd, &msg[..=len]);
        }
    }
}

/// The pressed key usages in `report`, as the descriptor's `map` lays them out; None for a
/// report of another ID.
fn map_keys(map: &KbMap, report: &[u8]) -> Option<(u8, Vec<u8>)> {
    if map.id != 0 && report.first() != Some(&map.id) {
        return None;
    }
    let mods = if map.mods.present {
        u8::try_from(extract(report, map.mods.off, 8, false)).unwrap_or(0)
    } else {
        0
    };
    let mut codes = Vec::new();
    if map.keys.present {
        for i in 0..map.nkeys {
            let c = extract(report, map.keys.off + i * 8, 8, false);
            // 0 is no key; 1-3 are the rollover-error codes.
            if let Ok(c) = u8::try_from(c)
                && c >= 4
            {
                codes.push(c);
            }
        }
    }
    if map.bitmap.present {
        for i in 0..map.nbits {
            if extract(report, map.bitmap.off + i, 1, false) == 1
                && let Ok(c) = u8::try_from(map.bit_base + i)
                && c >= 4
            {
                codes.push(c);
            }
        }
    }
    Some((mods, codes))
}

/// The media keys held down in `report`, if it is the consumer-control report of `map`.
fn map_consumer(map: &KbMap, report: &[u8]) -> Option<Vec<char>> {
    let c = &map.cons;
    if c.is_empty() || (c.id != 0 && report.first() != Some(&c.id)) {
        return None;
    }
    let mut down = Vec::new();
    for &(off, usage) in &c.bits {
        if extract(report, off, 1, false) == 1
            && let Some(ch) = consumer_rune(usage)
        {
            down.push(ch);
        }
    }
    for &(off, count) in &c.arrays {
        for i in 0..count {
            if let Ok(u) = u16::try_from(extract(report, off + i * 16, 16, false))
                && let Some(ch) = consumer_rune(u)
            {
                down.push(ch);
            }
        }
    }
    down.sort_unstable();
    down.dedup();
    Some(down)
}

/// Writes each key of `down` that was not in `prev` to `#c/kbdin`.
fn deliver_media(kbdin_fd: r::Fd, down: &[char], prev: &[char]) {
    for &ch in down.iter().filter(|c| !prev.contains(c)) {
        let mut msg = [0u8; 8];
        msg[0] = b'c';
        let len = 1 + ch.encode_utf8(&mut msg[1..5]).len();
        msg[len] = 0;
        let _ = r::write(kbdin_fd, &msg[..=len]);
    }
}

/// A keyboard whose reports are laid out by its report descriptor (not the 8-byte boot form).
fn run_keyboard_map(ep_fd: r::Fd, kbdin_fd: r::Fd, map: &KbMap, media_only: bool) -> Result<(), &'static str> {
    let mut prev: Vec<u8> = Vec::new();
    let mut prev_media: Vec<char> = Vec::new();
    let mut buf = [0u8; 64];
    loop {
        match r::read(ep_fd, &mut buf) {
            Ok(n) if n > 0 => {
                if let Some(down) = map_consumer(map, &buf[..n]) {
                    deliver_media(kbdin_fd, &down, &prev_media);
                    prev_media = down;
                }
                if !media_only
                    && (map.keys.present || map.bitmap.present || map.mods.present)
                    && let Some((mods, codes)) = map_keys(map, &buf[..n])
                {
                    deliver(kbdin_fd, mods, &codes, &prev);
                    prev = codes;
                }
            }
            Ok(_) => {
                let _ = r::sleep(10);
            }
            Err(_) => {
                let _ = r::close(kbdin_fd);
                let _ = r::close(ep_fd);
                return Ok(());
            }
        }
    }
}

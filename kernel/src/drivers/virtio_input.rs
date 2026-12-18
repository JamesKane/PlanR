//! Virtio 1.x input device driver (`#![forbid(unsafe_code)]`) supporting
//! keyboards (`virtio-keyboard-pci`), relative mice (`virtio-mouse-pci`),
//! and absolute tablets (`virtio-tablet-pci`).
//!
//! Feeds keyboard rune events into `#c/kbd` (`devcons::inject_kbd_event`) and
//! pointer events into `#m` (`devmouse::inject_rel` / `devmouse::inject_abs`).

#![forbid(unsafe_code)]

use alloc::boxed::Box;
use alloc::string::String;
use alloc::sync::Arc;
use alloc::vec::Vec;

use devtree::{DriverSpec, MatchEntry, Naming, PciMatch, Rank};
use regs::MmioSpace as _;

use crate::drivers::virtio_pci::{VirtioPci, Virtqueue};
use crate::port::devmgr::{self, AttachCx, DriverBinding, StopCx};
use crate::port::dma::DmaBuf;
use crate::port::error::Result;
use crate::port::lock::SpinLock;
use crate::port::proc::{self, Rendez, Spawn};
use crate::port::{clock, devcons, devmouse, display, pci};

// VirtIO input config selectors (VirtIO 1.2 §5.8.4).
const VIRTIO_INPUT_CFG_EV_BITS: u8 = 0x11;
const VIRTIO_INPUT_CFG_ABS_INFO: u8 = 0x12;

// Linux evdev event types.
const EV_SYN: u16 = 0x00;
const EV_KEY: u16 = 0x01;
const EV_REL: u16 = 0x02;
const EV_ABS: u16 = 0x03;

const REL_X: u16 = 0x00;
const REL_Y: u16 = 0x01;
const REL_WHEEL: u16 = 0x08;
const ABS_X: u16 = 0x00;
const ABS_Y: u16 = 0x01;

const BTN_LEFT: u16 = 0x110;
const BTN_RIGHT: u16 = 0x111;
const BTN_MIDDLE: u16 = 0x112;

// Plan 9 special key PUA runes (9front `keyboard.h`).
const KHOME: char = '\u{F00D}';
const KUP: char = '\u{F00E}';
const KPGUP: char = '\u{F00F}';
const KLEFT: char = '\u{F011}';
const KRIGHT: char = '\u{F012}';
const KPGDOWN: char = '\u{F013}';
const KINS: char = '\u{F014}';
const KEND: char = '\u{F018}';
const KDOWN: char = '\u{F800}';

const EV_SLOTS: usize = 32;
const EV_BYTES: usize = 8;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum InputKind {
    Keyboard,
    Mouse,
    Tablet {
        min_x: i32,
        max_x: i32,
        min_y: i32,
        max_y: i32,
    },
}

#[allow(clippy::struct_excessive_bools)]
struct Inner {
    pci: VirtioPci,
    event_vq: Virtqueue,
    ev_buf: DmaBuf,
    kind: InputKind,
    // Keyboard modifier state
    shift: bool,
    ctrl: bool,
    alt: bool,
    // Pointer accumulator committed on EV_SYN
    rel_dx: i32,
    rel_dy: i32,
    abs_x: i32,
    abs_y: i32,
    abs_dirty: bool,
    rel_dirty: bool,
    buttons: u32,
    wheel_bits: u32,
}

struct VirtioInputDev {
    unit: String,
    inner: SpinLock<Option<Inner>>,
}

static INPUT_DEVS: SpinLock<Vec<Arc<VirtioInputDev>>> = SpinLock::new(Vec::new());
static INPUT_WAIT: Rendez = Rendez::new();

impl VirtioInputDev {
    fn poll_events(&self) -> bool {
        let mut drained = false;
        let mut guard = self.inner.lock();
        let Some(inner) = guard.as_mut() else {
            return false;
        };
        while let Some((desc_idx, written)) = inner.event_vq.poll_used() {
            drained = true;
            inner.pci.ack_isr();
            inner.ev_buf.sync_for_cpu();
            let slot = usize::from(desc_idx);
            if slot < EV_SLOTS && written as usize >= EV_BYTES {
                let off = slot * EV_BYTES;
                let s = inner.ev_buf.as_slice();
                let ty = u16::from_le_bytes([s[off], s[off + 1]]);
                let code = u16::from_le_bytes([s[off + 2], s[off + 3]]);
                let val = u32::from_le_bytes([s[off + 4], s[off + 5], s[off + 6], s[off + 7]]).cast_signed();
                handle_event(inner, ty, code, val);
            }
            if slot < EV_SLOTS {
                let phys = inner.ev_buf.phys() + (slot * EV_BYTES) as u64;
                #[allow(clippy::cast_possible_truncation)]
                let _ = inner
                    .event_vq
                    .push_rx_buf(inner.pci.notify_mmio(), desc_idx, phys, EV_BYTES as u32);
            }
        }
        drained
    }
}

fn handle_event(st: &mut Inner, ty: u16, code: u16, val: i32) {
    match ty {
        EV_KEY => match code {
            BTN_LEFT => update_btn(st, 1, val != 0),
            BTN_MIDDLE => update_btn(st, 2, val != 0),
            BTN_RIGHT => update_btn(st, 4, val != 0),
            42 | 54 => st.shift = val != 0,
            29 | 97 => st.ctrl = val != 0,
            56 | 100 => st.alt = val != 0,
            _ if val != 0 => {
                if let Some(ch) = evdev_to_char(code, st.shift, st.ctrl) {
                    let mut msg = [0u8; 8];
                    msg[0] = b'c';
                    let enc = ch.encode_utf8(&mut msg[1..5]);
                    let len = 1 + enc.len();
                    msg[len] = 0;
                    devcons::inject_kbd_event(&msg[..=len]);
                }
            }
            _ => {}
        },
        EV_REL => match code {
            REL_X => {
                st.rel_dx += val;
                st.rel_dirty = true;
            }
            REL_Y => {
                st.rel_dy += val;
                st.rel_dirty = true;
            }
            REL_WHEEL => {
                if val > 0 {
                    st.wheel_bits |= 8;
                } else if val < 0 {
                    st.wheel_bits |= 16;
                }
                st.rel_dirty = true;
            }
            _ => {}
        },
        EV_ABS => match code {
            ABS_X => {
                st.abs_x = val;
                st.abs_dirty = true;
            }
            ABS_Y => {
                st.abs_y = val;
                st.abs_dirty = true;
            }
            _ => {}
        },
        EV_SYN => {
            if st.abs_dirty
                && let InputKind::Tablet {
                    min_x,
                    max_x,
                    min_y,
                    max_y,
                } = st.kind
            {
                let (w, h) =
                    display::active_mode().map_or((1024i64, 768i64), |m| (i64::from(m.width), i64::from(m.height)));
                let rx = i64::from(max_x - min_x).max(1);
                let ry = i64::from(max_y - min_y).max(1);
                #[allow(clippy::cast_possible_truncation)]
                let sx = ((i64::from(st.abs_x - min_x) * w) / rx) as i32;
                #[allow(clippy::cast_possible_truncation)]
                let sy = ((i64::from(st.abs_y - min_y) * h) / ry) as i32;
                devmouse::inject_abs(sx, sy, st.buttons | st.wheel_bits);
                st.abs_dirty = false;
                st.wheel_bits = 0;
            } else if st.rel_dirty {
                devmouse::inject_rel(st.rel_dx, st.rel_dy, st.buttons | st.wheel_bits);
                st.rel_dx = 0;
                st.rel_dy = 0;
                st.rel_dirty = false;
                st.wheel_bits = 0;
            }
        }
        _ => {}
    }
}

fn update_btn(st: &mut Inner, bit: u32, down: bool) {
    if down {
        st.buttons |= bit;
    } else {
        st.buttons &= !bit;
    }
    match st.kind {
        InputKind::Tablet { .. } => st.abs_dirty = true,
        _ => st.rel_dirty = true,
    }
}

/// Translates Linux evdev scancode + modifiers into a Plan 9 rune.
#[allow(clippy::too_many_lines)]
fn evdev_to_char(code: u16, shift: bool, ctrl: bool) -> Option<char> {
    let ch = match code {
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
        16 => letter('q', shift, ctrl),
        17 => letter('w', shift, ctrl),
        18 => letter('e', shift, ctrl),
        19 => letter('r', shift, ctrl),
        20 => letter('t', shift, ctrl),
        21 => letter('y', shift, ctrl),
        22 => letter('u', shift, ctrl),
        23 => letter('i', shift, ctrl),
        24 => letter('o', shift, ctrl),
        25 => letter('p', shift, ctrl),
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
        30 => letter('a', shift, ctrl),
        31 => letter('s', shift, ctrl),
        32 => letter('d', shift, ctrl),
        33 => letter('f', shift, ctrl),
        34 => letter('g', shift, ctrl),
        35 => letter('h', shift, ctrl),
        36 => letter('j', shift, ctrl),
        37 => letter('k', shift, ctrl),
        38 => letter('l', shift, ctrl),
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
        44 => letter('z', shift, ctrl),
        45 => letter('x', shift, ctrl),
        46 => letter('c', shift, ctrl),
        47 => letter('v', shift, ctrl),
        48 => letter('b', shift, ctrl),
        49 => letter('n', shift, ctrl),
        50 => letter('m', shift, ctrl),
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
        59..=68 => char::from_u32(0xF001 + u32::from(code - 59))?,
        87 => '\u{F00B}',
        88 => '\u{F00C}',
        102 => KHOME,
        103 => KUP,
        104 => KPGUP,
        105 => KLEFT,
        106 => KRIGHT,
        107 => KEND,
        108 => KDOWN,
        109 => KPGDOWN,
        110 => KINS,
        111 => '\x7f',
        _ => return None,
    };
    Some(ch)
}

fn letter(base: char, shift: bool, ctrl: bool) -> char {
    if ctrl {
        char::from((base as u8) - b'a' + 1)
    } else if shift {
        base.to_ascii_uppercase()
    } else {
        base
    }
}

fn query_config(vpci: &VirtioPci, select: u8, subsel: u8) -> u8 {
    let Some(cfg) = vpci.device_cfg() else {
        return 0;
    };
    let _ = cfg.write8(0, select);
    let _ = cfg.write8(1, subsel);
    cfg.read8(2).unwrap_or(0)
}

fn read_abs_bounds(vpci: &VirtioPci, axis: u8) -> (i32, i32) {
    let sz = query_config(vpci, VIRTIO_INPUT_CFG_ABS_INFO, axis);
    if sz < 8 {
        return (0, 32767);
    }
    let Some(cfg) = vpci.device_cfg() else {
        return (0, 32767);
    };
    let min = cfg.read32(8).unwrap_or(0).cast_signed();
    let max = cfg.read32(12).unwrap_or(32767).cast_signed();
    (min, if max > min { max } else { 32767 })
}

struct VirtioInputBinding {
    unit: String,
    dev: Arc<VirtioInputDev>,
}

impl DriverBinding for VirtioInputBinding {
    fn stop(&mut self, _cx: &mut StopCx) {
        INPUT_DEVS.lock().retain(|d| d.unit != self.unit);
        if let Some(inner) = self.dev.inner.lock().take() {
            inner.pci.reset();
        }
    }
}

fn attach(cx: &AttachCx) -> Result<Box<dyn DriverBinding>> {
    let pdev = pci::device(cx.id)?;
    let vpci = VirtioPci::init(cx.id, &pdev, 0)?;
    let mut event_vq = vpci.setup_queue(cx.id, 0)?;
    let ev_buf = DmaBuf::alloc(Some(cx.id), 4096)?;

    let has_abs = query_config(&vpci, VIRTIO_INPUT_CFG_EV_BITS, 3) > 0;
    let has_rel = query_config(&vpci, VIRTIO_INPUT_CFG_EV_BITS, 2) > 0;
    let kind = if has_abs {
        let (min_x, max_x) = read_abs_bounds(&vpci, 0);
        let (min_y, max_y) = read_abs_bounds(&vpci, 1);
        InputKind::Tablet {
            min_x,
            max_x,
            min_y,
            max_y,
        }
    } else if has_rel {
        InputKind::Mouse
    } else {
        InputKind::Keyboard
    };

    vpci.set_driver_ok()?;
    for slot in 0..EV_SLOTS {
        let phys = ev_buf.phys() + (slot * EV_BYTES) as u64;
        #[allow(clippy::cast_possible_truncation)]
        event_vq.push_rx_buf(vpci.notify_mmio(), slot as u16, phys, EV_BYTES as u32)?;
    }

    let dev = Arc::new(VirtioInputDev {
        unit: cx.unit_name.clone(),
        inner: SpinLock::new(Some(Inner {
            pci: vpci,
            event_vq,
            ev_buf,
            kind,
            shift: false,
            ctrl: false,
            alt: false,
            rel_dx: 0,
            rel_dy: 0,
            abs_x: 0,
            abs_y: 0,
            abs_dirty: false,
            rel_dirty: false,
            buttons: 0,
            wheel_bits: 0,
        })),
    });
    INPUT_DEVS.lock().push(Arc::clone(&dev));
    crate::println!("input: {}: virtio-input ({kind:?})", cx.unit_name);
    Ok(Box::new(VirtioInputBinding {
        unit: cx.unit_name.clone(),
        dev,
    }))
}

/// Starts the background kernel process that drains `virtio-input` event queues.
pub(crate) fn start_kproc() {
    let _ = proc::spawn(Spawn::kproc("inputkproc"), input_loop);
}

fn input_loop() {
    let Some(s) = proc::sleepable() else {
        return;
    };
    loop {
        let devs: Vec<Arc<VirtioInputDev>> = INPUT_DEVS.lock().clone();
        let mut any = false;
        for d in &devs {
            if d.poll_events() {
                any = true;
            }
        }
        if !any {
            let wake_at = clock::now_ns().saturating_add(8_000_000);
            let _ = INPUT_WAIT.tsleep(&s, || false, wake_at, false);
        }
    }
}

const MATCHES: &[MatchEntry] = &[MatchEntry::Pci(PciMatch::device(0x1af4, 0x1052).with_rank(Rank::Exact))];

const SPEC: DriverSpec = DriverSpec {
    name: "virtio-input",
    naming: Naming::Indexed("input"),
    matches: MATCHES,
    user_tier: false,
};

pub(crate) fn register() {
    devmgr::register_driver(SPEC, attach);
}

pub(crate) mod ktests {
    use super::INPUT_DEVS;
    use crate::port::ktest::{Fail, TestResult};
    use crate::port::{devmgr, pci};

    pub(crate) fn virtio_input_enumerated_and_rebind() -> TestResult {
        let Some(dev_id) = pci::all_devices()
            .into_iter()
            .find(|d| d.vendor == 0x1af4 && d.device == 0x1052)
            .map(|d| d.id)
        else {
            return Err(Fail::Skipped("no virtio-input PCI device"));
        };
        let count_before = INPUT_DEVS.lock().len();
        if count_before == 0 {
            return Err("no virtio-input drivers attached".into());
        }
        devmgr::reset(dev_id).map_err(|_| "virtio-input reset failed")?;
        let count_after = INPUT_DEVS.lock().len();
        if count_after != count_before {
            return Err("virtio-input count mismatch after reset".into());
        }
        Ok(())
    }
}

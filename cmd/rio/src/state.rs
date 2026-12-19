//! Shared `rio` window state, event queues, and deferred 9P read completions.

use alloc::collections::{BTreeMap, VecDeque};
use alloc::format;
use alloc::string::String;
use alloc::sync::Arc;
use alloc::vec::Vec;

use draw::{COL_BLACK, COL_RIO_SEL, COL_WHITE, Frame, FrameColors, Mouse, Point, Rectangle};
use ninep::srv::encode_read_reply;
use r::Fd;
use r::thread::{Channel, Mutex};

pub(crate) const BORDER_PX: i32 = 4;

/// Commands sent from 9P server threads to the main `Display`-owning UI loop.
#[derive(Debug)]
pub(crate) enum RioCmd {
    NewWindow {
        rect: Option<Rectangle>,
        hide: bool,
        cmd: Option<String>,
        wdir: String,
    },
    RedrawWin(u32),
    ResizeWin(u32, Rectangle),
    MoveWin(u32, Point),
    TopWin(u32),
    BottomWin(u32),
    HideWin(u32),
    UnhideWin(u32),
    FocusWin(u32),
    DeleteWin(u32),
    #[allow(dead_code)]
    Exit,
}

/// Per-window state shared between the UI loop and its 9P `/dev` server thread.
pub(crate) struct Window {
    pub(crate) id: u32,
    pub(crate) layer_id: u32,
    pub(crate) public_name: String,
    /// Outer rectangle including border (screen coordinates).
    pub(crate) rect: Rectangle,
    pub(crate) hidden: bool,
    pub(crate) label: String,
    pub(crate) wdir: String,
    /// Built-in terminal frame (rendered when `!is_graphical`).
    pub(crate) frame: Frame,
    /// True once a child process opens `/dev/winname` or `/dev/mouse` (e.g. `acme`).
    pub(crate) is_graphical: bool,
    pub(crate) raw_mode: bool,
    /// The window's command, leader of its note group.
    pub(crate) pid: Option<u64>,
    /// Current unsubmitted terminal input line (in cooked mode).
    pub(crate) input_line: String,
    /// Write half of this window's 9P pipe, locked for async deferred replies.
    pub(crate) pipe_tx: Option<Arc<Mutex<Fd>>>,
    /// Pending console reads & buffered lines for child `/dev/cons`.
    pub(crate) cons_q: VecDeque<Vec<u8>>,
    pub(crate) cons_waiters: VecDeque<(u16, usize)>,
    /// Pending keyboard reads & buffered 9front `c<utf8>\0` events for `/dev/kbd`.
    pub(crate) kbd_q: VecDeque<Vec<u8>>,
    pub(crate) kbd_waiters: VecDeque<(u16, usize)>,
    /// Pending mouse reads & buffered 49-byte records for `/dev/mouse`.
    pub(crate) mouse_q: VecDeque<Vec<u8>>,
    pub(crate) mouse_waiters: VecDeque<(u16, usize)>,
    pub(crate) last_mouse: Mouse,
}

impl Window {
    pub(crate) fn new(id: u32, layer_id: u32, rect: Rectangle, label: String, wdir: String) -> Self {
        let inner = rect.inset(BORDER_PX);
        let colors = FrameColors {
            bg: COL_WHITE,
            fg: COL_BLACK,
            sel_bg: COL_RIO_SEL,
            sel_fg: COL_BLACK,
            tick: COL_BLACK,
        };
        let mut frame = Frame::new(inner, colors);
        frame.pad = 4;
        Self {
            id,
            layer_id,
            public_name: format!("rio.win.{id}"),
            rect,
            hidden: false,
            label,
            wdir,
            frame,
            is_graphical: false,
            raw_mode: false,
            pid: None,
            input_line: String::new(),
            pipe_tx: None,
            cons_q: VecDeque::new(),
            cons_waiters: VecDeque::new(),
            kbd_q: VecDeque::new(),
            kbd_waiters: VecDeque::new(),
            mouse_q: VecDeque::new(),
            mouse_waiters: VecDeque::new(),
            last_mouse: Mouse::default(),
        }
    }

    pub(crate) fn inner_rect(&self) -> Rectangle {
        self.rect.inset(BORDER_PX)
    }

    pub(crate) fn wctl_status(&self, is_current: bool) -> String {
        let vis = if self.hidden { "hidden" } else { "visible" };
        let cur = if is_current { "current" } else { "notcurrent" };
        format!(
            "{:>11} {:>11} {:>11} {:>11} {:>11} {:>11} {:>11} {:>11} ",
            self.rect.min.x, self.rect.min.y, self.rect.max.x, self.rect.max.y, 0, 0, cur, vis
        )
    }

    /// Sends bytes to a waiting `/dev/cons` reader or queues them.
    pub(crate) fn push_cons_input(&mut self, bytes: Vec<u8>) {
        if let Some((tag, max_n)) = self.cons_waiters.pop_front() {
            send_deferred(self.pipe_tx.as_ref(), tag, &bytes[..bytes.len().min(max_n)]);
        } else {
            if self.cons_q.len() >= 128 {
                let _ = self.cons_q.pop_front();
            }
            self.cons_q.push_back(bytes);
        }
    }

    /// Sends a 9front `c<utf8>\0` event to a waiting `/dev/kbd` reader or queues it.
    pub(crate) fn push_kbd_event(&mut self, ch: char) {
        let mut msg = Vec::with_capacity(6);
        msg.push(b'c');
        let mut tmp = [0u8; 4];
        msg.extend_from_slice(ch.encode_utf8(&mut tmp).as_bytes());
        msg.push(0);
        if let Some((tag, max_n)) = self.kbd_waiters.pop_front() {
            send_deferred(self.pipe_tx.as_ref(), tag, &msg[..msg.len().min(max_n)]);
        } else {
            if self.kbd_q.len() >= 128 {
                let _ = self.kbd_q.pop_front();
            }
            self.kbd_q.push_back(msg);
        }
    }

    /// Sends a 49-byte `m`/`r` mouse record to a waiting `/dev/mouse` reader or queues it.
    pub(crate) fn push_mouse_event(&mut self, m: Mouse) {
        self.last_mouse = m;
        let prefix = if m.resized { 'r' } else { 'm' };
        let line = format!(
            "{prefix}{:>11} {:>11} {:>11} {:>11} ",
            m.xy.x, m.xy.y, m.buttons, m.msec
        );
        let bytes = line.into_bytes();
        if let Some((tag, max_n)) = self.mouse_waiters.pop_front() {
            send_deferred(self.pipe_tx.as_ref(), tag, &bytes[..bytes.len().min(max_n)]);
        } else {
            // Coalesce motion-only events to keep pointer latency low.
            if self.mouse_q.len() >= 16 && !m.resized {
                let _ = self.mouse_q.pop_front();
            }
            self.mouse_q.push_back(bytes);
        }
    }
}

fn send_deferred(pipe_tx: Option<&Arc<Mutex<Fd>>>, tag: u16, data: &[u8]) {
    let Some(tx) = pipe_tx else {
        return;
    };
    let frame = encode_read_reply(tag, data);
    if !frame.is_empty() {
        let fd = tx.lock();
        let mut pos = 0usize;
        while pos < frame.len() {
            match r::write(*fd, &frame[pos..]) {
                Ok(0) | Err(_) => break,
                Ok(n) => pos += n,
            }
        }
    }
}

/// Global `rio` shared state.
pub(crate) struct RioState {
    pub(crate) user: String,
    pub(crate) next_win_id: u32,
    pub(crate) windows: BTreeMap<u32, Window>,
    /// Window IDs from bottom (index 0) to top (last).
    pub(crate) z_order: Vec<u32>,
    pub(crate) focused: Option<u32>,
    pub(crate) snarf: String,
    pub(crate) cmd_tx: Arc<Channel<RioCmd>>,
}

impl RioState {
    pub(crate) fn new(user: String, cmd_tx: Arc<Channel<RioCmd>>) -> Self {
        Self {
            user,
            next_win_id: 1,
            windows: BTreeMap::new(),
            z_order: Vec::new(),
            focused: None,
            snarf: String::new(),
            cmd_tx,
        }
    }

    /// Finds the topmost visible window containing screen point `pt`.
    pub(crate) fn window_at(&self, pt: Point) -> Option<u32> {
        for &id in self.z_order.iter().rev() {
            if let Some(w) = self.windows.get(&id)
                && !w.hidden
                && pt.in_rect(w.rect)
            {
                return Some(id);
            }
        }
        None
    }

    pub(crate) fn send_cmd(&self, cmd: RioCmd) {
        let _ = self.cmd_tx.send(cmd);
    }
}

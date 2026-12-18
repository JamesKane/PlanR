//! `samterm` — graphical frontend for `sam` built on `lib/draw` and `Frame`.

#![no_std]
#![no_main]

extern crate alloc;

use alloc::format;
use alloc::string::String;
use alloc::sync::Arc;
use alloc::vec;
use alloc::vec::Vec;

use draw::{
    COL_ACME_BODY, COL_ACME_SEL, COL_ACME_TAG, COL_ACME_TAG_BORDER, COL_BLACK, COL_SCROLL_BG, COL_SCROLL_FG, COL_WHITE,
    Display, Font, Frame, FrameColors, Menu, Mouse, MouseCtl, Point, Rectangle, menuhit, parse_kbd_msg,
    parse_mouse_msg, read_snarf, write_snarf,
};
use plumb::PlumbMsg;
use r::thread::Channel;
use r::{Access, Fd, OpenFlags, OpenMode};
use sam::proto::{HostMsg, TermMsg};

const STDIN: Fd = 0;
const STDOUT: Fd = 1;

const COL_SAM_CMD_BG: u32 = 0xE8F4_FFFF;
const COL_SAM_HEADER: u32 = 0x9EEE_EEFF;
const COL_SAM_BORDER: u32 = 0x4488_88FF;

const SCROLL_W: i32 = 12;
const HDR_H: i32 = 18;

#[derive(Debug)]
struct FileView {
    id: u32,
    name: String,
    dirty: bool,
    frame: Frame,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Focus {
    Cmd,
    File,
}

enum TermEvent {
    Host(HostMsg),
    Mouse(Mouse),
    Kbd(char),
    Plumb(PlumbMsg),
}

struct SamTerm {
    display: Display,
    font: Font,
    cmd_frame: Frame,
    cmd_rect: Rectangle,
    cmd_out_pt: usize,
    file_hdr_rect: Rectangle,
    file_scroll_rect: Rectangle,
    file_body_rect: Rectangle,
    files: Vec<FileView>,
    active: Option<u32>,
    focus: Focus,
    last_mouse: Mouse,
    dragging: bool,
    snarf_local: String,
    last_b2: usize,
    last_b3: usize,
}

impl SamTerm {
    fn send_term(msg: &TermMsg) {
        let bytes = msg.encode();
        let mut off = 0;
        while off < bytes.len() {
            match r::write(STDOUT, &bytes[off..]) {
                Ok(0) | Err(_) => break,
                Ok(n) => off += n,
            }
        }
    }

    fn active_file_mut(&mut self) -> Option<&mut FileView> {
        let id = self.active?;
        self.files.iter_mut().find(|f| f.id == id)
    }

    fn active_file(&self) -> Option<&FileView> {
        let id = self.active?;
        self.files.iter().find(|f| f.id == id)
    }

    fn layout_and_draw(&mut self) {
        let r = self.display.rect;
        let dst = self.display.window_id;
        self.display.fill_rect(dst, r, COL_WHITE);

        // Top ~~sam~~ command window occupies top 28% (min 80px).
        let cmd_h = (r.dy() * 28 / 100).clamp(80, r.dy() / 2);
        let cmd_hdr = Rectangle::new(r.min.x, r.min.y, r.max.x, r.min.y + HDR_H);
        self.cmd_rect = Rectangle::new(r.min.x, cmd_hdr.max.y + 1, r.max.x, r.min.y + cmd_h);
        let div_y = self.cmd_rect.max.y;

        self.display.fill_rect(
            dst,
            cmd_hdr,
            if self.focus == Focus::Cmd {
                COL_SAM_HEADER
            } else {
                COL_ACME_TAG
            },
        );
        self.font.draw_string(
            &mut self.display,
            dst,
            Point::new(cmd_hdr.min.x + 6, cmd_hdr.min.y + 2),
            COL_BLACK,
            cmd_hdr,
            "~~sam~~",
        );
        self.display.fill_rect(
            dst,
            Rectangle::new(r.min.x, cmd_hdr.max.y, r.max.x, cmd_hdr.max.y + 1),
            COL_ACME_TAG_BORDER,
        );

        self.cmd_frame.set_rect(self.cmd_rect);
        self.cmd_frame.show_tick = self.focus == Focus::Cmd;
        self.cmd_frame.draw(&mut self.display, dst, &mut self.font);

        // Thick divider between command window and file window.
        self.display
            .fill_rect(dst, Rectangle::new(r.min.x, div_y, r.max.x, div_y + 3), COL_SAM_BORDER);

        // Active file header + scrollbar + body.
        let fh_y = div_y + 3;
        self.file_hdr_rect = Rectangle::new(r.min.x, fh_y, r.max.x, (fh_y + HDR_H).min(r.max.y));
        self.display.fill_rect(
            dst,
            self.file_hdr_rect,
            if self.focus == Focus::File {
                COL_SAM_HEADER
            } else {
                COL_ACME_TAG
            },
        );
        let title = if let Some(f) = self.active_file() {
            let star = if f.dirty { "* " } else { "" };
            let nm = if f.name.is_empty() { "noname" } else { &f.name };
            format!("{star}{nm}")
        } else {
            String::from("(no file)")
        };
        self.font.draw_string(
            &mut self.display,
            dst,
            Point::new(self.file_hdr_rect.min.x + 6, self.file_hdr_rect.min.y + 2),
            COL_BLACK,
            self.file_hdr_rect,
            &title,
        );
        let body_y = (self.file_hdr_rect.max.y + 1).min(r.max.y);
        self.display.fill_rect(
            dst,
            Rectangle::new(r.min.x, self.file_hdr_rect.max.y, r.max.x, body_y),
            COL_ACME_TAG_BORDER,
        );

        self.file_scroll_rect = Rectangle::new(r.min.x, body_y, (r.min.x + SCROLL_W).min(r.max.x), r.max.y);
        self.file_body_rect = Rectangle::new(self.file_scroll_rect.max.x, body_y, r.max.x, r.max.y);

        self.display.fill_rect(dst, self.file_scroll_rect, COL_SCROLL_BG);
        if let Some(id) = self.active
            && let Some(pos) = self.files.iter().position(|f| f.id == id)
        {
            self.files[pos].frame.set_rect(self.file_body_rect);
            self.files[pos].frame.show_tick = self.focus == Focus::File;
            let total = self.files[pos].frame.layout(&mut self.font).len().max(1);
            let vis = self.files[pos].frame.visible_lines(&self.font).max(1);
            let sb_h = self.file_scroll_rect.dy().max(1);
            let total_i32 = i32::try_from(total).unwrap_or(i32::MAX).max(1);
            let top_i32 = i32::try_from(self.files[pos].frame.top_line).unwrap_or(total_i32);
            let vis_i32 = i32::try_from(vis).unwrap_or(total_i32);
            let ty = self.file_scroll_rect.min.y + (top_i32.saturating_mul(sb_h)) / total_i32;
            let th = (vis_i32.saturating_mul(sb_h) / total_i32).clamp(8, sb_h);
            let thumb = Rectangle::new(
                self.file_scroll_rect.min.x + 1,
                ty.min(self.file_scroll_rect.max.y - th),
                (self.file_scroll_rect.max.x - 1).max(self.file_scroll_rect.min.x + 1),
                (ty + th).min(self.file_scroll_rect.max.y),
            );
            self.display.fill_rect(dst, thumb, COL_SCROLL_FG);
            self.files[pos].frame.draw(&mut self.display, dst, &mut self.font);
        } else {
            self.display.fill_rect(dst, self.file_body_rect, COL_ACME_BODY);
        }

        let _ = self.display.flush();
    }

    fn handle_host(&mut self, msg: HostMsg) {
        match msg {
            HostMsg::Sync {
                id,
                name,
                text,
                p0,
                p1,
                dirty,
                current,
            } => {
                if let Some(f) = self.files.iter_mut().find(|f| f.id == id) {
                    f.name = name;
                    f.dirty = dirty;
                    f.frame.set_text(&text);
                    f.frame.p0 = (p0 as usize).min(f.frame.len());
                    f.frame.p1 = (p1 as usize).min(f.frame.len()).max(f.frame.p0);
                    f.frame.ensure_visible(f.frame.p0, &mut self.font);
                } else {
                    let colors = FrameColors {
                        bg: COL_ACME_BODY,
                        fg: COL_BLACK,
                        sel_bg: COL_ACME_SEL,
                        sel_fg: COL_BLACK,
                        tick: COL_BLACK,
                    };
                    let mut frame = Frame::new(self.file_body_rect, colors);
                    frame.pad = 4;
                    frame.set_text(&text);
                    frame.p0 = (p0 as usize).min(frame.len());
                    frame.p1 = (p1 as usize).min(frame.len()).max(frame.p0);
                    self.files.push(FileView { id, name, dirty, frame });
                }
                if current || self.active.is_none() {
                    self.active = Some(id);
                }
                self.layout_and_draw();
            }
            HostMsg::Close { id } => {
                self.files.retain(|f| f.id != id);
                if self.active == Some(id) {
                    self.active = self.files.first().map(|f| f.id);
                }
                self.layout_and_draw();
            }
            HostMsg::Out { text } => {
                let end = self.cmd_frame.len();
                self.cmd_frame.insert(end, &text);
                self.cmd_out_pt = self.cmd_frame.len();
                self.cmd_frame.p0 = self.cmd_out_pt;
                self.cmd_frame.p1 = self.cmd_out_pt;
                self.cmd_frame.ensure_visible(self.cmd_out_pt, &mut self.font);
                self.layout_and_draw();
            }
            HostMsg::Quit => r::exits(None),
        }
    }

    #[allow(clippy::too_many_lines)]
    fn handle_mouse(&mut self, m: Mouse, mctl: &MouseCtl) {
        let prev = self.last_mouse;
        self.last_mouse = m;

        // Wheel scroll on active file.
        if m.buttons & 0x18 != 0
            && let Some(f) = self.active_file_mut()
        {
            if m.buttons & 8 != 0 {
                f.frame.top_line = f.frame.top_line.saturating_sub(3);
            } else {
                f.frame.top_line = f.frame.top_line.saturating_add(3);
            }
            self.layout_and_draw();
            return;
        }

        // B2 edit menu.
        if m.buttons & 2 != 0 && prev.buttons & 2 == 0 {
            let items = &["cut", "paste", "snarf", "look", "send", "write"];
            let mut menu = Menu::new(items);
            menu.last_hit = self.last_b2;
            let dst = self.display.window_id;
            let bounds = self.display.rect;
            if let Some(hit) = menuhit(2, m, mctl, &mut self.display, dst, bounds, &mut self.font, &mut menu) {
                self.last_b2 = hit;
                self.run_b2(hit);
            }
            self.layout_and_draw();
            return;
        }

        // B3 file/window menu.
        if m.buttons & 4 != 0 && prev.buttons & 4 == 0 {
            let mut labels: Vec<String> = vec![
                String::from("~~sam~~"),
                String::from("new"),
                String::from("write"),
                String::from("close"),
            ];
            for f in &self.files {
                let mark = if f.dirty { "' " } else { "  " };
                let nm = if f.name.is_empty() { "noname" } else { &f.name };
                labels.push(format!("{mark}{nm}"));
            }
            let refs: Vec<&str> = labels.iter().map(String::as_str).collect();
            let mut menu = Menu::new(&refs);
            menu.last_hit = self.last_b3.min(refs.len().saturating_sub(1));
            let dst = self.display.window_id;
            let bounds = self.display.rect;
            if let Some(hit) = menuhit(4, m, mctl, &mut self.display, dst, bounds, &mut self.font, &mut menu) {
                self.last_b3 = hit;
                match hit {
                    0 => self.focus = Focus::Cmd,
                    1 => Self::send_term(&TermMsg::OpenReq {
                        name: String::new(),
                        addr: String::new(),
                    }),
                    2 => {
                        if let Some(id) = self.active {
                            Self::send_term(&TermMsg::Write { id });
                        }
                    }
                    3 => {
                        if let Some(id) = self.active {
                            Self::send_term(&TermMsg::CloseReq { id });
                        }
                    }
                    n if n >= 4 => {
                        if let Some(f) = self.files.get(n - 4) {
                            let id = f.id;
                            self.active = Some(id);
                            self.focus = Focus::File;
                            Self::send_term(&TermMsg::Switch { id });
                        }
                    }
                    _ => {}
                }
            }
            self.layout_and_draw();
            return;
        }

        // B1 selection / focus / scrollbar.
        if m.buttons & 1 != 0 && prev.buttons & 1 == 0 {
            if m.xy.in_rect(self.cmd_rect) {
                self.focus = Focus::Cmd;
                let idx = self.cmd_frame.char_of_pt(m.xy, &mut self.font);
                self.cmd_frame.p0 = idx;
                self.cmd_frame.p1 = idx;
                self.dragging = true;
            } else if m.xy.in_rect(self.file_body_rect) {
                self.focus = Focus::File;
                if let Some(id) = self.active
                    && let Some(pos) = self.files.iter().position(|f| f.id == id)
                {
                    let idx = self.files[pos].frame.char_of_pt(m.xy, &mut self.font);
                    self.files[pos].frame.p0 = idx;
                    self.files[pos].frame.p1 = idx;
                    self.dragging = true;
                }
            } else if m.xy.in_rect(self.file_scroll_rect)
                && let Some(f) = self.active_file_mut()
            {
                f.frame.top_line = f.frame.top_line.saturating_sub(4);
            }
            self.layout_and_draw();
        } else if m.buttons & 1 != 0 && self.dragging {
            match self.focus {
                Focus::Cmd => {
                    let idx = self.cmd_frame.char_of_pt(m.xy, &mut self.font);
                    self.cmd_frame.p1 = idx;
                }
                Focus::File => {
                    if let Some(id) = self.active
                        && let Some(pos) = self.files.iter().position(|f| f.id == id)
                    {
                        let idx = self.files[pos].frame.char_of_pt(m.xy, &mut self.font);
                        self.files[pos].frame.p1 = idx;
                    }
                }
            }
            self.layout_and_draw();
        } else if m.buttons == 0 && self.dragging {
            self.dragging = false;
            if self.focus == Focus::File
                && let Some(f) = self.active_file_mut()
            {
                if f.frame.p0 > f.frame.p1 {
                    core::mem::swap(&mut f.frame.p0, &mut f.frame.p1);
                }
                let id = f.id;
                let p0 = u32::try_from(f.frame.p0).unwrap_or(u32::MAX);
                let p1 = u32::try_from(f.frame.p1).unwrap_or(u32::MAX);
                Self::send_term(&TermMsg::Select { id, p0, p1 });
            }
        }
    }

    fn run_b2(&mut self, hit: usize) {
        match hit {
            0 => {
                // cut
                match self.focus {
                    Focus::Cmd => {
                        let sel = self.cmd_frame.selected_text();
                        if !sel.is_empty() {
                            self.snarf_local.clone_from(&sel);
                            write_snarf(&sel);
                            let (p0, p1) = (self.cmd_frame.p0, self.cmd_frame.p1);
                            self.cmd_frame.delete(p0, p1);
                        }
                    }
                    Focus::File => {
                        if let Some(f) = self.active_file() {
                            let sel = f.frame.selected_text();
                            let id = f.id;
                            let p0 = u32::try_from(f.frame.p0).unwrap_or(u32::MAX);
                            let p1 = u32::try_from(f.frame.p1).unwrap_or(u32::MAX);
                            if !sel.is_empty() {
                                self.snarf_local.clone_from(&sel);
                                write_snarf(&sel);
                                Self::send_term(&TermMsg::Edit {
                                    id,
                                    p0,
                                    p1,
                                    text: String::new(),
                                });
                            }
                        }
                    }
                }
            }
            1 => {
                // paste
                let s = {
                    let g = read_snarf();
                    if g.is_empty() { self.snarf_local.clone() } else { g }
                };
                if s.is_empty() {
                    return;
                }
                match self.focus {
                    Focus::Cmd => {
                        let (p0, p1) = (self.cmd_frame.p0, self.cmd_frame.p1);
                        self.cmd_frame.delete(p0, p1);
                        self.cmd_frame.insert(p0, &s);
                    }
                    Focus::File => {
                        if let Some(f) = self.active_file() {
                            let id = f.id;
                            let p0 = u32::try_from(f.frame.p0).unwrap_or(u32::MAX);
                            let p1 = u32::try_from(f.frame.p1).unwrap_or(u32::MAX);
                            Self::send_term(&TermMsg::Edit { id, p0, p1, text: s });
                        }
                    }
                }
            }
            2 => {
                // snarf
                let sel = match self.focus {
                    Focus::Cmd => self.cmd_frame.selected_text(),
                    Focus::File => self.active_file().map_or_else(String::new, |f| f.frame.selected_text()),
                };
                if !sel.is_empty() {
                    self.snarf_local.clone_from(&sel);
                    write_snarf(&sel);
                }
            }
            3 => {
                // look: search for selection in active file
                let pat = self.active_file().map_or_else(String::new, |f| f.frame.selected_text());
                if !pat.is_empty() {
                    Self::send_term(&TermMsg::Cmd {
                        text: format!("/{pat}/\n"),
                    });
                }
            }
            4 => {
                // send snarf to ~~sam~~ command
                let s = {
                    let g = read_snarf();
                    if g.is_empty() { self.snarf_local.clone() } else { g }
                };
                if !s.is_empty() {
                    Self::send_term(&TermMsg::Cmd { text: format!("{s}\n") });
                }
            }
            5 => {
                if let Some(id) = self.active {
                    Self::send_term(&TermMsg::Write { id });
                }
            }
            _ => {}
        }
    }

    fn handle_kbd(&mut self, ch: char) {
        match self.focus {
            Focus::Cmd => {
                match ch {
                    '\x08' => {
                        if self.cmd_frame.p0 > self.cmd_out_pt {
                            let p = self.cmd_frame.p0;
                            self.cmd_frame.delete(p - 1, p);
                        }
                    }
                    '\n' | '\r' => {
                        let end = self.cmd_frame.len();
                        self.cmd_frame.insert(end, "\n");
                        let start = self.cmd_out_pt.min(self.cmd_frame.len());
                        let line: String = self.cmd_frame.chars[start..].iter().collect();
                        self.cmd_out_pt = self.cmd_frame.len();
                        self.cmd_frame.p0 = self.cmd_out_pt;
                        self.cmd_frame.p1 = self.cmd_out_pt;
                        self.cmd_frame.ensure_visible(self.cmd_out_pt, &mut self.font);
                        Self::send_term(&TermMsg::Cmd { text: line });
                    }
                    c if !c.is_control() || c == '\t' => {
                        let mut s = String::new();
                        s.push(c);
                        let (p0, p1) = (self.cmd_frame.p0, self.cmd_frame.p1);
                        self.cmd_frame.delete(p0, p1);
                        self.cmd_frame.insert(p0, &s);
                        self.cmd_frame.ensure_visible(self.cmd_frame.p1, &mut self.font);
                    }
                    _ => {}
                }
                self.layout_and_draw();
            }
            Focus::File => {
                let Some(f) = self.active_file() else {
                    return;
                };
                let id = f.id;
                let (p0, p1) = (f.frame.p0, f.frame.p1);
                match ch {
                    '\x08' => {
                        let del_from = if p0 == p1 { p0.saturating_sub(1) } else { p0 };
                        Self::send_term(&TermMsg::Edit {
                            id,
                            p0: u32::try_from(del_from).unwrap_or(u32::MAX),
                            p1: u32::try_from(p1).unwrap_or(u32::MAX),
                            text: String::new(),
                        });
                    }
                    '\r' | '\n' => {
                        Self::send_term(&TermMsg::Edit {
                            id,
                            p0: u32::try_from(p0).unwrap_or(u32::MAX),
                            p1: u32::try_from(p1).unwrap_or(u32::MAX),
                            text: String::from("\n"),
                        });
                    }
                    c if !c.is_control() || c == '\t' => {
                        let mut s = String::new();
                        s.push(c);
                        Self::send_term(&TermMsg::Edit {
                            id,
                            p0: u32::try_from(p0).unwrap_or(u32::MAX),
                            p1: u32::try_from(p1).unwrap_or(u32::MAX),
                            text: s,
                        });
                    }
                    _ => {}
                }
            }
        }
    }

    fn handle_plumb(msg: &PlumbMsg) {
        let path = msg.data_str().trim();
        if path.is_empty() {
            return;
        }
        let full = if path.starts_with('/') || msg.wdir.is_empty() {
            String::from(path)
        } else {
            let cleaned = r::cleanname(format!("{}/{path}", msg.wdir).as_bytes());
            String::from_utf8_lossy(&cleaned).into_owned()
        };
        let addr = String::from(msg.attr("addr").unwrap_or(""));
        Self::send_term(&TermMsg::OpenReq { name: full, addr });
    }
}

fn read_exact(fd: Fd, mut buf: &mut [u8]) -> bool {
    while !buf.is_empty() {
        match r::read(fd, buf) {
            Ok(0) | Err(_) => return false,
            Ok(n) => buf = &mut buf[n..],
        }
    }
    true
}

fn read_host_msg(fd: Fd) -> Option<HostMsg> {
    let mut hdr = [0u8; 5];
    if !read_exact(fd, &mut hdr) {
        return None;
    }
    let tag = hdr[0];
    let len = u32::from_le_bytes([hdr[1], hdr[2], hdr[3], hdr[4]]) as usize;
    if len > 8 * 1024 * 1024 {
        return None;
    }
    let mut body = vec![0u8; len];
    if !read_exact(fd, &mut body) {
        return None;
    }
    HostMsg::decode(tag, &body)
}

r::main!(run);

#[allow(clippy::too_many_lines)]
fn run(_args: r::Args) -> Result<(), &'static str> {
    if let Ok(cl) = r::cstr(b"/dev/label")
        && let Ok(lfd) = r::open(
            &cl,
            OpenMode {
                access: Access::Write,
                flags: OpenFlags::empty(),
            },
        )
    {
        let _ = r::write(lfd, b"sam");
        let _ = r::close(lfd);
    }

    let display = Display::open_window()?;
    let font = Font::load_mono(&display, 11)?;

    let events: Arc<Channel<TermEvent>> = Arc::new(Channel::bounded(128));
    let menu_mouse: Arc<Channel<Mouse>> = Arc::new(Channel::bounded(32));
    let mctl = MouseCtl {
        ch: Arc::clone(&menu_mouse),
    };

    // HostMsg pipe reader (stdin).
    {
        let tx = Arc::clone(&events);
        let _ = r::thread::spawn(move || {
            while let Some(msg) = read_host_msg(STDIN) {
                let is_quit = matches!(msg, HostMsg::Quit);
                let _ = tx.send(TermEvent::Host(msg));
                if is_quit {
                    break;
                }
            }
            let _ = tx.send(TermEvent::Host(HostMsg::Quit));
        });
    }

    // Plumber edit port.
    if let Ok(pfd) = plumb::open_port("edit") {
        let tx = Arc::clone(&events);
        let _ = r::thread::spawn(move || {
            while let Some(msg) = plumb::recv(pfd) {
                let _ = tx.send(TermEvent::Plumb(msg));
            }
            let _ = r::close(pfd);
        });
    }

    // Mouse reader.
    if let Ok(cm) = r::cstr(b"/dev/mouse")
        && let Ok(mfd) = r::open(
            &cm,
            OpenMode {
                access: Access::Read,
                flags: OpenFlags::empty(),
            },
        )
    {
        let tx = Arc::clone(&events);
        let mtx = Arc::clone(&menu_mouse);
        let _ = r::thread::spawn(move || {
            let mut buf = [0u8; 64];
            loop {
                match r::read(mfd, &mut buf) {
                    Ok(0) | Err(_) => break,
                    Ok(n) => {
                        if let Some(m) = parse_mouse_msg(&buf[..n]) {
                            let _ = mtx.try_send(m);
                            let _ = tx.send(TermEvent::Mouse(m));
                        }
                    }
                }
            }
            let _ = r::close(mfd);
        });
    }

    // Keyboard reader.
    if let Ok(ck) = r::cstr(b"/dev/kbd")
        && let Ok(kfd) = r::open(
            &ck,
            OpenMode {
                access: Access::Read,
                flags: OpenFlags::empty(),
            },
        )
    {
        let tx = Arc::clone(&events);
        let _ = r::thread::spawn(move || {
            let mut buf = [0u8; 64];
            loop {
                match r::read(kfd, &mut buf) {
                    Ok(0) | Err(_) => break,
                    Ok(n) => {
                        if let Some(ch) = parse_kbd_msg(&buf[..n]) {
                            let _ = tx.send(TermEvent::Kbd(ch));
                        }
                    }
                }
            }
            let _ = r::close(kfd);
        });
    }

    let cmd_colors = FrameColors {
        bg: COL_SAM_CMD_BG,
        fg: COL_BLACK,
        sel_bg: COL_ACME_SEL,
        sel_fg: COL_BLACK,
        tick: COL_BLACK,
    };
    let mut cmd_frame = Frame::new(Rectangle::ZERO, cmd_colors);
    cmd_frame.pad = 4;

    let mut term = SamTerm {
        display,
        font,
        cmd_frame,
        cmd_rect: Rectangle::ZERO,
        cmd_out_pt: 0,
        file_hdr_rect: Rectangle::ZERO,
        file_scroll_rect: Rectangle::ZERO,
        file_body_rect: Rectangle::ZERO,
        files: Vec::new(),
        active: None,
        focus: Focus::File,
        last_mouse: Mouse::default(),
        dragging: false,
        snarf_local: String::new(),
        last_b2: 0,
        last_b3: 0,
    };
    term.layout_and_draw();

    while let Some(ev) = events.recv() {
        match ev {
            TermEvent::Host(msg) => term.handle_host(msg),
            TermEvent::Mouse(m) => {
                while menu_mouse.try_recv().is_ok() {}
                term.handle_mouse(m, &mctl);
            }
            TermEvent::Kbd(ch) => term.handle_kbd(ch),
            TermEvent::Plumb(msg) => SamTerm::handle_plumb(&msg),
        }
    }
    SamTerm::send_term(&TermMsg::Quit);
    Ok(())
}

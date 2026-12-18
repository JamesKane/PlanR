//! `acme`: Plan R's multi-column programmer's editor (`acme(1)`).
//!
//! Features:
//! - Classic Plan 9 yellow/cyan palette, draggable layout boxes, scrollbars
//! - 3-button mouse chording (B1 select, B1+B2 cut, B1+B3 paste, B2 exec, B3 look/open/plumb)
//! - Proportional & monospace font toggle (`Font`), full Undo/Redo
//! - `/mnt/plumb/edit` listener & `/mnt/acme` 9P2000 file server

#![no_std]
#![no_main]
#![allow(clippy::result_large_err)]

extern crate alloc;

mod fs;
mod model;

use alloc::format;
use alloc::string::String;
use alloc::sync::Arc;
use alloc::vec::Vec;

use abi::{BindFlags, RforkFlags as F};
use draw::{
    COL_ACME_BORDER, COL_ACME_DIRTY, COL_ACME_TAG, COL_ACME_TAG_BORDER, COL_ACME_TAG_SEL, COL_BLACK, COL_SCROLL_BG,
    COL_SCROLL_FG, Display, Font, Frame, FrameColors, KBS, KDEL, KDOWN, KEND, KHOME, KLEFT, KPGDOWN, KPGUP, KRIGHT,
    KUP, Mouse, Point, Rectangle, parse_kbd_msg, parse_mouse_msg, read_snarf, write_snarf,
};
use ninep::srv::Srv;
use plumb::PlumbMsg;
use r::thread::{Channel, Mutex};
use r::{Access, OpenFlags, OpenMode};

use crate::fs::{AcmeFs, AcmeState, PipeTransport};
use crate::model::{AcmeWin, Column, word_at};

r::main!(run);

enum AcmeEvent {
    Mouse(Mouse),
    Kbd(char),
    Plumb(PlumbMsg),
    Redraw,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Target {
    GlobalTag,
    ColTag(usize),
    WinTag(u32),
    WinBody(u32),
}

struct AcmeApp {
    display: Display,
    sans: Font,
    mono: Font,
    global_tag: Frame,
    state: Arc<Mutex<AcmeState>>,
    focus: Option<Target>,
    last_mouse: Mouse,
    drag_target: Option<(Target, usize)>,
    snarf_local: String,
}

impl AcmeApp {
    #[allow(clippy::too_many_lines)]
    fn layout_and_draw(&mut self) {
        let r = self.display.rect;
        let dst = self.display.window_id;
        let tag_h = self.sans.height + self.display.scale(6);
        let border = self.display.scale(1);
        let sb_w = self.display.scale(12);

        // Global top tag bar.
        let gtag_r = Rectangle::new(r.min.x, r.min.y, r.max.x, (r.min.y + tag_h).min(r.max.y));
        self.global_tag.set_rect(gtag_r);
        self.global_tag.draw(&mut self.display, dst, &mut self.sans);
        self.display.fill_rect(
            dst,
            Rectangle::new(r.min.x, gtag_r.max.y, r.max.x, gtag_r.max.y + border),
            COL_ACME_TAG_BORDER,
        );

        let body_top = gtag_r.max.y + border;
        let body_r = Rectangle::new(r.min.x, body_top, r.max.x, r.max.y);

        let mut st = self.state.lock();
        if st.cols.is_empty() {
            st.cols.push(Column::new());
        }
        let total_w_weight: i32 = st.cols.iter().map(|c| c.weight.max(10)).sum();
        let avail_w = body_r.dx().max(1);
        let mut cx = body_r.min.x;

        let n_cols = st.cols.len();
        for (ci, col) in st.cols.iter_mut().enumerate() {
            let cw = if ci + 1 == n_cols {
                body_r.max.x - cx
            } else {
                (avail_w * col.weight.max(10)) / total_w_weight
            };
            col.rect = Rectangle::new(cx, body_r.min.y, cx + cw, body_r.max.y);
            col.box_rect = Rectangle::new(cx, body_r.min.y, (cx + sb_w).min(col.rect.max.x), body_r.min.y + tag_h);
            let ctag_r = Rectangle::new(col.box_rect.max.x, body_r.min.y, col.rect.max.x, body_r.min.y + tag_h);
            col.tag.set_rect(ctag_r);

            // Column layout box + tag bar.
            self.display.fill_rect(dst, col.box_rect, COL_ACME_TAG);
            self.display.border(dst, col.box_rect.inset(1), 1, COL_ACME_TAG_BORDER);
            col.tag.draw(&mut self.display, dst, &mut self.sans);
            self.display.fill_rect(
                dst,
                Rectangle::new(col.rect.min.x, ctag_r.max.y, col.rect.max.x, ctag_r.max.y + border),
                COL_ACME_TAG_BORDER,
            );

            // Stack windows vertically inside column.
            let wins_top = ctag_r.max.y + border;
            let wins_h = (col.rect.max.y - wins_top).max(0);
            if col.windows.is_empty() {
                self.display.fill_rect(
                    dst,
                    Rectangle::new(col.rect.min.x, wins_top, col.rect.max.x, col.rect.max.y),
                    COL_ACME_TAG,
                );
            } else {
                let total_h_w: i32 = col.windows.iter().map(|w| w.weight.max(10)).sum();
                let mut wy = wins_top;
                let n_wins = col.windows.len();
                for (wi, win) in col.windows.iter_mut().enumerate() {
                    let wh = if wi + 1 == n_wins {
                        col.rect.max.y - wy
                    } else {
                        (wins_h * win.weight.max(10)) / total_h_w
                    };
                    win.rect = Rectangle::new(col.rect.min.x, wy, col.rect.max.x, wy + wh);
                    win.box_rect = Rectangle::new(
                        win.rect.min.x,
                        wy,
                        (win.rect.min.x + sb_w).min(win.rect.max.x),
                        (wy + tag_h).min(win.rect.max.y),
                    );
                    let wtag_r =
                        Rectangle::new(win.box_rect.max.x, wy, win.rect.max.x, (wy + tag_h).min(win.rect.max.y));
                    win.tag.set_rect(wtag_r);

                    let body_y = (wtag_r.max.y + border).min(win.rect.max.y);
                    win.scroll_rect = Rectangle::new(
                        win.rect.min.x,
                        body_y,
                        (win.rect.min.x + sb_w).min(win.rect.max.x),
                        win.rect.max.y,
                    );
                    let wbody_r = Rectangle::new(win.scroll_rect.max.x, body_y, win.rect.max.x, win.rect.max.y);
                    win.body.set_rect(wbody_r);

                    // Draw window layout box (filled dark blue if dirty, hollow if clean).
                    self.display.fill_rect(dst, win.box_rect, COL_ACME_TAG);
                    self.display.border(dst, win.box_rect.inset(1), 1, COL_ACME_TAG_BORDER);
                    if win.dirty {
                        self.display.fill_rect(dst, win.box_rect.inset(3), COL_ACME_DIRTY);
                    }
                    // Draw window tag & divider.
                    win.tag.draw(&mut self.display, dst, &mut self.sans);
                    self.display.fill_rect(
                        dst,
                        Rectangle::new(win.rect.min.x, wtag_r.max.y, win.rect.max.x, body_y),
                        COL_ACME_TAG_BORDER,
                    );

                    // Draw scrollbar + body.
                    let font = if win.use_mono { &mut self.mono } else { &mut self.sans };
                    let total_lines = win.body.layout(font).len().max(1);
                    let vis_lines = win.body.visible_lines(font).max(1);
                    self.display.fill_rect(dst, win.scroll_rect, COL_SCROLL_BG);
                    let sb_h = win.scroll_rect.dy().max(1);
                    let total_i32 = i32::try_from(total_lines).unwrap_or(i32::MAX).max(1);
                    let top_i32 = i32::try_from(win.body.top_line).unwrap_or(total_i32);
                    let vis_i32 = i32::try_from(vis_lines).unwrap_or(total_i32);
                    let thumb_y0 = win.scroll_rect.min.y + (top_i32.saturating_mul(sb_h)) / total_i32;
                    let thumb_h = (vis_i32.saturating_mul(sb_h) / total_i32).clamp(8, sb_h);
                    let thumb = Rectangle::new(
                        win.scroll_rect.min.x + 1,
                        thumb_y0.min(win.scroll_rect.max.y - thumb_h),
                        (win.scroll_rect.max.x - 1).max(win.scroll_rect.min.x + 1),
                        (thumb_y0 + thumb_h).min(win.scroll_rect.max.y),
                    );
                    self.display.fill_rect(dst, thumb, COL_SCROLL_FG);
                    win.body.draw(&mut self.display, dst, font);

                    // Window bottom separator.
                    if wi + 1 < n_wins {
                        self.display.fill_rect(
                            dst,
                            Rectangle::new(win.rect.min.x, win.rect.max.y - border, win.rect.max.x, win.rect.max.y),
                            COL_ACME_BORDER,
                        );
                    }
                    wy += wh;
                }
            }

            // Column vertical separator.
            if ci + 1 < n_cols {
                self.display.fill_rect(
                    dst,
                    Rectangle::new(col.rect.max.x - border, body_r.min.y, col.rect.max.x, body_r.max.y),
                    COL_ACME_BORDER,
                );
            }
            cx += cw;
        }
        drop(st);
        let _ = self.display.flush();
    }

    fn hit_test(&self, pt: Point) -> Option<Target> {
        if pt.in_rect(self.global_tag.rect) {
            return Some(Target::GlobalTag);
        }
        let st = self.state.lock();
        for (ci, col) in st.cols.iter().enumerate() {
            if !pt.in_rect(col.rect) {
                continue;
            }
            if pt.in_rect(col.tag.rect) {
                return Some(Target::ColTag(ci));
            }
            for win in &col.windows {
                if pt.in_rect(win.tag.rect) {
                    return Some(Target::WinTag(win.id));
                }
                if pt.in_rect(win.body.rect) {
                    return Some(Target::WinBody(win.id));
                }
            }
        }
        None
    }

    fn handle_mouse(&mut self, m: Mouse) {
        if m.resized {
            let _ = self.display.refresh_window();
            self.layout_and_draw();
            return;
        }
        let prev = self.last_mouse;
        self.last_mouse = m;
        let pressed = m.buttons & !prev.buttons;

        // B1+B2 chord (cut) or B1+B3 chord (paste) while B1 is held!
        if m.buttons & 1 != 0 && (pressed & 2 != 0 || pressed & 4 != 0) {
            if let Some(target) = self.focus {
                if pressed & 2 != 0 {
                    self.do_cut(target);
                } else {
                    self.do_paste(target);
                }
                self.layout_and_draw();
            }
            return;
        }

        // Continue B1 drag selection.
        if let Some((target, anchor)) = self.drag_target {
            if m.buttons & 1 != 0 {
                self.update_selection(target, anchor, m.xy);
                self.layout_and_draw();
                return;
            }
            self.drag_target = None;
        }

        // Scroll wheel inside any window body.
        if m.buttons & (8 | 16) != 0
            && let Some(Target::WinBody(id)) = self.hit_test(m.xy)
        {
            let delta = if m.buttons & 8 != 0 { -3 } else { 3 };
            let mut st = self.state.lock();
            if let Some(w) = st.find_win_mut(id) {
                let font = if w.use_mono { &mut self.mono } else { &mut self.sans };
                w.body.scroll(delta, font);
            }
            drop(st);
            self.layout_and_draw();
            return;
        }

        let Some(target) = self.hit_test(m.xy) else {
            return;
        };

        if pressed & 1 != 0 {
            self.focus = Some(target);
            let pos = self.char_at(target, m.xy);
            self.set_selection(target, pos, pos);
            self.drag_target = Some((target, pos));
            self.layout_and_draw();
        } else if pressed & 2 != 0 {
            let cmd = self.clicked_or_selected(target, m.xy);
            self.execute_b2(target, &cmd);
            self.layout_and_draw();
        } else if pressed & 4 != 0 {
            let arg = self.clicked_or_selected(target, m.xy);
            self.execute_b3(target, &arg);
            self.layout_and_draw();
        }
    }

    fn handle_kbd(&mut self, ch: char) {
        let Some(target) = self.focus else {
            return;
        };
        match target {
            Target::GlobalTag => {
                edit_frame_key(&mut self.global_tag, ch, &mut self.sans);
            }
            Target::ColTag(ci) => {
                let mut st = self.state.lock();
                if let Some(col) = st.cols.get_mut(ci) {
                    edit_frame_key(&mut col.tag, ch, &mut self.sans);
                }
            }
            Target::WinTag(id) => {
                let mut st = self.state.lock();
                if let Some(w) = st.find_win_mut(id) {
                    edit_frame_key(&mut w.tag, ch, &mut self.sans);
                }
            }
            Target::WinBody(id) => {
                let mut st = self.state.lock();
                if let Some(w) = st.find_win_mut(id) {
                    let font = if w.use_mono { &mut self.mono } else { &mut self.sans };
                    match ch {
                        KPGUP => w.body.scroll(-10, font),
                        KPGDOWN => w.body.scroll(10, font),
                        KUP => w.body.scroll(-1, font),
                        KDOWN => w.body.scroll(1, font),
                        KLEFT => {
                            let p = w.body.p0.saturating_sub(1);
                            w.body.p0 = p;
                            w.body.p1 = p;
                        }
                        KRIGHT => {
                            let p = (w.body.p1 + 1).min(w.body.len());
                            w.body.p0 = p;
                            w.body.p1 = p;
                        }
                        KHOME => {
                            w.body.p0 = 0;
                            w.body.p1 = 0;
                            w.body.top_line = 0;
                        }
                        KEND => {
                            let end = w.body.len();
                            w.body.p0 = end;
                            w.body.p1 = end;
                            w.body.ensure_visible(end, font);
                        }
                        KBS => {
                            if w.body.p0 != w.body.p1 {
                                let (a, b) = (w.body.p0, w.body.p1);
                                w.record_replace(a, b, "");
                            } else if w.body.p0 > 0 {
                                let p = w.body.p0;
                                w.record_replace(p - 1, p, "");
                            }
                        }
                        KDEL => {
                            if w.body.p0 != w.body.p1 {
                                let (a, b) = (w.body.p0, w.body.p1);
                                w.record_replace(a, b, "");
                            } else if w.body.p0 < w.body.len() {
                                let p = w.body.p0;
                                w.record_replace(p, p + 1, "");
                            }
                        }
                        other => {
                            let mut tmp = [0u8; 4];
                            let s = other.encode_utf8(&mut tmp);
                            let (a, b) = (w.body.p0, w.body.p1);
                            w.record_replace(a, b, s);
                            w.body.ensure_visible(w.body.p1, font);
                        }
                    }
                }
            }
        }
        self.layout_and_draw();
    }

    fn handle_plumb(&mut self, msg: &PlumbMsg) {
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
        let addr = msg.attr("addr").map(String::from);
        self.open_file_with_addr(&full, addr.as_deref());
        self.layout_and_draw();
    }

    fn open_file_with_addr(&mut self, path: &str, addr: Option<&str>) {
        let mut st = self.state.lock();
        let col_idx = st.cols.len().saturating_sub(1);
        let id = st.open_or_focus(path, col_idx);
        if let Some(spec) = addr
            && let Some(w) = st.find_win_mut(id)
            && let Some((a0, a1)) = w.eval_addr(spec)
        {
            w.body.p0 = a0;
            w.body.p1 = a1;
            let font = if w.use_mono { &mut self.mono } else { &mut self.sans };
            w.body.ensure_visible(a0, font);
        }
        drop(st);
        self.focus = Some(Target::WinBody(id));
    }

    #[allow(clippy::too_many_lines)]
    fn execute_b2(&mut self, target: Target, cmd: &str) {
        let cmd = cmd.trim();
        if cmd.is_empty() {
            return;
        }
        let first = cmd.split_ascii_whitespace().next().unwrap_or("");
        match first {
            "Exit" => r::exits(None),
            "Newcol" => {
                self.state.lock().cols.push(Column::new());
            }
            "Delcol" => {
                if let Target::ColTag(ci) = target {
                    let mut st = self.state.lock();
                    if st.cols.len() > 1 && ci < st.cols.len() {
                        st.cols.remove(ci);
                    }
                }
            }
            "New" => {
                let ci = match target {
                    Target::ColTag(c) => c,
                    _ => self.state.lock().cols.len().saturating_sub(1),
                };
                let mut st = self.state.lock();
                let id = st.next_id;
                st.next_id += 1;
                if ci < st.cols.len() {
                    st.cols[ci].windows.push(AcmeWin::new(id, "", false));
                }
            }
            "Putall" => {
                let mut failures: Vec<String> = Vec::new();
                let mut st = self.state.lock();
                for col in &mut st.cols {
                    for w in &mut col.windows {
                        if w.dirty
                            && !w.name.is_empty()
                            && !w.is_dir
                            && let Err(e) = w.put_to_disk()
                        {
                            failures.push(format!("{}: {e}\n", w.name));
                        }
                    }
                }
                drop(st);
                self.report_errors(&failures);
            }
            "Del" => {
                if let Target::WinTag(id) | Target::WinBody(id) = target {
                    self.state.lock().delete_win(id);
                }
            }
            "Get" => {
                if let Target::WinTag(id) | Target::WinBody(id) = target {
                    let mut st = self.state.lock();
                    let failure = st
                        .find_win_mut(id)
                        .and_then(|w| w.load_from_disk().err().map(|e| format!("{}: {e}\n", w.name)));
                    drop(st);
                    if let Some(f) = failure {
                        self.report_errors(&[f]);
                    }
                }
            }
            "Put" => {
                if let Target::WinTag(id) | Target::WinBody(id) = target {
                    let mut st = self.state.lock();
                    let failure = st
                        .find_win_mut(id)
                        .and_then(|w| w.put_to_disk().err().map(|e| format!("{}: {e}\n", w.name)));
                    drop(st);
                    if let Some(f) = failure {
                        self.report_errors(&[f]);
                    }
                }
            }
            "Undo" => {
                if let Target::WinTag(id) | Target::WinBody(id) = target {
                    let mut st = self.state.lock();
                    if let Some(w) = st.find_win_mut(id) {
                        w.apply_undo();
                    }
                }
            }
            "Redo" => {
                if let Target::WinTag(id) | Target::WinBody(id) = target {
                    let mut st = self.state.lock();
                    if let Some(w) = st.find_win_mut(id) {
                        w.apply_redo();
                    }
                }
            }
            "Cut" => self.do_cut(target),
            "Snarf" => self.do_snarf(target),
            "Paste" => self.do_paste(target),
            "Font" => {
                if let Target::WinTag(id) | Target::WinBody(id) = target {
                    let mut st = self.state.lock();
                    if let Some(w) = st.find_win_mut(id) {
                        w.use_mono = !w.use_mono;
                    }
                }
            }
            "Look" => {
                let needle = cmd.strip_prefix("Look").unwrap_or("").trim();
                let pat = if needle.is_empty() {
                    self.get_snarf()
                } else {
                    String::from(needle)
                };
                if !pat.is_empty() {
                    self.look_in_target(target, &pat);
                }
            }
            "Sort" => {
                if let Target::ColTag(ci) = target {
                    let mut st = self.state.lock();
                    if let Some(col) = st.cols.get_mut(ci) {
                        col.windows.sort_by(|a, b| a.name.cmp(&b.name));
                    }
                }
            }
            "Zerox" => {
                if let Target::WinTag(id) | Target::WinBody(id) = target {
                    let mut st = self.state.lock();
                    if let Some(orig) = st.find_win(id) {
                        let nm = orig.name.clone();
                        let txt = orig.body.text();
                        let is_dir = orig.is_dir;
                        let new_id = st.next_id;
                        st.next_id += 1;
                        let mut dup = AcmeWin::new(new_id, &nm, is_dir);
                        dup.body.set_text(&txt);
                        let last = st.cols.len().saturating_sub(1);
                        st.cols[last].windows.push(dup);
                    }
                }
            }
            _ => {
                self.run_external_b2(target, cmd);
            }
        }
    }

    fn execute_b3(&mut self, target: Target, arg: &str) {
        let arg = arg.trim();
        if arg.is_empty() {
            return;
        }
        let wdir = self.wdir_of(target);
        // Check if `arg` is `file[:addr]` pointing to an existing file/directory.
        let (path_part, addr_part) = match arg.split_once(':') {
            Some((p, a)) => (p, Some(a)),
            None => (arg, None),
        };
        let candidate = if path_part.starts_with('/') {
            String::from(path_part)
        } else {
            let cleaned = r::cleanname(format!("{wdir}/{path_part}").as_bytes());
            String::from_utf8_lossy(&cleaned).into_owned()
        };
        if let Ok(c) = r::cstr(candidate.as_bytes())
            && r::dirstat(&c).is_ok()
        {
            self.open_file_with_addr(&candidate, addr_part);
            return;
        }
        // Try plumber next.
        let msg = PlumbMsg::text("acme", "", &wdir, arg);
        if plumb::send(&msg).is_ok() {
            return;
        }
        // Fallback: literal search (`Look`) in current window.
        self.look_in_target(target, arg);
    }

    fn run_external_b2(&mut self, target: Target, cmd: &str) {
        let wdir = self.wdir_of(target);
        let (mode, shell_cmd) = if let Some(rest) = cmd.strip_prefix('|') {
            ('|', rest.trim())
        } else if let Some(rest) = cmd.strip_prefix('<') {
            ('<', rest.trim())
        } else if let Some(rest) = cmd.strip_prefix('>') {
            ('>', rest.trim())
        } else {
            (' ', cmd)
        };
        let input_data = if matches!(mode, '|' | '>') {
            self.selected_of(target)
        } else {
            String::new()
        };

        let Ok([in_r, in_w]) = r::pipe() else {
            return;
        };
        let Ok([out_r, out_w]) = r::pipe() else {
            let _ = r::close(in_r);
            let _ = r::close(in_w);
            return;
        };

        match r::thread::rfork_proc(F::PROC | F::FDG | F::NAMEG | F::NOTEG | F::NOWAIT) {
            Ok(0) => {
                let _ = r::close(in_w);
                let _ = r::close(out_r);
                let _ = r::dup(in_r, Some(0));
                let _ = r::dup(out_w, Some(1));
                let _ = r::dup(out_w, Some(2));
                let _ = r::close(in_r);
                let _ = r::close(out_w);
                if let Ok(cw) = r::cstr(wdir.as_bytes()) {
                    let _ = r::chdir(&cw);
                }
                if let (Ok(rc), Ok(cf), Ok(cc)) = (r::cstr(b"/bin/rc"), r::cstr(b"-c"), r::cstr(shell_cmd.as_bytes())) {
                    let argv = [rc.as_c_str(), cf.as_c_str(), cc.as_c_str()];
                    let _ = r::exec(&rc, &argv);
                }
                r::exits(Some(b"exec failed"));
            }
            Ok(_) => {
                let _ = r::close(in_r);
                let _ = r::close(out_w);
                if !input_data.is_empty() {
                    let _ = r::write(in_w, input_data.as_bytes());
                }
                let _ = r::close(in_w);
                let mut output = Vec::new();
                let mut buf = [0u8; 4096];
                loop {
                    match r::read(out_r, &mut buf) {
                        Ok(0) | Err(_) => break,
                        Ok(n) => output.extend_from_slice(&buf[..n]),
                    }
                }
                let _ = r::close(out_r);
                let out_str = String::from_utf8_lossy(&output).into_owned();
                if matches!(mode, '|' | '<') {
                    if let Target::WinBody(id) | Target::WinTag(id) = target {
                        let mut st = self.state.lock();
                        if let Some(w) = st.find_win_mut(id) {
                            let (a, b) = (w.body.p0, w.body.p1);
                            w.record_replace(a, b, &out_str);
                        }
                    }
                } else if !out_str.is_empty() {
                    let err_name = format!("{}/+Errors", wdir.trim_end_matches('/'));
                    let mut st = self.state.lock();
                    let col_idx = st.cols.len().saturating_sub(1);
                    let id = st.open_or_focus(&err_name, col_idx);
                    if let Some(w) = st.find_win_mut(id) {
                        let end = w.body.len();
                        w.body.insert(end, &out_str);
                        w.dirty = false;
                    }
                }
            }
            Err(_) => {
                let _ = r::close(in_r);
                let _ = r::close(in_w);
                let _ = r::close(out_r);
                let _ = r::close(out_w);
            }
        }
    }

    /// Shows failure messages in the `+Errors` window, as Acme does.
    fn report_errors(&mut self, msgs: &[String]) {
        if msgs.is_empty() {
            return;
        }
        let mut st = self.state.lock();
        let col_idx = st.cols.len().saturating_sub(1);
        let id = st.open_or_focus("+Errors", col_idx);
        if let Some(w) = st.find_win_mut(id) {
            for m in msgs {
                let end = w.body.len();
                w.body.insert(end, m);
            }
            w.dirty = false;
        }
    }

    fn look_in_target(&mut self, target: Target, pat: &str) {
        let (Target::WinBody(id) | Target::WinTag(id)) = target else {
            return;
        };
        let mut st = self.state.lock();
        let Some(w) = st.find_win_mut(id) else {
            return;
        };
        let text = w.body.text();
        let start_byte: usize = w.body.chars[..w.body.p1.min(w.body.len())]
            .iter()
            .map(|c| c.len_utf8())
            .sum();
        let found = text[start_byte..]
            .find(pat)
            .map(|rel| start_byte + rel)
            .or_else(|| text.find(pat));
        if let Some(byte_off) = found {
            let c0 = text[..byte_off].chars().count();
            let c1 = c0 + pat.chars().count();
            w.body.p0 = c0;
            w.body.p1 = c1;
            let font = if w.use_mono { &mut self.mono } else { &mut self.sans };
            w.body.ensure_visible(c0, font);
        }
    }

    fn do_snarf(&mut self, target: Target) {
        let s = self.selected_of(target);
        if !s.is_empty() {
            self.snarf_local.clone_from(&s);
            write_snarf(&s);
        }
    }

    fn do_cut(&mut self, target: Target) {
        self.do_snarf(target);
        match target {
            Target::GlobalTag => self.global_tag.replace_selection(""),
            Target::ColTag(ci) => {
                if let Some(c) = self.state.lock().cols.get_mut(ci) {
                    c.tag.replace_selection("");
                }
            }
            Target::WinTag(id) => {
                if let Some(w) = self.state.lock().find_win_mut(id) {
                    w.tag.replace_selection("");
                }
            }
            Target::WinBody(id) => {
                if let Some(w) = self.state.lock().find_win_mut(id) {
                    let (a, b) = (w.body.p0, w.body.p1);
                    w.record_replace(a, b, "");
                }
            }
        }
    }

    fn do_paste(&mut self, target: Target) {
        let s = self.get_snarf();
        if s.is_empty() {
            return;
        }
        match target {
            Target::GlobalTag => self.global_tag.replace_selection(&s),
            Target::ColTag(ci) => {
                if let Some(c) = self.state.lock().cols.get_mut(ci) {
                    c.tag.replace_selection(&s);
                }
            }
            Target::WinTag(id) => {
                if let Some(w) = self.state.lock().find_win_mut(id) {
                    w.tag.replace_selection(&s);
                }
            }
            Target::WinBody(id) => {
                if let Some(w) = self.state.lock().find_win_mut(id) {
                    let (a, b) = (w.body.p0, w.body.p1);
                    w.record_replace(a, b, &s);
                }
            }
        }
    }

    fn get_snarf(&self) -> String {
        let s = read_snarf();
        if s.is_empty() { self.snarf_local.clone() } else { s }
    }

    fn wdir_of(&self, target: Target) -> String {
        match target {
            Target::WinTag(id) | Target::WinBody(id) => self
                .state
                .lock()
                .find_win(id)
                .map_or_else(|| String::from("/"), AcmeWin::dir_of),
            _ => String::from("/"),
        }
    }

    fn selected_of(&self, target: Target) -> String {
        match target {
            Target::GlobalTag => self.global_tag.selected_text(),
            Target::ColTag(ci) => self
                .state
                .lock()
                .cols
                .get(ci)
                .map_or_else(String::new, |c| c.tag.selected_text()),
            Target::WinTag(id) => self
                .state
                .lock()
                .find_win(id)
                .map_or_else(String::new, |w| w.tag.selected_text()),
            Target::WinBody(id) => self
                .state
                .lock()
                .find_win(id)
                .map_or_else(String::new, |w| w.body.selected_text()),
        }
    }

    fn char_at(&mut self, target: Target, pt: Point) -> usize {
        match target {
            Target::GlobalTag => self.global_tag.char_of_pt(pt, &mut self.sans),
            Target::ColTag(ci) => self
                .state
                .lock()
                .cols
                .get(ci)
                .map_or(0, |c| c.tag.char_of_pt(pt, &mut self.sans)),
            Target::WinTag(id) => self
                .state
                .lock()
                .find_win(id)
                .map_or(0, |w| w.tag.char_of_pt(pt, &mut self.sans)),
            Target::WinBody(id) => {
                let st = self.state.lock();
                st.find_win(id).map_or(0, |w| {
                    let font = if w.use_mono { &mut self.mono } else { &mut self.sans };
                    w.body.char_of_pt(pt, font)
                })
            }
        }
    }

    fn set_selection(&mut self, target: Target, p0: usize, p1: usize) {
        match target {
            Target::GlobalTag => {
                self.global_tag.p0 = p0;
                self.global_tag.p1 = p1;
            }
            Target::ColTag(ci) => {
                if let Some(c) = self.state.lock().cols.get_mut(ci) {
                    c.tag.p0 = p0;
                    c.tag.p1 = p1;
                }
            }
            Target::WinTag(id) => {
                if let Some(w) = self.state.lock().find_win_mut(id) {
                    w.tag.p0 = p0;
                    w.tag.p1 = p1;
                }
            }
            Target::WinBody(id) => {
                if let Some(w) = self.state.lock().find_win_mut(id) {
                    w.body.p0 = p0;
                    w.body.p1 = p1;
                }
            }
        }
    }

    fn update_selection(&mut self, target: Target, anchor: usize, pt: Point) {
        let cur = self.char_at(target, pt);
        self.set_selection(target, anchor.min(cur), anchor.max(cur));
    }

    fn clicked_or_selected(&mut self, target: Target, pt: Point) -> String {
        let pos = self.char_at(target, pt);
        match target {
            Target::GlobalTag => {
                if self.global_tag.p0 != self.global_tag.p1
                    && pos >= self.global_tag.p0.min(self.global_tag.p1)
                    && pos <= self.global_tag.p0.max(self.global_tag.p1)
                {
                    self.global_tag.selected_text()
                } else {
                    word_at(&self.global_tag.chars, pos)
                }
            }
            Target::ColTag(ci) => {
                let st = self.state.lock();
                st.cols.get(ci).map_or_else(String::new, |c| word_at(&c.tag.chars, pos))
            }
            Target::WinTag(id) => {
                let st = self.state.lock();
                st.find_win(id).map_or_else(String::new, |w| {
                    if w.tag.p0 != w.tag.p1 && pos >= w.tag.p0.min(w.tag.p1) && pos <= w.tag.p0.max(w.tag.p1) {
                        w.tag.selected_text()
                    } else {
                        word_at(&w.tag.chars, pos)
                    }
                })
            }
            Target::WinBody(id) => {
                let st = self.state.lock();
                st.find_win(id).map_or_else(String::new, |w| {
                    if w.body.p0 != w.body.p1 && pos >= w.body.p0.min(w.body.p1) && pos <= w.body.p0.max(w.body.p1) {
                        w.body.selected_text()
                    } else {
                        word_at(&w.body.chars, pos)
                    }
                })
            }
        }
    }
}

fn edit_frame_key(fr: &mut Frame, ch: char, font: &mut Font) {
    match ch {
        KBS => {
            if fr.p0 != fr.p1 {
                fr.replace_selection("");
            } else if fr.p0 > 0 {
                let p = fr.p0;
                fr.delete(p - 1, p);
            }
        }
        KDEL => {
            if fr.p0 != fr.p1 {
                fr.replace_selection("");
            } else if fr.p0 < fr.len() {
                let p = fr.p0;
                fr.delete(p, p + 1);
            }
        }
        KLEFT => {
            let p = fr.p0.saturating_sub(1);
            fr.p0 = p;
            fr.p1 = p;
        }
        KRIGHT => {
            let p = (fr.p1 + 1).min(fr.len());
            fr.p0 = p;
            fr.p1 = p;
        }
        other => {
            let mut tmp = [0u8; 4];
            let s = other.encode_utf8(&mut tmp);
            fr.replace_selection(s);
            fr.ensure_visible(fr.p1, font);
        }
    }
}

fn current_user() -> String {
    if let Ok(c) = r::cstr(b"/dev/user")
        && let Ok(fd) = r::open(
            &c,
            OpenMode {
                access: Access::Read,
                flags: OpenFlags::empty(),
            },
        )
    {
        let mut b = [0u8; 64];
        let n = r::read(fd, &mut b).unwrap_or(0);
        let _ = r::close(fd);
        if n > 0 {
            return String::from(String::from_utf8_lossy(&b[..n]).trim());
        }
    }
    String::from("eve")
}

#[allow(clippy::too_many_lines)]
fn run(args: r::Args) -> Result<(), &'static str> {
    let mut opts = r::Opts::new(args.iter());
    while let Some(opt) = opts.next() {
        match opt {
            'f' | 'F' | 'c' => {
                let _ = opts.arg();
            }
            _ => {}
        }
    }
    let files: Vec<String> = opts
        .rest()
        .into_iter()
        .map(|b| String::from_utf8_lossy(b).into_owned())
        .collect();

    // Update window label if running inside rio.
    if let Ok(cl) = r::cstr(b"/dev/label")
        && let Ok(lfd) = r::open(
            &cl,
            OpenMode {
                access: Access::Write,
                flags: OpenFlags::empty(),
            },
        )
    {
        let _ = r::write(lfd, b"acme");
        let _ = r::close(lfd);
    }

    let display = Display::open_window()?;
    let sans = Font::load_sans(&display, 11)?;
    let mono = Font::load_mono(&display, 11)?;

    let user = current_user();
    let events: Arc<Channel<AcmeEvent>> = Arc::new(Channel::bounded(128));
    let redraw_ch: Arc<Channel<()>> = Arc::new(Channel::bounded(8));

    let mut cols = alloc::vec![Column::new()];
    let mut next_id = 1u32;
    if files.is_empty() {
        let mut w = AcmeWin::new(next_id, "/usr/eve", true);
        let _ = w.load_from_disk();
        next_id += 1;
        cols[0].windows.push(w);
    } else {
        for f in &files {
            let mut w = AcmeWin::new(next_id, f, false);
            let _ = w.load_from_disk();
            next_id += 1;
            cols[0].windows.push(w);
        }
    }

    let state = Arc::new(Mutex::new(AcmeState {
        next_id,
        cols,
        redraw_tx: Arc::clone(&redraw_ch),
    }));

    // Forward redraw notifications into events.
    {
        let ev_tx = Arc::clone(&events);
        let r_rx = Arc::clone(&redraw_ch);
        let _ = r::thread::spawn(move || {
            while r_rx.recv().is_some() {
                let _ = ev_tx.send(AcmeEvent::Redraw);
            }
        });
    }

    // Mount /mnt/acme 9P2000 server and post /srv/acme.<user>.
    if let Ok([c_fd, s_fd]) = r::pipe() {
        let srv_path = format!("#s/acme.{user}");
        if let Ok(csrv) = r::cstr(srv_path.as_bytes()) {
            let _ = r::remove(&csrv);
            if let Ok(sf) = r::create(
                &csrv,
                OpenMode {
                    access: Access::Write,
                    flags: OpenFlags::empty(),
                },
                0o660,
            ) {
                let _ = r::write(sf, format!("{c_fd}").as_bytes());
                let _ = r::close(sf);
            }
        }
        let fs_state = Arc::clone(&state);
        let fs_user = user.clone();
        let _ = r::thread::spawn(move || {
            let mut srv = Srv::new(AcmeFs::new(fs_state, fs_user), 32_768);
            let mut tr = PipeTransport(s_fd);
            let _ = srv.serve(&mut tr);
            let _ = r::close(s_fd);
        });
        if let (Ok(cmnt), Ok(caname)) = (r::cstr(b"/mnt/acme"), r::cstr(b"")) {
            let _ = r::mount(c_fd, None, &cmnt, BindFlags::empty(), &caname);
        }
        let _ = r::close(c_fd);
    }

    // Listen on /mnt/plumb/edit if plumber is mounted.
    if let Ok(pfd) = plumb::open_port("edit") {
        let ev_tx = Arc::clone(&events);
        let _ = r::thread::spawn(move || {
            while let Some(msg) = plumb::recv(pfd) {
                let _ = ev_tx.send(AcmeEvent::Plumb(msg));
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
        let ev_tx = Arc::clone(&events);
        let _ = r::thread::spawn(move || {
            let mut buf = [0u8; 64];
            loop {
                match r::read(mfd, &mut buf) {
                    Ok(0) | Err(_) => break,
                    Ok(n) => {
                        if let Some(m) = parse_mouse_msg(&buf[..n]) {
                            let _ = ev_tx.send(AcmeEvent::Mouse(m));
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
        let ev_tx = Arc::clone(&events);
        let _ = r::thread::spawn(move || {
            let mut buf = [0u8; 64];
            loop {
                match r::read(kfd, &mut buf) {
                    Ok(0) | Err(_) => break,
                    Ok(n) => {
                        if let Some(ch) = parse_kbd_msg(&buf[..n]) {
                            let _ = ev_tx.send(AcmeEvent::Kbd(ch));
                        }
                    }
                }
            }
            let _ = r::close(kfd);
        });
    }

    let gtag_colors = FrameColors {
        bg: COL_ACME_TAG,
        fg: COL_BLACK,
        sel_bg: COL_ACME_TAG_SEL,
        sel_fg: COL_BLACK,
        tick: COL_BLACK,
    };
    let mut global_tag = Frame::new(Rectangle::ZERO, gtag_colors);
    global_tag.pad = 2;
    global_tag.show_tick = false;
    global_tag.set_text("Newcol Kill Putall Exit ");

    let mut app = AcmeApp {
        display,
        sans,
        mono,
        global_tag,
        state,
        focus: Some(Target::WinBody(1)),
        last_mouse: Mouse::default(),
        drag_target: None,
        snarf_local: String::new(),
    };
    app.layout_and_draw();

    while let Some(ev) = events.recv() {
        match ev {
            AcmeEvent::Mouse(m) => app.handle_mouse(m),
            AcmeEvent::Kbd(ch) => app.handle_kbd(ch),
            AcmeEvent::Plumb(msg) => app.handle_plumb(&msg),
            AcmeEvent::Redraw => app.layout_and_draw(),
        }
    }

    Ok(())
}

//! `rio`: Plan R's multiplexing Plan 9 window system (`rio(1)`).
//!
//! Usage: `rio [-i initscript]`

#![no_std]
#![no_main]
#![allow(clippy::result_large_err)]

extern crate alloc;

#[allow(dead_code)]
mod cursors;
mod fs;
mod state;

use alloc::collections::VecDeque;
use alloc::format;
use alloc::string::String;
use alloc::sync::Arc;
use alloc::vec::Vec;

use abi::{BindFlags, RforkFlags as F};
use draw::{
    COL_GREY_BG, COL_RIO_ACTIVE, COL_RIO_INACTIVE, COL_WHITE, Display, Font, KALTTAB, KBS, KDEL, KDOWN, KEOF, KNAK,
    KPGDOWN, KPGUP, KUP, Menu, Mouse, MouseCtl, Point, Rectangle, menuhit, parse_kbd_msg, parse_mouse_msg,
};
use ninep::srv::Srv;
use plumb::PlumbMsg;
use r::thread::{Channel, Mutex};
use r::{Access, OpenFlags, OpenMode};

use crate::fs::{SharedPipeTransport, WinFs, WsysFs};
use crate::state::{BORDER_PX, RioCmd, RioState, Window};

r::main!(run);

enum UiEvent {
    Mouse(Mouse),
    Kbd(char),
    Cmd(RioCmd),
}

struct RioApp {
    display: Display,
    screen_id: u32,
    screen_rect: Rectangle,
    ui_font: Font,
    term_font: Font,
    state: Arc<Mutex<RioState>>,
    /// Dedicated mouse channel passed to `menuhit` / sweep loops.
    menu_mouse_ch: Arc<Channel<Mouse>>,
    in_modal: Arc<Mutex<bool>>,
    /// The main event queue, which `modal` drains into the menu channel.
    events: Arc<Channel<UiEvent>>,
    /// Events set aside while a menu or sweep had the mouse, handled next.
    deferred: VecDeque<UiEvent>,
    last_mouse: Mouse,
    drag_sel_win: Option<(u32, usize)>,
    /// Set by the click that raises a window, until its buttons are released.
    swallow_until_up: bool,
    /// The outline a sweep or drag shows: its four edge layers.
    band: Vec<(u32, Rectangle)>,
}

impl RioApp {
    fn redraw_window(&mut self, id: u32) {
        let mut st = self.state.lock();
        let focused = st.focused == Some(id);
        let Some(w) = st.windows.get_mut(&id) else {
            return;
        };
        if w.hidden {
            return;
        }
        let layer_id = w.layer_id;
        let rect = w.rect;
        let border_col = if focused { COL_RIO_ACTIVE } else { COL_RIO_INACTIVE };
        self.display.set_clip(layer_id, false, rect);
        self.display.border(layer_id, rect, BORDER_PX, border_col);
        self.display.set_clip(layer_id, false, rect.inset(BORDER_PX));
        if !w.is_graphical {
            w.frame.ensure_visible(w.frame.len(), &mut self.term_font);
            w.frame.draw(&mut self.display, layer_id, &mut self.term_font);
        }
        drop(st);
        let _ = self.display.flush();
    }

    fn redraw_borders(&mut self) {
        let st = self.state.lock();
        let focused = st.focused;
        for &id in &st.z_order {
            if let Some(w) = st.windows.get(&id)
                && !w.hidden
            {
                let col = if focused == Some(id) {
                    COL_RIO_ACTIVE
                } else {
                    COL_RIO_INACTIVE
                };
                self.display.set_clip(w.layer_id, false, w.rect);
                self.display.border(w.layer_id, w.rect, BORDER_PX, col);
                self.display.set_clip(w.layer_id, false, w.rect.inset(BORDER_PX));
            }
        }
        drop(st);
        let _ = self.display.flush();
    }

    #[allow(clippy::too_many_lines)]
    fn create_window(&mut self, rect: Option<Rectangle>, hide: bool, cmd: Option<String>, wdir: &str) {
        let win_rect = rect.unwrap_or_else(|| {
            let n = i32::try_from(self.state.lock().windows.len()).unwrap_or(0);
            let off = (n % 6) * 28;
            let x0 = (40 + off).min(self.screen_rect.max.x - 240).max(4);
            let y0 = (40 + off).min(self.screen_rect.max.y - 180).max(4);
            let x1 = (x0 + 480).min(self.screen_rect.max.x - 16);
            let y1 = (y0 + 320).min(self.screen_rect.max.y - 16);
            Rectangle::new(x0, y0, x1, y1)
        });
        let win_rect = win_rect.canon().clip(self.screen_rect);
        if win_rect.dx() < 40 || win_rect.dy() < 32 {
            return;
        }

        let id = {
            let mut st = self.state.lock();
            let id = st.next_win_id;
            st.next_win_id += 1;
            id
        };
        let label = cmd
            .as_deref()
            .and_then(|s| s.split_ascii_whitespace().next())
            .map_or_else(|| String::from("rc"), |w| String::from(w.trim_matches('\'')));

        let layer_id = self.display.alloc_layer(self.screen_id, win_rect, COL_WHITE);
        let pub_name = format!("rio.win.{id}");
        // Expose inner rectangle? No, client draws inside `win_rect.inset(BORDER_PX)`
        // or we set the layer's clipr to inner_rect while rio draws the border!
        // Keeping the layer's full rect lets rio draw the border; we name a
        // child/clipped view or clip to inner for child apps. Naming the layer
        // directly matches 9front (apps draw inside their rect, rio repaints border).
        self.display.name_image(layer_id, true, &pub_name);
        let _ = self.display.flush();

        let mut win = Window::new(id, layer_id, win_rect, label, String::from(wdir));
        win.hidden = hide;

        let Ok([client_fd, srv_fd]) = r::pipe() else {
            self.display.free_image(layer_id);
            return;
        };
        let pipe_tx = Arc::new(Mutex::new(srv_fd));
        win.pipe_tx = Some(Arc::clone(&pipe_tx));

        let user = {
            let mut st = self.state.lock();
            st.windows.insert(id, win);
            st.z_order.push(id);
            if !hide {
                st.focused = Some(id);
            }
            st.user.clone()
        };

        if hide {
            self.display.bottom_layers(&[layer_id]);
        } else {
            self.display.top_layers(&[layer_id]);
        }
        self.redraw_borders();
        if !hide {
            self.redraw_window(id);
        }

        // Start per-window 9P2000 server thread.
        let srv_state = Arc::clone(&self.state);
        let end_state = Arc::clone(&self.state);
        let srv_user = user.clone();
        let _ = r::thread::spawn(move || {
            let mut srv = Srv::new(WinFs::new(id, srv_state, srv_user), 32_768);
            let mut tr = SharedPipeTransport {
                rfd: srv_fd,
                wfd: pipe_tx,
            };
            let _ = srv.serve(&mut tr);
            let _ = r::close(srv_fd);
            // Every process that had this window's /dev has exited: the window goes too. Its
            // pid may be reused now, so it is not signalled.
            let mut st = end_state.lock();
            if let Some(w) = st.windows.get_mut(&id) {
                w.pid = None;
            }
            st.send_cmd(RioCmd::DeleteWin(id));
        });

        // Spawn child command in its own private namespace with this window mounted on /dev.
        match r::thread::rfork_proc(F::PROC | F::FDG | F::NAMEG | F::ENVG | F::NOTEG | F::NOWAIT) {
            Ok(0) => {
                let _ = r::close(srv_fd);
                if let (Ok(cdev), Ok(caname)) = (r::cstr(b"/dev"), r::cstr(b"")) {
                    let _ = r::mount(client_fd, None, &cdev, BindFlags::BEFORE, &caname);
                }
                let _ = r::close(client_fd);
                // Redirect stdin/stdout/stderr to this window's /dev/cons.
                if let Ok(ccons) = r::cstr(b"/dev/cons")
                    && let Ok(cfd) = r::open(
                        &ccons,
                        OpenMode {
                            access: Access::ReadWrite,
                            flags: OpenFlags::empty(),
                        },
                    )
                {
                    let _ = r::dup(cfd, Some(0));
                    let _ = r::dup(cfd, Some(1));
                    let _ = r::dup(cfd, Some(2));
                    if cfd > 2 {
                        let _ = r::close(cfd);
                    }
                }
                if !wdir.is_empty()
                    && let Ok(cw) = r::cstr(wdir.as_bytes())
                {
                    let _ = r::chdir(&cw);
                }
                if let Some(cmdline) = cmd {
                    if let (Ok(rc), Ok(cf), Ok(cc)) = (r::cstr(b"/bin/rc"), r::cstr(b"-c"), r::cstr(cmdline.as_bytes()))
                    {
                        let argv = [rc.as_c_str(), cf.as_c_str(), cc.as_c_str()];
                        let _ = r::exec(&rc, &argv);
                    }
                } else if let (Ok(rc), Ok(ci)) = (r::cstr(b"/bin/rc"), r::cstr(b"-i")) {
                    let argv = [rc.as_c_str(), ci.as_c_str()];
                    let _ = r::exec(&rc, &argv);
                }
                r::exits(Some(b"exec failed"));
            }
            Ok(pid) => {
                let _ = r::close(client_fd);
                if let Some(w) = self.state.lock().windows.get_mut(&id) {
                    w.pid = Some(pid);
                }
            }
            Err(_) => {
                let _ = r::close(client_fd);
            }
        }
    }

    fn focus_window(&mut self, id: u32) {
        let layer_id = {
            let mut st = self.state.lock();
            let Some(w) = st.windows.get_mut(&id) else {
                return;
            };
            w.hidden = false;
            let lid = w.layer_id;
            st.z_order.retain(|&x| x != id);
            st.z_order.push(id);
            st.focused = Some(id);
            lid
        };
        self.display.top_layers(&[layer_id]);
        self.redraw_borders();
    }

    fn resize_window(&mut self, id: u32, new_rect: Rectangle) {
        let new_rect = new_rect.canon().clip(self.screen_rect);
        if new_rect.dx() < 40 || new_rect.dy() < 32 {
            return;
        }
        let (old_lid, pub_name) = {
            let st = self.state.lock();
            let Some(w) = st.windows.get(&id) else {
                return;
            };
            (w.layer_id, w.public_name.clone())
        };
        self.display.name_image(old_lid, false, &pub_name);
        self.display.free_image(old_lid);
        let new_lid = self.display.alloc_layer(self.screen_id, new_rect, COL_WHITE);
        self.display.name_image(new_lid, true, &pub_name);
        {
            let mut st = self.state.lock();
            if let Some(w) = st.windows.get_mut(&id) {
                w.layer_id = new_lid;
                w.rect = new_rect;
                w.frame.set_rect(new_rect.inset(BORDER_PX));
                if w.is_graphical {
                    w.push_mouse_event(Mouse {
                        xy: w.last_mouse.xy,
                        buttons: 0,
                        msec: 0,
                        resized: true,
                    });
                }
            }
        }
        self.redraw_window(id);
    }

    fn move_window(&mut self, id: u32, dest: Point) {
        let (lid, cur_r) = {
            let st = self.state.lock();
            let Some(w) = st.windows.get(&id) else {
                return;
            };
            (w.layer_id, w.rect)
        };
        let dx = cur_r.dx();
        let dy = cur_r.dy();
        let x0 = dest.x.clamp(0, (self.screen_rect.max.x - dx).max(0));
        let y0 = dest.y.clamp(0, (self.screen_rect.max.y - dy).max(0));
        let new_r = Rectangle::new(x0, y0, x0 + dx, y0 + dy);
        self.display.set_origin(lid, new_r.min, new_r.min);
        {
            let mut st = self.state.lock();
            if let Some(w) = st.windows.get_mut(&id) {
                w.rect = new_r;
                w.frame.set_rect(new_r.inset(BORDER_PX));
                if w.is_graphical {
                    w.push_mouse_event(Mouse {
                        xy: w.last_mouse.xy,
                        buttons: 0,
                        msec: 0,
                        resized: true,
                    });
                }
            }
        }
        self.redraw_window(id);
    }

    fn hide_window(&mut self, id: u32) {
        let lid = {
            let mut st = self.state.lock();
            let Some(w) = st.windows.get_mut(&id) else {
                return;
            };
            w.hidden = true;
            let lid = w.layer_id;
            if st.focused == Some(id) {
                st.focused = st
                    .z_order
                    .iter()
                    .rev()
                    .copied()
                    .find(|&other| other != id && st.windows.get(&other).is_some_and(|w| !w.hidden));
            }
            lid
        };
        // Move off-screen to hide cleanly while keeping backing store intact.
        self.display
            .set_origin(lid, Point::new(-4096, -4096), Point::new(-4096, -4096));
        self.redraw_borders();
    }

    fn unhide_window(&mut self, id: u32) {
        let (lid, r) = {
            let mut st = self.state.lock();
            let Some(w) = st.windows.get_mut(&id) else {
                return;
            };
            w.hidden = false;
            (w.layer_id, w.rect)
        };
        self.display.set_origin(lid, r.min, r.min);
        self.focus_window(id);
        self.redraw_window(id);
    }

    fn delete_window(&mut self, id: u32) {
        let removed = {
            let mut st = self.state.lock();
            st.z_order.retain(|&x| x != id);
            if st.focused == Some(id) {
                st.focused = st
                    .z_order
                    .iter()
                    .rev()
                    .copied()
                    .find(|&other| st.windows.get(&other).is_some_and(|w| !w.hidden));
            }
            st.windows.remove(&id)
        };
        if let Some(w) = removed {
            // Hang up whatever runs in the window (its own note group).
            if let Some(pid) = w.pid {
                let _ = r::postnote(r::Whom::Group, pid, b"hangup");
            }
            self.display.name_image(w.layer_id, false, &w.public_name);
            self.display.free_image(w.layer_id);
            self.redraw_borders();
        }
    }

    fn handle_cmd(&mut self, cmd: RioCmd) {
        match cmd {
            RioCmd::NewWindow { rect, hide, cmd, wdir } => self.create_window(rect, hide, cmd, &wdir),
            RioCmd::RedrawWin(id) => self.redraw_window(id),
            RioCmd::ResizeWin(id, r) => self.resize_window(id, r),
            RioCmd::MoveWin(id, pt) => self.move_window(id, pt),
            RioCmd::TopWin(id) | RioCmd::FocusWin(id) => self.focus_window(id),
            RioCmd::BottomWin(id) => {
                let lid = {
                    let mut st = self.state.lock();
                    st.z_order.retain(|&x| x != id);
                    st.z_order.insert(0, id);
                    st.windows.get(&id).map(|w| w.layer_id)
                };
                if let Some(lid) = lid {
                    self.display.bottom_layers(&[lid]);
                    self.redraw_borders();
                }
            }
            RioCmd::HideWin(id) => self.hide_window(id),
            RioCmd::UnhideWin(id) => self.unhide_window(id),
            RioCmd::DeleteWin(id) => self.delete_window(id),
            RioCmd::Exit => r::exits(None),
        }
    }

    /// Alt-Tab: raises and focuses the lowest visible window, so repeated
    /// presses walk through every window. The way to change windows with no
    /// working mouse.
    fn cycle_focus(&mut self) {
        let next = {
            let st = self.state.lock();
            st.z_order
                .iter()
                .copied()
                .find(|id| st.windows.get(id).is_some_and(|w| !w.hidden))
        };
        if let Some(id) = next {
            self.focus_window(id);
        }
    }

    fn handle_kbd(&mut self, ch: char) {
        if ch == KALTTAB {
            self.cycle_focus();
            return;
        }
        if draw::is_media_key(ch) {
            // Nothing in the system plays or mixes sound yet; the key is not text.
            return;
        }
        let Some(fid) = self.state.lock().focused else {
            return;
        };
        let needs_redraw = {
            let mut st = self.state.lock();
            let Some(w) = st.windows.get_mut(&fid) else {
                return;
            };
            if w.is_graphical {
                w.push_kbd_event(ch);
                false
            } else if w.raw_mode {
                let mut buf = [0u8; 4];
                let bytes = ch.encode_utf8(&mut buf).as_bytes().to_vec();
                w.push_cons_input(bytes);
                false
            } else {
                match ch {
                    KPGUP | KUP => {
                        w.frame.scroll(-5, &mut self.term_font);
                        true
                    }
                    KPGDOWN | KDOWN => {
                        w.frame.scroll(5, &mut self.term_font);
                        true
                    }
                    KBS => {
                        if w.input_line.pop().is_some() && !w.frame.is_empty() {
                            let end = w.frame.len();
                            w.frame.delete(end - 1, end);
                        }
                        true
                    }
                    KNAK => {
                        let n = w.input_line.chars().count();
                        w.input_line.clear();
                        let end = w.frame.len();
                        w.frame.delete(end.saturating_sub(n), end);
                        true
                    }
                    KEOF => {
                        let line = core::mem::take(&mut w.input_line);
                        w.push_cons_input(line.into_bytes());
                        false
                    }
                    KDEL => {
                        // Interrupt what runs in the window and drop what was typed.
                        w.input_line.clear();
                        if let Some(pid) = w.pid {
                            let _ = r::postnote(r::Whom::Group, pid, b"interrupt");
                        } else {
                            w.push_cons_input(Vec::new());
                        }
                        false
                    }
                    '\n' | '\r' => {
                        w.input_line.push('\n');
                        let line = core::mem::take(&mut w.input_line);
                        let end = w.frame.len();
                        w.frame.insert(end, "\n");
                        let ne = w.frame.len();
                        w.frame.p0 = ne;
                        w.frame.p1 = ne;
                        w.push_cons_input(line.into_bytes());
                        true
                    }
                    other => {
                        w.input_line.push(other);
                        let mut tmp = [0u8; 4];
                        let s = other.encode_utf8(&mut tmp);
                        let end = w.frame.len();
                        w.frame.insert(end, s);
                        let ne = w.frame.len();
                        w.frame.p0 = ne;
                        w.frame.p1 = ne;
                        true
                    }
                }
            }
        };
        if needs_redraw {
            self.redraw_window(fid);
        }
    }

    fn handle_mouse(&mut self, m: Mouse) {
        let prev = self.last_mouse;
        self.last_mouse = m;
        let pressed = m.buttons & !prev.buttons;

        // The click that raised a window is not also the window's: wait for the buttons up.
        if self.swallow_until_up {
            self.swallow_until_up = m.buttons != 0;
            return;
        }

        // Ongoing terminal drag selection.
        if let Some((wid, anchor)) = self.drag_sel_win {
            if m.buttons & 1 != 0 {
                let mut st = self.state.lock();
                if let Some(w) = st.windows.get_mut(&wid) {
                    let cur = w.frame.char_of_pt(m.xy, &mut self.term_font);
                    w.frame.p0 = anchor.min(cur);
                    w.frame.p1 = anchor.max(cur);
                }
                drop(st);
                self.redraw_window(wid);
                return;
            }
            self.drag_sel_win = None;
        }

        let hit = self.state.lock().window_at(m.xy);
        let focused = self.state.lock().focused;

        // Button 3 on desktop background (or unfocused window) -> rio desktop menu!
        if pressed & 4 != 0 && (hit.is_none() || hit != focused) {
            self.run_desktop_menu(m);
            return;
        }

        // Button 1 click on an unfocused window raises & focuses it.
        if let Some(wid) = hit {
            if pressed & 3 != 0 && focused != Some(wid) {
                self.focus_window(wid);
                self.swallow_until_up = true;
                return;
            }
            let (is_graphical, in_inner) = {
                let st = self.state.lock();
                st.windows
                    .get(&wid)
                    .map_or((false, false), |w| (w.is_graphical, m.xy.in_rect(w.inner_rect())))
            };
            if is_graphical {
                let mut st = self.state.lock();
                if let Some(w) = st.windows.get_mut(&wid) {
                    w.push_mouse_event(m);
                }
                return;
            }
            // Built-in terminal window mouse handling:
            if pressed & 4 != 0 && !in_inner {
                self.run_desktop_menu(m);
            } else if pressed & 4 != 0 {
                // B3 inside terminal window -> desktop menu if no selection, or plumb/menu.
                self.run_desktop_menu(m);
            } else if pressed & 2 != 0 {
                self.run_term_b2_menu(wid, m);
            } else if pressed & 1 != 0 && in_inner {
                let pos = {
                    let mut st = self.state.lock();
                    let Some(w) = st.windows.get_mut(&wid) else {
                        return;
                    };
                    let p = w.frame.char_of_pt(m.xy, &mut self.term_font);
                    w.frame.p0 = p;
                    w.frame.p1 = p;
                    p
                };
                self.drag_sel_win = Some((wid, pos));
                self.redraw_window(wid);
            } else if m.buttons & 8 != 0 {
                let mut st = self.state.lock();
                if let Some(w) = st.windows.get_mut(&wid) {
                    w.frame.scroll(-3, &mut self.term_font);
                }
                drop(st);
                self.redraw_window(wid);
            } else if m.buttons & 16 != 0 {
                let mut st = self.state.lock();
                if let Some(w) = st.windows.get_mut(&wid) {
                    w.frame.scroll(3, &mut self.term_font);
                }
                drop(st);
                self.redraw_window(wid);
            }
        }
    }

    /// Runs `f` with the mouse routed to the modal channel, in the order the events arrived.
    fn modal<R>(&mut self, f: impl FnOnce(&mut Self) -> R) -> R {
        {
            // The reader thread routes under this lock, so every event it has already sent
            // is in `events` (drained here, in order) and every later one goes to the modal
            // channel: nothing a menu or sweep needs is left in the main queue.
            let mut routed = self.in_modal.lock();
            *routed = true;
            while let Ok(ev) = self.events.try_recv() {
                match ev {
                    UiEvent::Mouse(m) => {
                        let _ = self.menu_mouse_ch.send(m);
                    }
                    other => self.deferred.push_back(other),
                }
            }
        }
        let r = f(self);
        let mut routed = self.in_modal.lock();
        *routed = false;
        // Whatever the menu did not use is handled in order, after it.
        while let Ok(m) = self.menu_mouse_ch.try_recv() {
            self.deferred.push_back(UiEvent::Mouse(m));
        }
        r
    }

    fn run_desktop_menu(&mut self, initial: Mouse) {
        self.modal(|app| app.desktop_menu(initial));
    }

    fn run_term_b2_menu(&mut self, wid: u32, initial: Mouse) {
        self.modal(|app| app.term_b2_menu(wid, initial));
    }

    /// Visible windows that another window covers some of: 9front lists them in the menu so a
    /// buried window can be brought up.
    fn obscured_windows(&self) -> Vec<(u32, String)> {
        let st = self.state.lock();
        let mut out = Vec::new();
        for (i, &id) in st.z_order.iter().enumerate() {
            let Some(w) = st.windows.get(&id) else { continue };
            if w.hidden {
                continue;
            }
            let covered = st.z_order[i + 1..]
                .iter()
                .filter_map(|o| st.windows.get(o))
                .any(|o| !o.hidden && o.rect.overlaps(w.rect));
            if covered {
                out.push((id, w.label.clone()));
            }
        }
        out
    }

    fn desktop_menu(&mut self, initial: Mouse) {
        const FIXED: usize = 6;
        let mut list: Vec<(u32, String)> = {
            let st = self.state.lock();
            st.windows
                .values()
                .filter(|w| w.hidden)
                .map(|w| (w.id, w.label.clone()))
                .collect()
        };
        list.extend(self.obscured_windows());
        let mut labels: Vec<String> = ["New", "Resize", "Move", "Delete", "Hide", "Exit"]
            .iter()
            .map(|l| String::from(*l))
            .collect();
        for (_, l) in &list {
            labels.push(l.clone());
        }
        let item_refs: Vec<&str> = labels.iter().map(String::as_str).collect();
        let mut menu = Menu::new(&item_refs);
        let mctl = MouseCtl {
            ch: Arc::clone(&self.menu_mouse_ch),
        };
        let choice = menuhit(
            4,
            initial,
            &mctl,
            &mut self.display,
            0,
            self.screen_rect,
            &mut self.ui_font,
            &mut menu,
        );
        match choice {
            Some(0) => {
                if let Some(r) = self.sweep(&mctl) {
                    self.create_window(Some(r), false, None, "/");
                }
            }
            Some(1) => {
                if let Some(wid) = self.pick_window(&mctl, true)
                    && let Some(r) = self.sweep(&mctl)
                {
                    self.resize_window(wid, r);
                    self.focus_window(wid);
                }
            }
            Some(2) => {
                if let Some((wid, press)) = self.pick_window_at(&mctl, false)
                    && let Some(at) = self.drag(&mctl, wid, press)
                {
                    self.move_window(wid, at);
                    self.focus_window(wid);
                }
            }
            Some(3) => {
                if let Some(wid) = self.pick_window(&mctl, true) {
                    self.delete_window(wid);
                }
            }
            Some(4) => {
                if let Some(wid) = self.pick_window(&mctl, true) {
                    self.hide_window(wid);
                }
            }
            Some(5) => {
                if Self::confirm_exit(&mctl) {
                    r::exits(None);
                }
            }
            Some(idx) if idx >= FIXED => {
                if let Some(&(wid, _)) = list.get(idx - FIXED) {
                    self.unhide_window(wid);
                }
            }
            _ => {}
        }
    }

    fn term_b2_menu(&mut self, wid: u32, initial: Mouse) {
        let items = ["cut", "paste", "snarf", "plumb", "send"];
        let mut menu = Menu::new(&items);
        let mctl = MouseCtl {
            ch: Arc::clone(&self.menu_mouse_ch),
        };
        let choice = menuhit(
            2,
            initial,
            &mctl,
            &mut self.display,
            0,
            self.screen_rect,
            &mut self.ui_font,
            &mut menu,
        );
        let mut redraw = false;
        match choice {
            Some(0) => {
                // cut
                let mut st = self.state.lock();
                if let Some(w) = st.windows.get_mut(&wid) {
                    let s = w.frame.selected_text();
                    if !s.is_empty() {
                        let (lo, hi) = (w.frame.p0, w.frame.p1);
                        w.frame.delete(lo, hi);
                        st.snarf = s;
                        redraw = true;
                    }
                }
            }
            Some(1) => {
                // paste
                let mut st = self.state.lock();
                let snarf = st.snarf.clone();
                if !snarf.is_empty()
                    && let Some(w) = st.windows.get_mut(&wid)
                {
                    w.frame.replace_selection(&snarf);
                    w.input_line.push_str(&snarf);
                    redraw = true;
                }
            }
            Some(2) => {
                // snarf
                let mut st = self.state.lock();
                if let Some(w) = st.windows.get(&wid) {
                    let s = w.frame.selected_text();
                    if !s.is_empty() {
                        st.snarf = s;
                    }
                }
            }
            Some(3) => {
                // plumb
                let (sel, wdir) = {
                    let st = self.state.lock();
                    st.windows.get(&wid).map_or((String::new(), String::from("/")), |w| {
                        (w.frame.selected_text(), w.wdir.clone())
                    })
                };
                if !sel.is_empty() {
                    let msg = PlumbMsg::text("rio", "", &wdir, sel.trim());
                    let _ = plumb::send(&msg);
                }
            }
            Some(4) => {
                // send
                let mut st = self.state.lock();
                let snarf = st.snarf.clone();
                if let Some(w) = st.windows.get_mut(&wid) {
                    let mut text = w.frame.selected_text();
                    if text.is_empty() {
                        text = snarf;
                    }
                    if !text.is_empty() {
                        if !text.ends_with('\n') {
                            text.push('\n');
                        }
                        let end = w.frame.len();
                        w.frame.insert(end, &text);
                        w.push_cons_input(text.into_bytes());
                        redraw = true;
                    }
                }
            }
            _ => {}
        }
        if redraw {
            self.redraw_window(wid);
        }
    }

    /// Draws (or moves) a four-sided outline of `r` on the screen, above every window.
    fn draw_band(&mut self, r: Rectangle) {
        let t = BORDER_PX;
        let edges = [
            Rectangle::new(r.min.x, r.min.y, r.min.x + t, r.max.y),
            Rectangle::new(r.min.x + t, r.min.y, r.max.x - t, r.min.y + t),
            Rectangle::new(r.max.x - t, r.min.y, r.max.x, r.max.y),
            Rectangle::new(r.min.x + t, r.max.y - t, r.max.x - t, r.max.y),
        ];
        let same_shape = self.band.len() == 4
            && self
                .band
                .iter()
                .zip(&edges)
                .all(|((_, old), new)| old.dx() == new.dx() && old.dy() == new.dy());
        if same_shape {
            for ((id, old), new) in self.band.iter_mut().zip(&edges) {
                if old.min != new.min {
                    self.display.set_origin(*id, new.min, new.min);
                    *old = *new;
                }
            }
        } else {
            self.clear_band();
            for e in edges {
                if e.dx() > 0 && e.dy() > 0 {
                    let id = self.display.alloc_layer(self.screen_id, e, COL_RIO_ACTIVE);
                    self.band.push((id, e));
                }
            }
        }
        let _ = self.display.flush();
    }

    fn clear_band(&mut self) {
        for (id, _) in self.band.drain(..) {
            self.display.free_image(id);
        }
        let _ = self.display.flush();
    }

    /// Waits for the first button press. `Some(mouse)` if it is button 3 alone, None (after the
    /// buttons are up) if it is anything else.
    fn wait_button3(mctl: &MouseCtl) -> Option<Mouse> {
        let first = loop {
            let m = mctl.ch.recv()?;
            if m.buttons != 0 {
                break m;
            }
        };
        if first.buttons == 4 {
            return Some(first);
        }
        while let Some(m) = mctl.ch.recv() {
            if m.buttons == 0 {
                break;
            }
        }
        None
    }

    /// Sweeps a rectangle with button 3 (crosshair cursor, an outline that follows): `rio.c`
    /// `sweep`. None if cancelled by another button or too small.
    fn sweep(&mut self, mctl: &MouseCtl) -> Option<Rectangle> {
        draw::set_cursor(Some(&cursors::CROSSCURSOR));
        let r = self.sweep_inner(mctl);
        self.clear_band();
        draw::set_cursor(None);
        r
    }

    fn sweep_inner(&mut self, mctl: &MouseCtl) -> Option<Rectangle> {
        let start = Self::wait_button3(mctl)?.xy;
        let mut r = Rectangle::from_pts(start, start);
        let mut cancelled = false;
        while let Some(m) = mctl.ch.recv() {
            if m.buttons == 0 {
                break;
            }
            if m.buttons != 4 {
                cancelled = true;
                continue;
            }
            r = Rectangle::from_pts(start, m.xy).canon().clip(self.screen_rect);
            if r.dx() > 5 && r.dy() > 5 {
                self.draw_band(r);
            }
        }
        (!cancelled && r.dx() >= 48 && r.dy() >= 36).then_some(r)
    }

    /// The window under a button-3 click (sight cursor): `rio.c` `pointto`. With `wait`, the
    /// window is the one under the release, and any other button cancels.
    fn pick_window(&mut self, mctl: &MouseCtl, wait: bool) -> Option<u32> {
        self.pick_window_at(mctl, wait).map(|(id, _)| id)
    }

    /// As [`Self::pick_window`], also giving where the press was.
    fn pick_window_at(&mut self, mctl: &MouseCtl, wait: bool) -> Option<(u32, Point)> {
        draw::set_cursor(Some(&cursors::SIGHTCURSOR));
        let r = self.pick_inner(mctl, wait);
        draw::set_cursor(None);
        r
    }

    fn pick_inner(&mut self, mctl: &MouseCtl, wait: bool) -> Option<(u32, Point)> {
        let press = Self::wait_button3(mctl)?;
        let w = self.state.lock().window_at(press.xy)?;
        if !wait {
            return Some((w, press.xy));
        }
        let mut last = press;
        let mut cancelled = false;
        while let Some(m) = mctl.ch.recv() {
            if m.buttons == 0 {
                break;
            }
            cancelled |= m.buttons != 4;
            last = m;
        }
        (!cancelled && self.state.lock().window_at(last.xy) == Some(w)).then_some((w, press.xy))
    }

    /// Drags window `wid`, grabbed at `press`, with an outline while button 3 is held; returns
    /// the new top-left, or None if cancelled or it did not move: `rio.c` `drag`.
    fn drag(&mut self, mctl: &MouseCtl, wid: u32, press: Point) -> Option<Point> {
        let rect = self.state.lock().windows.get(&wid)?.rect;
        let grab = press.sub_pt(rect.min);
        draw::set_cursor(Some(&cursors::BOXCURSOR));
        self.draw_band(rect);
        let mut at = rect.min;
        let mut cancelled = false;
        while let Some(m) = mctl.ch.recv() {
            if m.buttons == 0 {
                break;
            }
            if m.buttons != 4 {
                cancelled = true;
                continue;
            }
            at = m.xy.sub_pt(grab);
            self.draw_band(Rectangle::new(at.x, at.y, at.x + rect.dx(), at.y + rect.dy()));
        }
        self.clear_band();
        draw::set_cursor(None);
        (!cancelled && at != rect.min).then_some(at)
    }

    /// The skull cursor, until button 3 is pressed and released alone: `confirmexit`.
    fn confirm_exit(mctl: &MouseCtl) -> bool {
        draw::set_cursor(Some(&cursors::SKULL));
        let mut ok = false;
        if Self::wait_button3(mctl).is_some() {
            ok = true;
            while let Some(m) = mctl.ch.recv() {
                if m.buttons == 0 {
                    break;
                }
                ok &= m.buttons == 4;
            }
        }
        draw::set_cursor(None);
        ok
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
    let mut init_script: Option<String> = None;
    while let Some(opt) = opts.next() {
        match opt {
            'i' => {
                let v = opts.arg().ok_or("usage: rio [-i initscript]")?;
                init_script = Some(String::from_utf8_lossy(v).into_owned());
            }
            _ => return Err("usage: rio [-i initscript]"),
        }
    }

    let mut display = Display::open_screen()?;
    let screen_rect = display.rect;
    let screen_id = display.alloc_screen(0, COL_GREY_BG, true);
    let _ = display.flush();

    let ui_font = Font::load_sans(&display, 11)?;
    let term_font = Font::load_mono(&display, 11)?;

    let user = current_user();
    let events: Arc<Channel<UiEvent>> = Arc::new(Channel::unbounded());
    let cmd_ch: Arc<Channel<RioCmd>> = Arc::new(Channel::bounded(64));
    let menu_mouse_ch: Arc<Channel<Mouse>> = Arc::new(Channel::unbounded());
    let in_modal = Arc::new(Mutex::new(false));
    let state = Arc::new(Mutex::new(RioState::new(user.clone(), Arc::clone(&cmd_ch))));

    // Forward RioCmd -> UiEvent.
    {
        let ev_tx = Arc::clone(&events);
        let c_rx = Arc::clone(&cmd_ch);
        r::thread::spawn(move || {
            while let Some(cmd) = c_rx.recv() {
                let _ = ev_tx.send(UiEvent::Cmd(cmd));
            }
        })
        .map_err(|_| "spawn cmd forwarder failed")?;
    }

    // Start /dev/wsys 9P server, post /srv/rio.<pid>, mount on /dev/wsys, set $wsys.
    let [wsys_client, wsys_srv] = r::pipe().map_err(|_| "rio: wsys pipe failed")?;
    let pid = r::getpid().unwrap_or(1);
    let srv_name = format!("rio.{pid}");
    let srv_path = format!("#s/{srv_name}");
    if let Ok(csrv) = r::cstr(srv_path.as_bytes()) {
        let _ = r::remove(&csrv);
        if let Ok(sfd) = r::create(
            &csrv,
            OpenMode {
                access: Access::Write,
                flags: OpenFlags::empty(),
            },
            0o660,
        ) {
            let _ = r::write(sfd, format!("{wsys_client}").as_bytes());
            let _ = r::close(sfd);
        }
    }
    let _ = r::putenv(b"wsys", format!("/srv/{srv_name}").as_bytes());
    // The screen's size, for a start-up script that lays windows out by it.
    let _ = r::putenv(
        b"screenw",
        format!("{}", screen_rect.max.x - screen_rect.min.x).as_bytes(),
    );
    let _ = r::putenv(
        b"screenh",
        format!("{}", screen_rect.max.y - screen_rect.min.y).as_bytes(),
    );

    {
        let wsys_state = Arc::clone(&state);
        let wsys_user = user.clone();
        r::thread::spawn(move || {
            let wfd = Arc::new(Mutex::new(wsys_srv));
            let mut srv = Srv::new(WsysFs::new(wsys_state, wsys_user), 32_768);
            let mut tr = SharedPipeTransport { rfd: wsys_srv, wfd };
            let _ = srv.serve(&mut tr);
            let _ = r::close(wsys_srv);
        })
        .map_err(|_| "spawn wsys server failed")?;
    }

    // Mount /srv/rio.<pid> onto /dev/wsys (requires /dev/wsys? Use /mnt/wsys or bind!).
    // In Plan 9 `wsys` is mounted by opening `$wsys` or mounting at `/mnt/wsys`;
    // also mount at `/mnt/wsys` if it exists.
    if let (Ok(cmnt), Ok(caname)) = (r::cstr(b"/mnt/wsys"), r::cstr(b"")) {
        let _ = r::mount(wsys_client, None, &cmnt, BindFlags::empty(), &caname);
    }
    let _ = r::close(wsys_client);

    // Mouse reader thread -> routes to modal channel when in menu/sweep, else UiEvent.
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
        let modal_tx = Arc::clone(&menu_mouse_ch);
        let modal_flag = Arc::clone(&in_modal);
        let _ = r::thread::spawn(move || {
            let mut buf = [0u8; 64];
            loop {
                match r::read(mfd, &mut buf) {
                    Ok(0) | Err(_) => break,
                    Ok(n) => {
                        if let Some(m) = parse_mouse_msg(&buf[..n]) {
                            // Held across the send: see `RioApp::modal`.
                            let routed = modal_flag.lock();
                            if *routed {
                                let _ = modal_tx.send(m);
                            } else {
                                let _ = ev_tx.send(UiEvent::Mouse(m));
                            }
                            drop(routed);
                        }
                    }
                }
            }
            let _ = r::close(mfd);
        });
    }

    // Keyboard reader thread -> /dev/kbd.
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
                            let _ = ev_tx.send(UiEvent::Kbd(ch));
                        }
                    }
                }
            }
            let _ = r::close(kfd);
        });
    }

    // Launch `-i initscript` if provided.
    if let Some(script) = init_script
        && let Ok(0) = r::thread::rfork_proc(F::PROC | F::FDG | F::NAMEG | F::ENVG | F::NOTEG | F::NOWAIT)
    {
        if let (Ok(rc), Ok(cs)) = (r::cstr(b"/bin/rc"), r::cstr(script.as_bytes())) {
            let script_argv = [rc.as_c_str(), cs.as_c_str()];
            let _ = r::exec(&rc, &script_argv);
        }
        r::exits(Some(b"initscript failed"));
    }

    let mut app = RioApp {
        display,
        screen_id,
        screen_rect,
        ui_font,
        term_font,
        state,
        menu_mouse_ch,
        in_modal,
        events: Arc::clone(&events),
        deferred: VecDeque::new(),
        last_mouse: Mouse::default(),
        drag_sel_win: None,
        band: Vec::new(),
        swallow_until_up: false,
    };

    loop {
        let ev = match app.deferred.pop_front() {
            Some(ev) => ev,
            None => match events.recv() {
                Some(ev) => ev,
                None => break,
            },
        };
        match ev {
            UiEvent::Mouse(m) => app.handle_mouse(m),
            UiEvent::Kbd(ch) => app.handle_kbd(ch),
            UiEvent::Cmd(cmd) => app.handle_cmd(cmd),
        }
    }

    Ok(())
}

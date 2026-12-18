//! Virtual `/mnt/term/dev/{draw,screen,mouse,cursor,kbd}` 9P subtree backed by
//! `lib/memdraw::DrawServer` (ADR 0013) + optional host X11 window sink.

use std::collections::{BTreeMap, VecDeque};
use std::fmt::Write as _;
use std::fs;
use std::path::Path;
use std::sync::{Arc, Mutex};

use abi::{DMDIR, QTDIR, QTFILE, Qid};
use memdraw::{DpiInfo, DrawServer, Rectangle, encode_png};
use ninep::srv::{Result as SrvResult, Stat};

use crate::x11::{X11Event, X11Window};

/// Virtual GUI device node under `/mnt/term/dev`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum GuiNode {
    DevDir,
    Screen,
    Mouse,
    Cursor,
    Kbd,
    DrawDir,
    DrawNew,
    DrawDpi,
    ClientDir(u32),
    ClientCtl(u32),
    ClientData(u32),
    ClientColormap(u32),
    ClientRefresh(u32),
}

impl GuiNode {
    pub(crate) fn is_dir(self) -> bool {
        matches!(self, Self::DevDir | Self::DrawDir | Self::ClientDir(_))
    }

    pub(crate) fn qid(self) -> Qid {
        let path: u64 = 0x8000_0000_0000_0000
            | match self {
                Self::DevDir => 1,
                Self::Screen => 2,
                Self::Mouse => 3,
                Self::Cursor => 4,
                Self::Kbd => 5,
                Self::DrawDir => 6,
                Self::DrawNew => 7,
                Self::DrawDpi => 8,
                Self::ClientDir(id) => (u64::from(id) << 8) | 0x10,
                Self::ClientCtl(id) => (u64::from(id) << 8) | 0x11,
                Self::ClientData(id) => (u64::from(id) << 8) | 0x12,
                Self::ClientColormap(id) => (u64::from(id) << 8) | 0x13,
                Self::ClientRefresh(id) => (u64::from(id) << 8) | 0x14,
            };
        Qid {
            path,
            vers: 0,
            ty: if self.is_dir() { QTDIR } else { QTFILE },
        }
    }

    pub(crate) fn stat(self) -> Stat {
        let (name, mode) = match self {
            Self::DevDir => (String::from("dev"), DMDIR | 0o555),
            Self::Screen => (String::from("screen"), 0o444),
            Self::Mouse => (String::from("mouse"), 0o660),
            Self::Cursor => (String::from("cursor"), 0o660),
            Self::Kbd => (String::from("kbd"), 0o444),
            Self::DrawDir => (String::from("draw"), DMDIR | 0o555),
            Self::DrawNew => (String::from("new"), 0o666),
            Self::DrawDpi => (String::from("dpi"), 0o664),
            Self::ClientDir(id) => (id.to_string(), DMDIR | 0o555),
            Self::ClientCtl(_) => (String::from("ctl"), 0o660),
            Self::ClientData(_) => (String::from("data"), 0o660),
            Self::ClientColormap(_) => (String::from("colormap"), 0o444),
            Self::ClientRefresh(_) => (String::from("refresh"), 0o444),
        };
        Stat {
            qid: self.qid(),
            mode,
            atime: 0,
            mtime: 0,
            length: 0,
            name,
            uid: String::from("host"),
            gid: String::from("host"),
            muid: String::from("host"),
        }
    }
}

/// Shared virtual graphics + input state for an `rterm` GUI/headless session.
pub(crate) struct GuiState {
    pub(crate) server: DrawServer,
    x11: Option<X11Window>,
    x11_events: Arc<Mutex<VecDeque<X11Event>>>,
    mouse_q: VecDeque<String>,
    kbd_q: VecDeque<Vec<u8>>,
    last_mouse: (i32, i32, u32, u64),
    cursor: [u8; 72],
    /// Maps open-handle IDs on `/dev/draw/new` to their allocated client ID.
    new_handles: BTreeMap<u64, u32>,
    /// Tracks open ctl/data handles per client so last close cleans up.
    ctl_refs: BTreeMap<u32, usize>,
}

impl GuiState {
    pub(crate) fn new(width: i32, height: i32, open_x11: bool) -> Result<Self, String> {
        let server = DrawServer::new(width, height, DpiInfo::default());
        let x11_events = Arc::new(Mutex::new(VecDeque::new()));
        let x11 = if open_x11 {
            let w = u16::try_from(width.clamp(64, 8192)).unwrap_or(1024);
            let h = u16::try_from(height.clamp(64, 8192)).unwrap_or(768);
            let mut win = X11Window::open(w, h, Arc::clone(&x11_events))?;
            let _ = win.put_rect(&server.screen, server.screen.r);
            Some(win)
        } else {
            None
        };
        Ok(Self {
            server,
            x11,
            x11_events,
            mouse_q: VecDeque::new(),
            kbd_q: VecDeque::new(),
            last_mouse: (0, 0, 0, 0),
            cursor: [0u8; 72],
            new_handles: BTreeMap::new(),
            ctl_refs: BTreeMap::new(),
        })
    }

    /// Drains any pending events from the X11 reader thread into mouse/kbd/screen state.
    pub(crate) fn pump_x11(&mut self) {
        let drained: Vec<X11Event> = {
            let mut q = self.x11_events.lock().unwrap();
            q.drain(..).collect()
        };
        for ev in drained {
            match ev {
                X11Event::Expose => {
                    if let Some(win) = self.x11.as_mut() {
                        let _ = win.put_rect(&self.server.screen, self.server.screen.r);
                    }
                }
                X11Event::Resize { width, height } => {
                    self.server.resize(width, height);
                    if let Some(win) = self.x11.as_mut() {
                        win.update_size(width, height);
                        let _ = win.put_rect(&self.server.screen, self.server.screen.r);
                    }
                    let (x, y, b, ms) = self.last_mouse;
                    self.mouse_q.push_back(format!("r{x:11} {y:11} {b:11} {ms:11} "));
                }
                X11Event::Mouse { x, y, buttons, msec } => {
                    self.last_mouse = (x, y, buttons, msec);
                    self.mouse_q
                        .push_back(format!("m{x:11} {y:11} {buttons:11} {msec:11} "));
                }
                X11Event::Key { ch } => {
                    let mut pkt = Vec::with_capacity(6);
                    pkt.push(b'c');
                    let mut u = [0u8; 4];
                    pkt.extend_from_slice(ch.encode_utf8(&mut u).as_bytes());
                    pkt.push(0);
                    self.kbd_q.push_back(pkt);
                }
            }
        }
    }

    /// Encodes the current framebuffer as PNG and writes it to `path`.
    pub(crate) fn save_png(&self, path: &Path) -> Result<(), String> {
        let png = encode_png(&self.server.screen);
        if let Some(parent) = path.parent()
            && !parent.as_os_str().is_empty()
        {
            fs::create_dir_all(parent).map_err(|e| format!("create {}: {e}", parent.display()))?;
        }
        fs::write(path, png).map_err(|e| format!("write {}: {e}", path.display()))
    }

    pub(crate) fn walk(&self, dir: GuiNode, name: &str) -> SrvResult<Option<GuiNode>> {
        if name == "." {
            return Ok(Some(dir));
        }
        if name == ".." {
            return Ok(match dir {
                GuiNode::DevDir => None, // caller returns to HostFs root
                GuiNode::ClientDir(_) => Some(GuiNode::DrawDir),
                _ => Some(GuiNode::DevDir),
            });
        }
        match dir {
            GuiNode::DevDir => match name {
                "draw" => Ok(Some(GuiNode::DrawDir)),
                "screen" => Ok(Some(GuiNode::Screen)),
                "mouse" => Ok(Some(GuiNode::Mouse)),
                "cursor" => Ok(Some(GuiNode::Cursor)),
                "kbd" => Ok(Some(GuiNode::Kbd)),
                _ => Err("file does not exist".into()),
            },
            GuiNode::DrawDir => match name {
                "new" => Ok(Some(GuiNode::DrawNew)),
                "dpi" => Ok(Some(GuiNode::DrawDpi)),
                other => {
                    let id: u32 = other.parse().map_err(|_| "file does not exist")?;
                    if self.server.has_client(id) {
                        Ok(Some(GuiNode::ClientDir(id)))
                    } else {
                        Err("file does not exist".into())
                    }
                }
            },
            GuiNode::ClientDir(id) => match name {
                "ctl" => Ok(Some(GuiNode::ClientCtl(id))),
                "data" => Ok(Some(GuiNode::ClientData(id))),
                "colormap" => Ok(Some(GuiNode::ClientColormap(id))),
                "refresh" => Ok(Some(GuiNode::ClientRefresh(id))),
                _ => Err("file does not exist".into()),
            },
            _ => Err("not a directory".into()),
        }
    }

    pub(crate) fn dirents(&self, dir: GuiNode) -> Vec<Stat> {
        match dir {
            GuiNode::DevDir => vec![
                GuiNode::Cursor.stat(),
                GuiNode::DrawDir.stat(),
                GuiNode::Kbd.stat(),
                GuiNode::Mouse.stat(),
                GuiNode::Screen.stat(),
            ],
            GuiNode::DrawDir => {
                let mut v = vec![GuiNode::DrawDpi.stat(), GuiNode::DrawNew.stat()];
                for id in self.server.client_ids() {
                    v.push(GuiNode::ClientDir(id).stat());
                }
                v
            }
            GuiNode::ClientDir(id) => vec![
                GuiNode::ClientColormap(id).stat(),
                GuiNode::ClientCtl(id).stat(),
                GuiNode::ClientData(id).stat(),
                GuiNode::ClientRefresh(id).stat(),
            ],
            _ => Vec::new(),
        }
    }

    pub(crate) fn open(&mut self, node: GuiNode, handle: u64) -> SrvResult<()> {
        match node {
            GuiNode::DrawNew => {
                let (cid, _) = self.server.new_client();
                self.new_handles.insert(handle, cid);
                *self.ctl_refs.entry(cid).or_insert(0) += 1;
            }
            GuiNode::ClientCtl(id) | GuiNode::ClientData(id) => {
                if !self.server.has_client(id) {
                    return Err("draw client gone".into());
                }
                *self.ctl_refs.entry(id).or_insert(0) += 1;
            }
            _ => {}
        }
        Ok(())
    }

    pub(crate) fn clunk(&mut self, node: GuiNode, handle: u64) {
        let maybe_cid = match node {
            GuiNode::DrawNew => self.new_handles.remove(&handle),
            GuiNode::ClientCtl(id) | GuiNode::ClientData(id) => Some(id),
            _ => None,
        };
        if let Some(cid) = maybe_cid
            && let Some(cnt) = self.ctl_refs.get_mut(&cid)
        {
            *cnt = cnt.saturating_sub(1);
            if *cnt == 0 {
                self.ctl_refs.remove(&cid);
                if let Some(dirty) = self.server.close_client(cid) {
                    self.flush_x11(dirty);
                }
            }
        }
    }

    pub(crate) fn read(&mut self, node: GuiNode, handle: u64, offset: u64, buf: &mut [u8]) -> SrvResult<usize> {
        self.pump_x11();
        match node {
            GuiNode::DrawNew => {
                let Some(&cid) = self.new_handles.get(&handle) else {
                    return Err("bad draw/new handle".into());
                };
                let info = self.server.ctl_info(cid).ok_or("draw client gone")?;
                let text = info.format();
                let bytes = text.as_bytes();
                let n = bytes.len().min(buf.len());
                buf[..n].copy_from_slice(&bytes[..n]);
                Ok(n)
            }
            GuiNode::DrawDpi => {
                let text = self.server.dpi.format();
                Ok(copy_slice(text.as_bytes(), offset, buf))
            }
            GuiNode::ClientCtl(id) => {
                let info = self.server.ctl_info(id).ok_or("draw client gone")?;
                let text = info.format();
                let bytes = text.as_bytes();
                let n = bytes.len().min(buf.len());
                buf[..n].copy_from_slice(&bytes[..n]);
                Ok(n)
            }
            GuiNode::ClientData(id) => {
                let reply = self.server.take_reply(id);
                let n = reply.len().min(buf.len());
                buf[..n].copy_from_slice(&reply[..n]);
                Ok(n)
            }
            GuiNode::ClientColormap(_) => {
                let mut cm = String::new();
                for i in 0..256u32 {
                    let _ = writeln!(cm, "{i:3} {i:3} {i:3} {i:3}");
                }
                Ok(copy_slice(cm.as_bytes(), offset, buf))
            }
            GuiNode::ClientRefresh(id) => {
                let mut out = Vec::new();
                while let Some((img_id, r)) = self.server.pop_refresh(id) {
                    out.extend_from_slice(&img_id.to_le_bytes());
                    out.extend_from_slice(&r.min.x.to_le_bytes());
                    out.extend_from_slice(&r.min.y.to_le_bytes());
                    out.extend_from_slice(&r.max.x.to_le_bytes());
                    out.extend_from_slice(&r.max.y.to_le_bytes());
                }
                let n = out.len().min(buf.len());
                buf[..n].copy_from_slice(&out[..n]);
                Ok(n)
            }
            GuiNode::Screen => {
                let snap = format_screen_snapshot(&self.server);
                Ok(copy_slice(&snap, offset, buf))
            }
            GuiNode::Mouse => {
                let msg = self.mouse_q.pop_front().unwrap_or_else(|| {
                    let (x, y, b, ms) = self.last_mouse;
                    format!("m{x:11} {y:11} {b:11} {ms:11} ")
                });
                let bytes = msg.as_bytes();
                let n = bytes.len().min(buf.len());
                buf[..n].copy_from_slice(&bytes[..n]);
                Ok(n)
            }
            GuiNode::Cursor => Ok(copy_slice(&self.cursor, offset, buf)),
            GuiNode::Kbd => {
                if let Some(pkt) = self.kbd_q.pop_front() {
                    let n = pkt.len().min(buf.len());
                    buf[..n].copy_from_slice(&pkt[..n]);
                    Ok(n)
                } else {
                    Ok(0)
                }
            }
            GuiNode::DevDir | GuiNode::DrawDir | GuiNode::ClientDir(_) => Err("is a directory".into()),
        }
    }

    pub(crate) fn write(&mut self, node: GuiNode, handle: u64, data: &[u8]) -> SrvResult<usize> {
        match node {
            GuiNode::DrawDpi => {
                let s = std::str::from_utf8(data).map_err(|_| "bad utf8")?;
                if let Some(dpi) = DpiInfo::parse(s) {
                    self.server.dpi = dpi;
                }
                Ok(data.len())
            }
            GuiNode::DrawNew => {
                let Some(&id) = self.new_handles.get(&handle) else {
                    return Err("bad draw/new handle".into());
                };
                if data.len() >= 4 {
                    let img_id = u32::from_le_bytes([data[0], data[1], data[2], data[3]]);
                    let _ = self.server.set_current_image(id, img_id);
                }
                Ok(data.len())
            }
            GuiNode::ClientCtl(id) => {
                if data.len() >= 4 {
                    let img_id = u32::from_le_bytes([data[0], data[1], data[2], data[3]]);
                    let _ = self.server.set_current_image(id, img_id);
                }
                Ok(data.len())
            }
            GuiNode::ClientData(id) => {
                let dirty = self.server.exec_data(id, data).map_err(|_| "draw command error")?;
                if let Some(r) = dirty {
                    self.flush_x11(r);
                }
                Ok(data.len())
            }
            GuiNode::Cursor => {
                if data.is_empty() {
                    self.cursor = [0u8; 72];
                } else {
                    let n = data.len().min(72);
                    self.cursor[..n].copy_from_slice(&data[..n]);
                }
                Ok(data.len())
            }
            GuiNode::Mouse => {
                if let Ok(s) = std::str::from_utf8(data) {
                    let mut it = s.split_ascii_whitespace();
                    if it.next() == Some("m")
                        && let (Some(xs), Some(ys)) = (it.next(), it.next())
                        && let (Ok(x), Ok(y)) = (xs.parse::<i32>(), ys.parse::<i32>())
                    {
                        self.last_mouse.0 = x;
                        self.last_mouse.1 = y;
                    }
                }
                Ok(data.len())
            }
            _ => Err("permission denied".into()),
        }
    }

    fn flush_x11(&mut self, rect: Rectangle) {
        if let Some(win) = self.x11.as_mut() {
            let _ = win.put_rect(&self.server.screen, rect);
        }
    }
}

fn copy_slice(src: &[u8], offset: u64, dst: &mut [u8]) -> usize {
    let off = usize::try_from(offset).unwrap_or(usize::MAX);
    if off >= src.len() {
        return 0;
    }
    let rem = &src[off..];
    let n = rem.len().min(dst.len());
    dst[..n].copy_from_slice(&rem[..n]);
    n
}

fn format_screen_snapshot(server: &DrawServer) -> Vec<u8> {
    let img = &server.screen;
    let hdr = format!(
        "{:>11} {:>11} {:>11} {:>11} {:>11} ",
        img.chan.to_plan9_str(),
        img.r.min.x,
        img.r.min.y,
        img.r.max.x,
        img.r.max.y,
    );
    let mut raw = vec![0u8; img.width * img.height * 4];
    let n = img.unload(img.r, &mut raw).unwrap_or(0);
    let mut out = Vec::with_capacity(hdr.len() + n);
    out.extend_from_slice(hdr.as_bytes());
    out.extend_from_slice(&raw[..n]);
    out
}

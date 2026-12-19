//! 9P2000 file servers for `rio`:
//! 1. `WinFs`: per-window `/dev` overlay (`cons`, `consctl`, `kbd`, `mouse`,
//!    `cursor`, `wctl`, `winname`, `winid`, `label`, `text`, `snarf`, `wdir`).
//! 2. `WsysFs`: global `/dev/wsys` tree (`wctl` + `<id>/{label,wctl,winid,winname,wdir,text,snarf}`).

use alloc::format;
use alloc::string::String;
use alloc::sync::Arc;
use alloc::vec::Vec;

use abi::{DMDIR, QTDIR, QTFILE, Qid};
use draw::{Point, Rectangle, set_cursor, warp_mouse};
use ninep::srv::{Fs, ReadStatus, Result as SrvResult, Stat, Transport};
use r::Fd;
use r::thread::Mutex;

use crate::state::{RioCmd, RioState};

/// Shared-fd transport so background UI events can write deferred `Rread`
/// replies onto the same pipe without racing `Srv::serve`'s writes.
pub(crate) struct SharedPipeTransport {
    pub(crate) rfd: Fd,
    pub(crate) wfd: Arc<Mutex<Fd>>,
}

impl Transport for SharedPipeTransport {
    fn read(&mut self, buf: &mut [u8]) -> SrvResult<usize> {
        r::read(self.rfd, buf).map_err(|_| "rio 9p read eof".into())
    }

    fn write(&mut self, buf: &[u8]) -> SrvResult<usize> {
        let fd = self.wfd.lock();
        r::write(*fd, buf).map_err(|_| "rio 9p write error".into())
    }
}

// ---------------------------------------------------------------------------
// Per-window `/dev` 9P2000 server
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum WinNode {
    Root,
    Cons,
    ConsCtl,
    Kbd,
    Mouse,
    Cursor,
    Wctl,
    WinName,
    WinId,
    Label,
    Text,
    Snarf,
    Wdir,
}

const WIN_FILES: &[(&str, WinNode, u32)] = &[
    ("cons", WinNode::Cons, 0o660),
    ("consctl", WinNode::ConsCtl, 0o220),
    ("cursor", WinNode::Cursor, 0o660),
    ("kbd", WinNode::Kbd, 0o444),
    ("label", WinNode::Label, 0o660),
    ("mouse", WinNode::Mouse, 0o660),
    ("snarf", WinNode::Snarf, 0o660),
    ("text", WinNode::Text, 0o444),
    ("wctl", WinNode::Wctl, 0o660),
    ("wdir", WinNode::Wdir, 0o660),
    ("winid", WinNode::WinId, 0o444),
    ("winname", WinNode::WinName, 0o444),
];

pub(crate) struct WinFs {
    win_id: u32,
    state: Arc<Mutex<RioState>>,
    user: String,
}

impl WinFs {
    pub(crate) fn new(win_id: u32, state: Arc<Mutex<RioState>>, user: String) -> Self {
        Self { win_id, state, user }
    }

    fn qid_for(win_id: u32, node: WinNode) -> Qid {
        let k = node as u64;
        Qid {
            path: (u64::from(win_id) << 8) | k,
            vers: 0,
            ty: if node == WinNode::Root { QTDIR } else { QTFILE },
        }
    }

    fn stat_for(&self, node: WinNode) -> Stat {
        let (name, mode) = match node {
            WinNode::Root => ("/", DMDIR | 0o555),
            other => WIN_FILES
                .iter()
                .find(|(_, n, _)| *n == other)
                .map_or(("?", 0o444), |(nm, _, m)| (*nm, *m)),
        };
        Stat {
            qid: Self::qid_for(self.win_id, node),
            mode,
            atime: 0,
            mtime: 0,
            length: 0,
            name: String::from(name),
            uid: self.user.clone(),
            gid: self.user.clone(),
            muid: self.user.clone(),
        }
    }
}

impl Fs for WinFs {
    type File = WinNode;

    fn attach(&mut self, _uname: &str, _aname: &str) -> SrvResult<Self::File> {
        Ok(WinNode::Root)
    }

    fn qid(&self, f: &Self::File) -> Qid {
        Self::qid_for(self.win_id, *f)
    }

    fn walk(&mut self, dir: &Self::File, name: &str, _uname: &str) -> SrvResult<Self::File> {
        if *dir != WinNode::Root {
            return Err("not a directory".into());
        }
        if name == ".." {
            return Ok(WinNode::Root);
        }
        WIN_FILES
            .iter()
            .find(|(nm, _, _)| *nm == name)
            .map(|(_, node, _)| *node)
            .ok_or_else(|| "file does not exist".into())
    }

    fn open(&mut self, f: &Self::File, mode: u8, _uname: &str) -> SrvResult<()> {
        let mut st = self.state.lock();
        if *f == WinNode::Snarf && (mode & ninep::OTRUNC != 0) {
            st.snarf.clear();
        }
        if matches!(f, WinNode::Mouse | WinNode::WinName)
            && let Some(w) = st.windows.get_mut(&self.win_id)
        {
            w.is_graphical = true;
        }
        Ok(())
    }

    fn clunk(&mut self, f: &Self::File, _mode: Option<u8>) {
        if *f == WinNode::ConsCtl {
            let mut st = self.state.lock();
            if let Some(w) = st.windows.get_mut(&self.win_id) {
                w.raw_mode = false;
            }
        }
    }

    fn read(&mut self, f: &Self::File, offset: u64, buf: &mut [u8]) -> SrvResult<usize> {
        let st = self.state.lock();
        let w = st.windows.get(&self.win_id).ok_or("window deleted")?;
        let text = match f {
            WinNode::WinName => w.public_name.clone(),
            WinNode::WinId => format!("{:>11} ", w.id),
            WinNode::Label => w.label.clone(),
            WinNode::Wdir => w.wdir.clone(),
            WinNode::Text => w.frame.text(),
            WinNode::Snarf => st.snarf.clone(),
            WinNode::Wctl => w.wctl_status(st.focused == Some(self.win_id)),
            _ => return Ok(0),
        };
        Ok(slice_at(text.as_bytes(), offset, buf))
    }

    fn read_async(&mut self, tag: u16, f: &Self::File, offset: u64, buf: &mut [u8]) -> SrvResult<ReadStatus> {
        match f {
            WinNode::Cons => {
                let mut st = self.state.lock();
                let w = st.windows.get_mut(&self.win_id).ok_or("window deleted")?;
                if let Some(bytes) = w.cons_q.pop_front() {
                    let n = bytes.len().min(buf.len());
                    buf[..n].copy_from_slice(&bytes[..n]);
                    Ok(ReadStatus::Ready(n))
                } else {
                    w.cons_waiters.push_back((tag, buf.len()));
                    Ok(ReadStatus::Pending)
                }
            }
            WinNode::Kbd => {
                let mut st = self.state.lock();
                let w = st.windows.get_mut(&self.win_id).ok_or("window deleted")?;
                if let Some(bytes) = w.kbd_q.pop_front() {
                    let n = bytes.len().min(buf.len());
                    buf[..n].copy_from_slice(&bytes[..n]);
                    Ok(ReadStatus::Ready(n))
                } else {
                    w.kbd_waiters.push_back((tag, buf.len()));
                    Ok(ReadStatus::Pending)
                }
            }
            WinNode::Mouse => {
                let mut st = self.state.lock();
                let w = st.windows.get_mut(&self.win_id).ok_or("window deleted")?;
                if let Some(bytes) = w.mouse_q.pop_front() {
                    let n = bytes.len().min(buf.len());
                    buf[..n].copy_from_slice(&bytes[..n]);
                    Ok(ReadStatus::Ready(n))
                } else {
                    w.mouse_waiters.push_back((tag, buf.len()));
                    Ok(ReadStatus::Pending)
                }
            }
            _ => Ok(ReadStatus::Ready(self.read(f, offset, buf)?)),
        }
    }

    fn flush_tag(&mut self, oldtag: u16) {
        let mut st = self.state.lock();
        if let Some(w) = st.windows.get_mut(&self.win_id) {
            w.cons_waiters.retain(|&(t, _)| t != oldtag);
            w.kbd_waiters.retain(|&(t, _)| t != oldtag);
            w.mouse_waiters.retain(|&(t, _)| t != oldtag);
        }
    }

    fn dirent(&mut self, dir: &Self::File, index: usize) -> Option<Stat> {
        if *dir != WinNode::Root {
            return None;
        }
        let (_, node, _) = WIN_FILES.get(index)?;
        Some(self.stat_for(*node))
    }

    fn write(&mut self, f: &Self::File, offset: u64, data: &[u8], _uname: &str) -> SrvResult<usize> {
        match f {
            WinNode::Cons => {
                let s = String::from_utf8_lossy(data);
                let mut st = self.state.lock();
                if let Some(w) = st.windows.get_mut(&self.win_id) {
                    let end = w.frame.len();
                    w.frame.insert(end, &s);
                    let new_end = w.frame.len();
                    w.frame.p0 = new_end;
                    w.frame.p1 = new_end;
                    // Trim very old scrollback (>32 KiB) so memory stays bounded.
                    if w.frame.len() > 32_768 {
                        let excess = w.frame.len() - 24_576;
                        w.frame.delete(0, excess);
                    }
                    st.send_cmd(RioCmd::RedrawWin(self.win_id));
                }
                Ok(data.len())
            }
            WinNode::ConsCtl => {
                let text = core::str::from_utf8(data).unwrap_or("");
                let mut st = self.state.lock();
                if let Some(w) = st.windows.get_mut(&self.win_id) {
                    for word in text.split_ascii_whitespace() {
                        match word {
                            "rawon" => w.raw_mode = true,
                            "rawoff" => w.raw_mode = false,
                            _ => {}
                        }
                    }
                }
                Ok(data.len())
            }
            WinNode::Label => {
                let s = String::from_utf8_lossy(data);
                let mut st = self.state.lock();
                if let Some(w) = st.windows.get_mut(&self.win_id) {
                    w.label = String::from(s.trim_end_matches('\n'));
                }
                Ok(data.len())
            }
            WinNode::Wdir => {
                let s = String::from_utf8_lossy(data);
                let mut st = self.state.lock();
                if let Some(w) = st.windows.get_mut(&self.win_id) {
                    w.wdir = String::from(s.trim());
                }
                Ok(data.len())
            }
            WinNode::Snarf => {
                let s = String::from_utf8_lossy(data);
                let mut st = self.state.lock();
                if offset == 0 {
                    st.snarf.clear();
                }
                st.snarf.push_str(&s);
                Ok(data.len())
            }
            WinNode::Mouse => {
                if let Ok(s) = core::str::from_utf8(data) {
                    let rest = s.trim().strip_prefix('m').unwrap_or(s.trim());
                    let mut it = rest.split_ascii_whitespace();
                    if let (Some(Ok(x)), Some(Ok(y))) =
                        (it.next().map(str::parse::<i32>), it.next().map(str::parse::<i32>))
                    {
                        warp_mouse(Point::new(x, y));
                    }
                }
                Ok(data.len())
            }
            WinNode::Cursor => {
                if data.is_empty() {
                    set_cursor(None);
                } else if data.len() >= 72 {
                    let mut c = [0u8; 72];
                    c.copy_from_slice(&data[..72]);
                    set_cursor(Some(&c));
                }
                Ok(data.len())
            }
            WinNode::Wctl => {
                let text = core::str::from_utf8(data).map_err(|_| "bad wctl utf8")?;
                let st = self.state.lock();
                dispatch_wctl(&st, Some(self.win_id), text)?;
                Ok(data.len())
            }
            _ => Err("permission denied".into()),
        }
    }

    fn stat(&mut self, f: &Self::File) -> SrvResult<Stat> {
        Ok(self.stat_for(*f))
    }
}

// ---------------------------------------------------------------------------
// Global `/dev/wsys` 9P2000 server (for `window`, `winwatch`, scripting)
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum WsysNode {
    Root,
    Wctl,
    Snarf,
    WinDir(u32),
    WinFile(u32, WinNode),
}

pub(crate) struct WsysFs {
    state: Arc<Mutex<RioState>>,
    user: String,
}

impl WsysFs {
    pub(crate) fn new(state: Arc<Mutex<RioState>>, user: String) -> Self {
        Self { state, user }
    }

    fn qid_for(node: &WsysNode) -> Qid {
        match *node {
            WsysNode::Root => Qid {
                path: 1,
                vers: 0,
                ty: QTDIR,
            },
            WsysNode::Wctl => Qid {
                path: 2,
                vers: 0,
                ty: QTFILE,
            },
            WsysNode::Snarf => Qid {
                path: 3,
                vers: 0,
                ty: QTFILE,
            },
            WsysNode::WinDir(id) => Qid {
                path: (u64::from(id) << 16) | 1,
                vers: 0,
                ty: QTDIR,
            },
            WsysNode::WinFile(id, wn) => Qid {
                path: (u64::from(id) << 16) | (wn as u64 + 2),
                vers: 0,
                ty: QTFILE,
            },
        }
    }

    fn stat_for(&self, node: &WsysNode) -> Stat {
        let (name, mode) = match *node {
            WsysNode::Root => (String::from("/"), DMDIR | 0o555),
            WsysNode::Wctl => (String::from("wctl"), 0o660),
            WsysNode::Snarf => (String::from("snarf"), 0o660),
            WsysNode::WinDir(id) => (format!("{id}"), DMDIR | 0o555),
            WsysNode::WinFile(_, wn) => {
                let (nm, m) = WIN_FILES
                    .iter()
                    .find(|(_, n, _)| *n == wn)
                    .map_or(("?", 0o444), |(nm, _, m)| (*nm, *m));
                (String::from(nm), m)
            }
        };
        Stat {
            qid: Self::qid_for(node),
            mode,
            atime: 0,
            mtime: 0,
            length: 0,
            name,
            uid: self.user.clone(),
            gid: self.user.clone(),
            muid: self.user.clone(),
        }
    }
}

impl Fs for WsysFs {
    type File = WsysNode;

    fn attach(&mut self, _uname: &str, _aname: &str) -> SrvResult<Self::File> {
        Ok(WsysNode::Root)
    }

    fn qid(&self, f: &Self::File) -> Qid {
        Self::qid_for(f)
    }

    fn walk(&mut self, dir: &Self::File, name: &str, _uname: &str) -> SrvResult<Self::File> {
        if name == ".." {
            return Ok(WsysNode::Root);
        }
        match *dir {
            WsysNode::Root => match name {
                "wctl" => Ok(WsysNode::Wctl),
                "snarf" => Ok(WsysNode::Snarf),
                other => {
                    let id: u32 = other.parse().map_err(|_| "file does not exist")?;
                    let st = self.state.lock();
                    if st.windows.contains_key(&id) {
                        Ok(WsysNode::WinDir(id))
                    } else {
                        Err("file does not exist".into())
                    }
                }
            },
            WsysNode::WinDir(id) => WIN_FILES
                .iter()
                .find(|(nm, _, _)| *nm == name)
                .map(|(_, wn, _)| WsysNode::WinFile(id, *wn))
                .ok_or_else(|| "file does not exist".into()),
            _ => Err("not a directory".into()),
        }
    }

    fn open(&mut self, f: &Self::File, mode: u8, _uname: &str) -> SrvResult<()> {
        if *f == WsysNode::Snarf && (mode & ninep::OTRUNC != 0) {
            self.state.lock().snarf.clear();
        }
        Ok(())
    }

    fn read(&mut self, f: &Self::File, offset: u64, buf: &mut [u8]) -> SrvResult<usize> {
        let st = self.state.lock();
        let text = match *f {
            WsysNode::Snarf => st.snarf.clone(),
            WsysNode::WinFile(id, wn) => {
                let w = st.windows.get(&id).ok_or("window deleted")?;
                match wn {
                    WinNode::Label => w.label.clone(),
                    WinNode::WinId => format!("{:>11} ", w.id),
                    WinNode::WinName => w.public_name.clone(),
                    WinNode::Wdir => w.wdir.clone(),
                    WinNode::Text => w.frame.text(),
                    WinNode::Wctl => w.wctl_status(st.focused == Some(id)),
                    WinNode::Snarf => st.snarf.clone(),
                    _ => String::new(),
                }
            }
            _ => String::new(),
        };
        Ok(slice_at(text.as_bytes(), offset, buf))
    }

    fn dirent(&mut self, dir: &Self::File, index: usize) -> Option<Stat> {
        match *dir {
            WsysNode::Root => match index {
                0 => Some(self.stat_for(&WsysNode::Snarf)),
                1 => Some(self.stat_for(&WsysNode::Wctl)),
                n => {
                    let st = self.state.lock();
                    let id = *st.windows.keys().nth(n - 2)?;
                    Some(self.stat_for(&WsysNode::WinDir(id)))
                }
            },
            WsysNode::WinDir(id) => {
                let (_, wn, _) = WIN_FILES.get(index)?;
                Some(self.stat_for(&WsysNode::WinFile(id, *wn)))
            }
            _ => None,
        }
    }

    fn write(&mut self, f: &Self::File, offset: u64, data: &[u8], _uname: &str) -> SrvResult<usize> {
        match *f {
            WsysNode::Snarf => {
                let s = String::from_utf8_lossy(data);
                let mut st = self.state.lock();
                if offset == 0 {
                    st.snarf.clear();
                }
                st.snarf.push_str(&s);
                Ok(data.len())
            }
            WsysNode::Wctl => {
                let text = core::str::from_utf8(data).map_err(|_| "bad wctl utf8")?;
                let st = self.state.lock();
                dispatch_wctl(&st, None, text)?;
                Ok(data.len())
            }
            WsysNode::WinFile(id, WinNode::Wctl) => {
                let text = core::str::from_utf8(data).map_err(|_| "bad wctl utf8")?;
                let st = self.state.lock();
                dispatch_wctl(&st, Some(id), text)?;
                Ok(data.len())
            }
            WsysNode::WinFile(id, WinNode::Label) => {
                let s = String::from_utf8_lossy(data);
                let mut st = self.state.lock();
                if let Some(w) = st.windows.get_mut(&id) {
                    w.label = String::from(s.trim_end_matches('\n'));
                }
                Ok(data.len())
            }
            _ => Err("permission denied".into()),
        }
    }

    fn stat(&mut self, f: &Self::File) -> SrvResult<Stat> {
        Ok(self.stat_for(f))
    }
}

/// Parses Plan 9 `wctl` commands (`new`, `resize`, `move`, `top`, `bottom`,
/// `hide`, `unhide`, `current`, `delete`) and sends [`RioCmd`] to the UI loop.
#[allow(clippy::too_many_lines)]
fn dispatch_wctl(st: &RioState, win_id: Option<u32>, text: &str) -> SrvResult<()> {
    let owned = tokenize(text);
    let toks: Vec<&str> = owned.iter().map(String::as_str).collect();
    if toks.is_empty() {
        return Ok(());
    }
    match toks[0] {
        "new" => {
            let mut rect: Option<Rectangle> = None;
            let mut hide = false;
            let mut wdir = String::from("/");
            let mut i = 1usize;
            while i < toks.len() {
                match toks[i] {
                    "-r" if i + 4 < toks.len() => {
                        let x0 = toks[i + 1].parse().map_err(|_| "bad -r")?;
                        let y0 = toks[i + 2].parse().map_err(|_| "bad -r")?;
                        let x1 = toks[i + 3].parse().map_err(|_| "bad -r")?;
                        let y1 = toks[i + 4].parse().map_err(|_| "bad -r")?;
                        rect = Some(Rectangle::new(x0, y0, x1, y1).canon());
                        i += 5;
                    }
                    "-dx" if i + 1 < toks.len() => {
                        let dx: i32 = toks[i + 1].parse().map_err(|_| "bad -dx")?;
                        let base = rect.unwrap_or_else(|| Rectangle::new(40, 40, 40 + dx, 340));
                        rect = Some(Rectangle::new(base.min.x, base.min.y, base.min.x + dx, base.max.y));
                        i += 2;
                    }
                    "-dy" if i + 1 < toks.len() => {
                        let dy: i32 = toks[i + 1].parse().map_err(|_| "bad -dy")?;
                        let base = rect.unwrap_or_else(|| Rectangle::new(40, 40, 440, 40 + dy));
                        rect = Some(Rectangle::new(base.min.x, base.min.y, base.max.x, base.min.y + dy));
                        i += 2;
                    }
                    "-hide" => {
                        hide = true;
                        i += 1;
                    }
                    "-cd" if i + 1 < toks.len() => {
                        wdir = String::from(toks[i + 1]);
                        i += 2;
                    }
                    "-scroll" | "-noscroll" | "-pid" => {
                        i += if toks[i] == "-pid" { 2 } else { 1 };
                    }
                    _ => break,
                }
            }
            // Run by `rc -c`, each word quoted so it reaches the command as it was written.
            let cmd = if i < toks.len() {
                Some(toks[i..].iter().map(|t| rc_quote(t)).collect::<Vec<_>>().join(" "))
            } else {
                None
            };
            st.send_cmd(RioCmd::NewWindow { rect, hide, cmd, wdir });
            Ok(())
        }
        "resize" => {
            let id = win_id.ok_or("no window")?;
            if toks.len() >= 6 && toks[1] == "-r" {
                let r = Rectangle::new(
                    toks[2].parse().map_err(|_| "bad resize")?,
                    toks[3].parse().map_err(|_| "bad resize")?,
                    toks[4].parse().map_err(|_| "bad resize")?,
                    toks[5].parse().map_err(|_| "bad resize")?,
                )
                .canon();
                st.send_cmd(RioCmd::ResizeWin(id, r));
            }
            Ok(())
        }
        "move" => {
            let id = win_id.ok_or("no window")?;
            if toks.len() >= 4 && toks[1] == "-minx" {
                let x = toks[2].parse().map_err(|_| "bad move")?;
                let y = toks.get(4).and_then(|v| v.parse().ok()).unwrap_or(0);
                st.send_cmd(RioCmd::MoveWin(id, Point::new(x, y)));
            }
            Ok(())
        }
        "top" => {
            st.send_cmd(RioCmd::TopWin(win_id.ok_or("no window")?));
            Ok(())
        }
        "bottom" => {
            st.send_cmd(RioCmd::BottomWin(win_id.ok_or("no window")?));
            Ok(())
        }
        "hide" => {
            st.send_cmd(RioCmd::HideWin(win_id.ok_or("no window")?));
            Ok(())
        }
        "unhide" => {
            st.send_cmd(RioCmd::UnhideWin(win_id.ok_or("no window")?));
            Ok(())
        }
        "current" => {
            st.send_cmd(RioCmd::FocusWin(win_id.ok_or("no window")?));
            Ok(())
        }
        "delete" => {
            st.send_cmd(RioCmd::DeleteWin(win_id.ok_or("no window")?));
            Ok(())
        }
        _ => Err("unrecognized wctl command".into()),
    }
}

/// Splits `text` into words as Plan 9 `tokenize` does: white space separates, a `'` starts a
/// quoted run in which white space is kept and `''` is one `'`.
fn tokenize(text: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut cur = String::new();
    let mut have = false;
    let mut quoted = false;
    let mut chars = text.chars().peekable();
    while let Some(c) = chars.next() {
        if quoted {
            if c == '\'' {
                if chars.peek() == Some(&'\'') {
                    chars.next();
                    cur.push('\'');
                } else {
                    quoted = false;
                }
            } else {
                cur.push(c);
            }
        } else if c == '\'' {
            quoted = true;
            have = true;
        } else if c.is_ascii_whitespace() {
            if have {
                out.push(core::mem::take(&mut cur));
                have = false;
            }
        } else {
            cur.push(c);
            have = true;
        }
    }
    if have {
        out.push(cur);
    }
    out
}

/// `word` as one `rc` word: as it is if it needs no quoting.
fn rc_quote(word: &str) -> String {
    let plain = |c: char| c.is_ascii_alphanumeric() || "_./-:=,+@%".contains(c);
    if !word.is_empty() && word.chars().all(plain) {
        return String::from(word);
    }
    let mut q = String::from("'");
    for c in word.chars() {
        if c == '\'' {
            q.push('\'');
        }
        q.push(c);
    }
    q.push('\'');
    q
}

fn slice_at(bytes: &[u8], offset: u64, buf: &mut [u8]) -> usize {
    let start = usize::try_from(offset).unwrap_or(bytes.len());
    if start >= bytes.len() {
        return 0;
    }
    let n = (bytes.len() - start).min(buf.len());
    buf[..n].copy_from_slice(&bytes[start..start + n]);
    n
}

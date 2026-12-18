//! `/mnt/acme` 9P2000 file server (`acme(4)`):
//! - `index`: summary table of all open windows
//! - `new/ctl`: creates a new window on open/read
//! - `<id>/{ctl,tag,body,addr,data}`: live inspection and scripted editing

use alloc::format;
use alloc::string::String;
use alloc::sync::Arc;
use alloc::vec::Vec;

use abi::{DMDIR, QTDIR, QTFILE, Qid};
use ninep::srv::{Fs, Result as SrvResult, Stat, Transport};
use r::Fd;
use r::thread::{Channel, Mutex};

use crate::model::{AcmeWin, Column};

/// Shared `acme` editor state accessed by both UI loop and `/mnt/acme` 9P server.
pub(crate) struct AcmeState {
    pub(crate) next_id: u32,
    pub(crate) cols: Vec<Column>,
    pub(crate) redraw_tx: Arc<Channel<()>>,
}

impl AcmeState {
    pub(crate) fn find_win(&self, id: u32) -> Option<&AcmeWin> {
        for col in &self.cols {
            if let Some(w) = col.windows.iter().find(|w| w.id == id) {
                return Some(w);
            }
        }
        None
    }

    pub(crate) fn find_win_mut(&mut self, id: u32) -> Option<&mut AcmeWin> {
        for col in &mut self.cols {
            if let Some(w) = col.windows.iter_mut().find(|w| w.id == id) {
                return Some(w);
            }
        }
        None
    }

    pub(crate) fn find_win_by_name(&self, name: &str) -> Option<u32> {
        for col in &self.cols {
            if let Some(w) = col.windows.iter().find(|w| w.name == name) {
                return Some(w.id);
            }
        }
        None
    }

    pub(crate) fn open_or_focus(&mut self, path: &str, col_idx: usize) -> u32 {
        if let Some(id) = self.find_win_by_name(path) {
            return id;
        }
        let id = self.next_id;
        self.next_id += 1;
        let mut win = AcmeWin::new(id, path, false);
        let _ = win.load_from_disk();
        if self.cols.is_empty() {
            self.cols.push(Column::new());
        }
        let ci = col_idx.min(self.cols.len() - 1);
        self.cols[ci].windows.push(win);
        id
    }

    pub(crate) fn delete_win(&mut self, id: u32) {
        for col in &mut self.cols {
            col.windows.retain(|w| w.id != id);
        }
    }

    pub(crate) fn all_win_ids(&self) -> Vec<u32> {
        let mut ids = Vec::new();
        for col in &self.cols {
            for w in &col.windows {
                ids.push(w.id);
            }
        }
        ids
    }

    pub(crate) fn trigger_redraw(&self) {
        let _ = self.redraw_tx.try_send(());
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum AcmeNode {
    Root,
    Index,
    NewDir,
    NewCtl,
    WinDir(u32),
    WinCtl(u32),
    WinTag(u32),
    WinBody(u32),
    WinAddr(u32),
    WinData(u32),
}

pub(crate) struct AcmeFs {
    state: Arc<Mutex<AcmeState>>,
    user: String,
    last_created: u32,
}

impl AcmeFs {
    pub(crate) fn new(state: Arc<Mutex<AcmeState>>, user: String) -> Self {
        Self {
            state,
            user,
            last_created: 0,
        }
    }

    fn qid_for(node: AcmeNode) -> Qid {
        let (path, dir) = match node {
            AcmeNode::Root => (1, true),
            AcmeNode::Index => (2, false),
            AcmeNode::NewDir => (3, true),
            AcmeNode::NewCtl => (4, false),
            AcmeNode::WinDir(id) => ((u64::from(id) << 8) | 1, true),
            AcmeNode::WinCtl(id) => ((u64::from(id) << 8) | 2, false),
            AcmeNode::WinTag(id) => ((u64::from(id) << 8) | 3, false),
            AcmeNode::WinBody(id) => ((u64::from(id) << 8) | 4, false),
            AcmeNode::WinAddr(id) => ((u64::from(id) << 8) | 5, false),
            AcmeNode::WinData(id) => ((u64::from(id) << 8) | 6, false),
        };
        Qid {
            path,
            vers: 0,
            ty: if dir { QTDIR } else { QTFILE },
        }
    }

    fn stat_for(&self, node: AcmeNode) -> Stat {
        let (name, mode) = match node {
            AcmeNode::Root => (String::from("/"), DMDIR | 0o555),
            AcmeNode::Index => (String::from("index"), 0o444),
            AcmeNode::NewDir => (String::from("new"), DMDIR | 0o555),
            AcmeNode::NewCtl | AcmeNode::WinCtl(_) => (String::from("ctl"), 0o660),
            AcmeNode::WinDir(id) => (format!("{id}"), DMDIR | 0o555),
            AcmeNode::WinTag(_) => (String::from("tag"), 0o660),
            AcmeNode::WinBody(_) => (String::from("body"), 0o660),
            AcmeNode::WinAddr(_) => (String::from("addr"), 0o660),
            AcmeNode::WinData(_) => (String::from("data"), 0o660),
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

impl Fs for AcmeFs {
    type File = AcmeNode;

    fn attach(&mut self, _uname: &str, _aname: &str) -> SrvResult<Self::File> {
        Ok(AcmeNode::Root)
    }

    fn qid(&self, f: &Self::File) -> Qid {
        Self::qid_for(*f)
    }

    fn walk(&mut self, dir: &Self::File, name: &str, _uname: &str) -> SrvResult<Self::File> {
        if name == ".." {
            return Ok(AcmeNode::Root);
        }
        match *dir {
            AcmeNode::Root => match name {
                "index" => Ok(AcmeNode::Index),
                "new" => Ok(AcmeNode::NewDir),
                other => {
                    let id: u32 = other.parse().map_err(|_| "file does not exist")?;
                    if self.state.lock().find_win(id).is_some() {
                        Ok(AcmeNode::WinDir(id))
                    } else {
                        Err("file does not exist".into())
                    }
                }
            },
            AcmeNode::NewDir => match name {
                "ctl" => Ok(AcmeNode::NewCtl),
                _ => Err("file does not exist".into()),
            },
            AcmeNode::WinDir(id) => match name {
                "ctl" => Ok(AcmeNode::WinCtl(id)),
                "tag" => Ok(AcmeNode::WinTag(id)),
                "body" => Ok(AcmeNode::WinBody(id)),
                "addr" => Ok(AcmeNode::WinAddr(id)),
                "data" => Ok(AcmeNode::WinData(id)),
                _ => Err("file does not exist".into()),
            },
            _ => Err("not a directory".into()),
        }
    }

    fn open(&mut self, f: &Self::File, _mode: u8, _uname: &str) -> SrvResult<()> {
        if *f == AcmeNode::NewCtl {
            let mut st = self.state.lock();
            let id = st.next_id;
            st.next_id += 1;
            if st.cols.is_empty() {
                st.cols.push(Column::new());
            }
            let last = st.cols.len() - 1;
            st.cols[last].windows.push(AcmeWin::new(id, "", false));
            st.trigger_redraw();
            self.last_created = id;
        }
        Ok(())
    }

    fn read(&mut self, f: &Self::File, offset: u64, buf: &mut [u8]) -> SrvResult<usize> {
        let st = self.state.lock();
        let text = match *f {
            AcmeNode::Index => {
                let mut out = String::new();
                for col in &st.cols {
                    for w in &col.windows {
                        out.push_str(&w.index_line());
                    }
                }
                out
            }
            AcmeNode::NewCtl => {
                let w = st.find_win(self.last_created).ok_or("window gone")?;
                w.index_line()
            }
            AcmeNode::WinCtl(id) => st.find_win(id).ok_or("window gone")?.index_line(),
            AcmeNode::WinTag(id) => st.find_win(id).ok_or("window gone")?.tag.text(),
            AcmeNode::WinBody(id) => st.find_win(id).ok_or("window gone")?.body.text(),
            AcmeNode::WinAddr(id) => {
                let w = st.find_win(id).ok_or("window gone")?;
                format!("{:>11} {:>11} ", w.addr.0, w.addr.1)
            }
            AcmeNode::WinData(id) => {
                let w = st.find_win(id).ok_or("window gone")?;
                let lo = w.addr.0.min(w.body.len());
                let hi = w.addr.1.min(w.body.len());
                w.body.chars[lo..hi].iter().collect()
            }
            _ => return Err("permission denied".into()),
        };
        let bytes = text.as_bytes();
        let start = usize::try_from(offset).unwrap_or(bytes.len());
        if start >= bytes.len() {
            return Ok(0);
        }
        let n = (bytes.len() - start).min(buf.len());
        buf[..n].copy_from_slice(&bytes[start..start + n]);
        Ok(n)
    }

    fn dirent(&mut self, dir: &Self::File, index: usize) -> Option<Stat> {
        match *dir {
            AcmeNode::Root => match index {
                0 => Some(self.stat_for(AcmeNode::Index)),
                1 => Some(self.stat_for(AcmeNode::NewDir)),
                n => {
                    let ids = self.state.lock().all_win_ids();
                    let &id = ids.get(n - 2)?;
                    Some(self.stat_for(AcmeNode::WinDir(id)))
                }
            },
            AcmeNode::NewDir => (index == 0).then(|| self.stat_for(AcmeNode::NewCtl)),
            AcmeNode::WinDir(id) => match index {
                0 => Some(self.stat_for(AcmeNode::WinAddr(id))),
                1 => Some(self.stat_for(AcmeNode::WinBody(id))),
                2 => Some(self.stat_for(AcmeNode::WinCtl(id))),
                3 => Some(self.stat_for(AcmeNode::WinData(id))),
                4 => Some(self.stat_for(AcmeNode::WinTag(id))),
                _ => None,
            },
            _ => None,
        }
    }

    fn write(&mut self, f: &Self::File, _offset: u64, data: &[u8], _uname: &str) -> SrvResult<usize> {
        let s = core::str::from_utf8(data).map_err(|_| "bad utf-8")?;
        let mut st = self.state.lock();
        match *f {
            AcmeNode::WinTag(id) => {
                let w = st.find_win_mut(id).ok_or("window gone")?;
                let end = w.tag.len();
                w.tag.insert(end, s);
            }
            AcmeNode::WinBody(id) => {
                let w = st.find_win_mut(id).ok_or("window gone")?;
                let end = w.body.len();
                w.record_insert(end, s);
            }
            AcmeNode::WinAddr(id) => {
                let w = st.find_win_mut(id).ok_or("window gone")?;
                let r = w.eval_addr(s).ok_or("bad address")?;
                w.addr = r;
            }
            AcmeNode::WinData(id) => {
                let w = st.find_win_mut(id).ok_or("window gone")?;
                let (a0, a1) = w.addr;
                w.record_replace(a0, a1, s);
                let n = s.chars().count();
                w.addr = (a0, a0 + n);
            }
            AcmeNode::WinCtl(id) => {
                for line in s.lines() {
                    let toks: Vec<&str> = line.split_ascii_whitespace().collect();
                    match toks.as_slice() {
                        ["put"] => {
                            let w = st.find_win_mut(id).ok_or("window gone")?;
                            w.put_to_disk()?;
                        }
                        ["get"] => {
                            let w = st.find_win_mut(id).ok_or("window gone")?;
                            w.load_from_disk()?;
                        }
                        ["del" | "delete"] => {
                            st.delete_win(id);
                            break;
                        }
                        ["clean"] => {
                            if let Some(w) = st.find_win_mut(id) {
                                w.dirty = false;
                            }
                        }
                        ["dirty"] => {
                            if let Some(w) = st.find_win_mut(id) {
                                w.dirty = true;
                            }
                        }
                        ["dot=addr"] => {
                            if let Some(w) = st.find_win_mut(id) {
                                w.body.p0 = w.addr.0;
                                w.body.p1 = w.addr.1;
                            }
                        }
                        ["cleartag"] => {
                            if let Some(w) = st.find_win_mut(id) {
                                let nm = w.name.clone();
                                w.tag.set_text(&format!("{nm} Del Snarf Get Put | Look "));
                            }
                        }
                        ["name", path] => {
                            if let Some(w) = st.find_win_mut(id) {
                                w.name = String::from(*path);
                                w.tag.set_text(&format!("{path} Del Snarf Get Put | Look "));
                            }
                        }
                        ["font"] => {
                            if let Some(w) = st.find_win_mut(id) {
                                w.use_mono = !w.use_mono;
                            }
                        }
                        _ => {}
                    }
                }
            }
            _ => return Err("permission denied".into()),
        }
        st.trigger_redraw();
        Ok(data.len())
    }

    fn stat(&mut self, f: &Self::File) -> SrvResult<Stat> {
        Ok(self.stat_for(*f))
    }
}

pub(crate) struct PipeTransport(pub(crate) Fd);

impl Transport for PipeTransport {
    fn read(&mut self, buf: &mut [u8]) -> SrvResult<usize> {
        r::read(self.0, buf).map_err(|_| "acme 9p read eof".into())
    }

    fn write(&mut self, buf: &[u8]) -> SrvResult<usize> {
        r::write(self.0, buf).map_err(|_| "acme 9p write error".into())
    }
}

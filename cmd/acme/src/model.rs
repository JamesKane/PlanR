//! Data model for `acme`: columns, windows, undo/redo, address parsing, and
//! file I/O helpers.

use alloc::format;
use alloc::string::String;
use alloc::vec::Vec;

use abi::DMDIR;
use draw::{COL_ACME_BODY, COL_ACME_SEL, COL_ACME_TAG, COL_ACME_TAG_SEL, COL_BLACK, Frame, FrameColors, Rectangle};
use r::{Access, OpenFlags, OpenMode};
use regexp::{NSUBEXP, Resub, regcomp, regexec};

/// One reversible edit recorded in a window's undo/redo history.
#[derive(Debug, Clone)]
pub(crate) struct UndoOp {
    pub(crate) pos: usize,
    pub(crate) deleted: String,
    pub(crate) inserted: String,
}

/// One editor window inside an `acme` column.
#[derive(Debug)]
pub(crate) struct AcmeWin {
    pub(crate) id: u32,
    pub(crate) name: String,
    pub(crate) is_dir: bool,
    pub(crate) dirty: bool,
    pub(crate) use_mono: bool,
    pub(crate) tag: Frame,
    pub(crate) body: Frame,
    pub(crate) addr: (usize, usize),
    pub(crate) undo: Vec<UndoOp>,
    pub(crate) redo: Vec<UndoOp>,
    /// Layout rectangles computed by `layout_all`.
    pub(crate) rect: Rectangle,
    pub(crate) box_rect: Rectangle,
    pub(crate) scroll_rect: Rectangle,
    /// Relative vertical height weight inside its column.
    pub(crate) weight: i32,
}

impl AcmeWin {
    pub(crate) fn new(id: u32, name: &str, is_dir: bool) -> Self {
        let tag_colors = FrameColors {
            bg: COL_ACME_TAG,
            fg: COL_BLACK,
            sel_bg: COL_ACME_TAG_SEL,
            sel_fg: COL_BLACK,
            tick: COL_BLACK,
        };
        let body_colors = FrameColors {
            bg: COL_ACME_BODY,
            fg: COL_BLACK,
            sel_bg: COL_ACME_SEL,
            sel_fg: COL_BLACK,
            tick: COL_BLACK,
        };
        let mut tag = Frame::new(Rectangle::ZERO, tag_colors);
        tag.pad = 2;
        tag.show_tick = false;
        let default_tag = if is_dir {
            format!("{name} Del Snarf Get | Look ")
        } else {
            format!("{name} Del Snarf Get Put | Look ")
        };
        tag.set_text(&default_tag);

        let mut body = Frame::new(Rectangle::ZERO, body_colors);
        body.pad = 4;

        Self {
            id,
            name: String::from(name),
            is_dir,
            dirty: false,
            use_mono: false,
            tag,
            body,
            addr: (0, 0),
            undo: Vec::new(),
            redo: Vec::new(),
            rect: Rectangle::ZERO,
            box_rect: Rectangle::ZERO,
            scroll_rect: Rectangle::ZERO,
            weight: 100,
        }
    }

    pub(crate) fn dir_of(&self) -> String {
        if self.is_dir {
            return if self.name.is_empty() {
                String::from("/")
            } else {
                self.name.clone()
            };
        }
        if let Some(slash) = self.name.rfind('/') {
            if slash == 0 {
                String::from("/")
            } else {
                String::from(&self.name[..slash])
            }
        } else {
            String::from("/")
        }
    }

    pub(crate) fn record_insert(&mut self, pos: usize, text: &str) {
        if text.is_empty() {
            return;
        }
        self.body.insert(pos, text);
        self.undo.push(UndoOp {
            pos,
            deleted: String::new(),
            inserted: String::from(text),
        });
        self.redo.clear();
        self.dirty = true;
    }

    pub(crate) fn record_replace(&mut self, p0: usize, p1: usize, text: &str) {
        let lo = p0.min(p1).min(self.body.len());
        let hi = p0.max(p1).min(self.body.len());
        let deleted = self.body.delete(lo, hi);
        let n = self.body.insert(lo, text);
        self.body.p0 = lo + n;
        self.body.p1 = lo + n;
        self.undo.push(UndoOp {
            pos: lo,
            deleted,
            inserted: String::from(text),
        });
        self.redo.clear();
        self.dirty = true;
    }

    pub(crate) fn apply_undo(&mut self) -> bool {
        let Some(op) = self.undo.pop() else {
            return false;
        };
        let ins_len = op.inserted.chars().count();
        self.body.delete(op.pos, op.pos + ins_len);
        let del_len = self.body.insert(op.pos, &op.deleted);
        self.body.p0 = op.pos;
        self.body.p1 = op.pos + del_len;
        self.redo.push(op);
        self.dirty = !self.undo.is_empty();
        true
    }

    pub(crate) fn apply_redo(&mut self) -> bool {
        let Some(op) = self.redo.pop() else {
            return false;
        };
        let del_len = op.deleted.chars().count();
        self.body.delete(op.pos, op.pos + del_len);
        let ins_len = self.body.insert(op.pos, &op.inserted);
        self.body.p0 = op.pos;
        self.body.p1 = op.pos + ins_len;
        self.undo.push(op);
        self.dirty = true;
        true
    }

    /// Loads `self.name` from disk (or directory listing if `is_dir`).
    pub(crate) fn load_from_disk(&mut self) -> Result<(), &'static str> {
        if self.name.is_empty() {
            return Ok(());
        }
        let c = r::cstr(self.name.as_bytes()).map_err(|_| "bad path")?;
        if let Ok(st) = r::dirstat(&c) {
            self.is_dir = st.as_dir().mode & DMDIR != 0;
        }
        if self.is_dir {
            let fd = r::open(
                &c,
                OpenMode {
                    access: Access::Read,
                    flags: OpenFlags::empty(),
                },
            )
            .map_err(|_| "open dir failed")?;
            let entries = r::dirreadall(fd);
            let _ = r::close(fd);
            let entries = entries.map_err(|_| "dirread failed")?;
            let mut listing = String::new();
            let mut names: Vec<String> = entries
                .iter()
                .map(|d| {
                    let mut nm = String::from(d.as_dir().name);
                    if d.as_dir().mode & DMDIR != 0 {
                        nm.push('/');
                    }
                    nm
                })
                .collect();
            names.sort();
            for nm in names {
                listing.push_str(&nm);
                listing.push('\n');
            }
            self.body.set_text(&listing);
        } else {
            let text = read_file_text(&self.name)?;
            self.body.set_text(&text);
        }
        self.undo.clear();
        self.redo.clear();
        self.dirty = false;
        Ok(())
    }

    /// Writes `self.body` back to `self.name` on disk (`Put`).
    pub(crate) fn put_to_disk(&mut self) -> Result<(), &'static str> {
        if self.name.is_empty() || self.is_dir {
            return Err("cannot Put unnamed or directory window");
        }
        let c = r::cstr(self.name.as_bytes()).map_err(|_| "bad path")?;
        // Never truncate first: a failed write must not zero the user's file.
        // Overwrite in place, then cut the file to the new length.
        let existing = r::open(
            &c,
            OpenMode {
                access: Access::Write,
                flags: OpenFlags::empty(),
            },
        );
        let fd = match existing {
            Ok(fd) => fd,
            Err(_) => r::create(
                &c,
                OpenMode {
                    access: Access::Write,
                    flags: OpenFlags::empty(),
                },
                0o664,
            )
            .map_err(|_| "Put create failed")?,
        };
        let text = self.body.text();
        let bytes = text.as_bytes();
        let mut pos = 0usize;
        while pos < bytes.len() {
            match r::write(fd, &bytes[pos..]) {
                Ok(0) | Err(_) => {
                    let _ = r::close(fd);
                    return Err("Put write failed");
                }
                Ok(n) => pos += n,
            }
        }
        let mut d = r::DirBuf::null();
        d.length = bytes.len() as u64;
        let cut = r::dirfwstat(fd, &d);
        let _ = r::close(fd);
        cut.map_err(|_| "Put truncate failed")?;
        self.dirty = false;
        Ok(())
    }

    /// Resolves an `acme` address (`42`, `#10`, `0,$`, `/regex/`, `1,3`) into
    /// a `(char_p0, char_p1)` range in `self.body`.
    #[must_use]
    pub(crate) fn eval_addr(&self, spec: &str) -> Option<(usize, usize)> {
        let s = spec.trim();
        if s.is_empty() {
            return None;
        }
        if let Some((left, right)) = s.split_once(',') {
            let (a0, _) = self.eval_simple_addr(left)?;
            let (_, b1) = self.eval_simple_addr(right)?;
            return Some((a0.min(b1), a0.max(b1)));
        }
        self.eval_simple_addr(s)
    }

    fn eval_simple_addr(&self, s: &str) -> Option<(usize, usize)> {
        let s = s.trim();
        let n = self.body.len();
        if s == "$" {
            return Some((n, n));
        }
        if s == "." {
            return Some((self.body.p0, self.body.p1));
        }
        if let Some(rest) = s.strip_prefix('#') {
            let off: usize = rest.parse().ok()?;
            let c = off.min(n);
            return Some((c, c));
        }
        if let Some(pat) = s.strip_prefix('/') {
            let pat = pat.strip_suffix('/').unwrap_or(pat);
            let prog = regcomp(pat.as_bytes()).ok()?;
            let text = self.body.text();
            let mut m = [Resub::default(); NSUBEXP];
            if regexec(&prog, text.as_bytes(), &mut m) > 0
                && let (Some(sp), Some(ep)) = (m[0].sp, m[0].ep)
            {
                let c0 = text[..sp].chars().count();
                let c1 = text[..ep].chars().count();
                return Some((c0, c1));
            }
            return None;
        }
        // 1-based line number (0 = start of file).
        let line_no: usize = s.parse().ok()?;
        if line_no == 0 {
            return Some((0, 0));
        }
        let mut cur_line = 1usize;
        let mut start = 0usize;
        for (i, &ch) in self.body.chars.iter().enumerate() {
            if cur_line == line_no {
                let mut end = i;
                while end < n && self.body.chars[end] != '\n' {
                    end += 1;
                }
                if end < n && self.body.chars[end] == '\n' {
                    end += 1;
                }
                return Some((start, end));
            }
            if ch == '\n' {
                cur_line += 1;
                start = i + 1;
            }
        }
        if cur_line == line_no {
            Some((start, n))
        } else {
            Some((n, n))
        }
    }

    /// Formats one line for `/mnt/acme/index`.
    #[must_use]
    pub(crate) fn index_line(&self) -> String {
        format!(
            "{:>11} {:>11} {:>11} {:>11} {:>11} {}\n",
            self.id,
            self.tag.len(),
            self.body.len(),
            i32::from(self.is_dir),
            i32::from(self.dirty),
            self.tag.text().trim_end_matches('\n'),
        )
    }
}

/// One vertical column holding stacked [`AcmeWin`]s.
#[derive(Debug)]
pub(crate) struct Column {
    pub(crate) tag: Frame,
    pub(crate) windows: Vec<AcmeWin>,
    pub(crate) rect: Rectangle,
    pub(crate) box_rect: Rectangle,
    pub(crate) weight: i32,
}

impl Column {
    pub(crate) fn new() -> Self {
        let tag_colors = FrameColors {
            bg: COL_ACME_TAG,
            fg: COL_BLACK,
            sel_bg: COL_ACME_TAG_SEL,
            sel_fg: COL_BLACK,
            tick: COL_BLACK,
        };
        let mut tag = Frame::new(Rectangle::ZERO, tag_colors);
        tag.pad = 2;
        tag.show_tick = false;
        tag.set_text("New Cut Paste Snarf Sort Zerox Delcol ");
        Self {
            tag,
            windows: Vec::new(),
            rect: Rectangle::ZERO,
            box_rect: Rectangle::ZERO,
            weight: 100,
        }
    }
}

pub(crate) fn read_file_text(path: &str) -> Result<String, &'static str> {
    let c = r::cstr(path.as_bytes()).map_err(|_| "bad path")?;
    let fd = r::open(
        &c,
        OpenMode {
            access: Access::Read,
            flags: OpenFlags::empty(),
        },
    )
    .map_err(|_| "cannot open file")?;
    let mut out = Vec::new();
    let mut buf = [0u8; 4096];
    loop {
        match r::read(fd, &mut buf) {
            Ok(0) | Err(_) => break,
            Ok(n) => out.extend_from_slice(&buf[..n]),
        }
    }
    let _ = r::close(fd);
    Ok(String::from_utf8_lossy(&out).into_owned())
}

/// Extracts the whitespace-delimited word around character offset `pos` in `chars`.
#[must_use]
pub(crate) fn word_at(chars: &[char], pos: usize) -> String {
    if chars.is_empty() {
        return String::new();
    }
    let p = pos.min(chars.len() - 1);
    if chars[p].is_whitespace() {
        return String::new();
    }
    let mut lo = p;
    while lo > 0 && !chars[lo - 1].is_whitespace() {
        lo -= 1;
    }
    let mut hi = p + 1;
    while hi < chars.len() && !chars[hi].is_whitespace() {
        hi += 1;
    }
    chars[lo..hi].iter().collect()
}

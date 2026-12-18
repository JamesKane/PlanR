//! Structural regular expression engine for `sam`.
//!
//! Pure `no_std` + `alloc` (`#![forbid(unsafe_code)]`), host-testable via the
//! [`SamIo`] trait.

use alloc::borrow::ToOwned;
use alloc::format;
use alloc::string::String;
use alloc::vec::Vec;

use regexp::{NSUBEXP, Resub, regcomp, regexec};

/// Byte range `[start, end)` within a UTF-8 buffer.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Range {
    pub start: usize,
    pub end: usize,
}

impl Range {
    #[must_use]
    pub const fn new(start: usize, end: usize) -> Self {
        Self { start, end }
    }
}

/// Undo snapshot of a single buffer mutation.
#[derive(Debug, Clone)]
struct UndoEntry {
    text: String,
    dot: Range,
    dirty: bool,
}

/// One open file buffer managed by `sam`.
#[derive(Debug, Clone)]
pub struct Buffer {
    pub id: u32,
    pub name: String,
    pub text: String,
    pub dot: Range,
    pub mark: Range,
    pub dirty: bool,
    undo: Vec<UndoEntry>,
}

impl Buffer {
    #[must_use]
    pub fn new(id: u32, name: String, text: String) -> Self {
        Self {
            id,
            name,
            text,
            dot: Range::new(0, 0),
            mark: Range::new(0, 0),
            dirty: false,
            undo: Vec::new(),
        }
    }

    fn save_undo(&mut self) {
        self.undo.push(UndoEntry {
            text: self.text.clone(),
            dot: self.dot,
            dirty: self.dirty,
        });
        if self.undo.len() > 128 {
            self.undo.remove(0);
        }
    }

    /// Applies an edit replacing byte range `[start..end)` with `repl`.
    pub fn replace_bytes(&mut self, start: usize, end: usize, repl: &str) {
        let s = clamp_char_boundary(&self.text, start.min(self.text.len()));
        let e = clamp_char_boundary(&self.text, end.min(self.text.len()).max(s));
        self.save_undo();
        self.text.replace_range(s..e, repl);
        self.dot = Range::new(s, s + repl.len());
        self.dirty = true;
    }

    /// Replaces character-index range `[p0..p1)` with `repl`.
    pub fn replace_chars(&mut self, p0: usize, p1: usize, repl: &str) {
        let b0 = char_to_byte(&self.text, p0);
        let b1 = char_to_byte(&self.text, p1.max(p0));
        self.replace_bytes(b0, b1, repl);
    }

    /// Returns `(p0, p1)` of `dot` in character (rune) indices.
    #[must_use]
    pub fn dot_chars(&self) -> (usize, usize) {
        let s = clamp_char_boundary(&self.text, self.dot.start.min(self.text.len()));
        let e = clamp_char_boundary(&self.text, self.dot.end.min(self.text.len()).max(s));
        (self.text[..s].chars().count(), self.text[..e].chars().count())
    }

    /// Undoes up to `steps` previous mutations.
    pub fn undo(&mut self, steps: usize) -> bool {
        let mut did = false;
        for _ in 0..steps.max(1) {
            if let Some(u) = self.undo.pop() {
                self.text = u.text;
                self.dot = u.dot;
                self.dirty = u.dirty;
                did = true;
            } else {
                break;
            }
        }
        did
    }

    /// Returns the menu status string used by `n`, `X`, and `Y` (e.g. `".- name"`).
    #[must_use]
    pub fn menu_line(&self, is_current: bool) -> String {
        let cur = if is_current { '.' } else { ' ' };
        let mod_ch = if self.dirty { '\'' } else { ' ' };
        let nm = if self.name.is_empty() { "noname" } else { &self.name };
        format!("{cur}{mod_ch}- {nm}")
    }
}

/// Host/OS I/O callbacks for `SamSession`.
pub trait SamIo {
    /// Reads an entire UTF-8 file from disk.
    fn read_file(&mut self, path: &str) -> Result<String, String>;
    /// Writes `data` to `path` on disk.
    fn write_file(&mut self, path: &str, data: &str) -> Result<(), String>;
    /// Runs shell command `cmd`, optionally feeding `stdin` and capturing stdout.
    fn run_shell(&mut self, cmd: &str, stdin: Option<&str>) -> Result<String, String>;
    /// Appends diagnostic or `p`/`=`/`n`/`f` output text.
    fn output(&mut self, text: &str);
}

/// Complete multi-file `sam` editing session.
#[derive(Debug)]
pub struct SamSession {
    pub files: Vec<Buffer>,
    pub current: usize,
    pub next_id: u32,
    pub last_re: String,
    pub quit: bool,
}

impl Default for SamSession {
    fn default() -> Self {
        Self::new()
    }
}

impl SamSession {
    #[must_use]
    pub fn new() -> Self {
        Self {
            files: Vec::new(),
            current: 0,
            next_id: 1,
            last_re: String::new(),
            quit: false,
        }
    }

    /// Opens a file from disk (or creates an empty buffer if it does not exist yet).
    pub fn open_file(&mut self, path: &str, io: &mut dyn SamIo) -> u32 {
        if let Some((idx, buf)) = self.files.iter().enumerate().find(|(_, b)| b.name == path) {
            self.current = idx;
            return buf.id;
        }
        let text = io.read_file(path).unwrap_or_default();
        let id = self.next_id;
        self.next_id += 1;
        let buf = Buffer::new(id, String::from(path), text);
        self.files.push(buf);
        self.current = self.files.len() - 1;
        id
    }

    /// Ensures at least one unnamed buffer exists and returns its index.
    pub fn ensure_current(&mut self) -> usize {
        if self.files.is_empty() {
            let id = self.next_id;
            self.next_id += 1;
            self.files.push(Buffer::new(id, String::new(), String::new()));
            self.current = 0;
        }
        if self.current >= self.files.len() {
            self.current = self.files.len() - 1;
        }
        self.current
    }

    /// Finds a buffer index by its unique `id`.
    #[must_use]
    pub fn index_of(&self, id: u32) -> Option<usize> {
        self.files.iter().position(|b| b.id == id)
    }

    /// Returns a reference to the current buffer, if any.
    #[must_use]
    pub fn cur_buf(&self) -> Option<&Buffer> {
        self.files.get(self.current)
    }

    /// Returns a mutable reference to the current buffer, if any.
    pub fn cur_buf_mut(&mut self) -> Option<&mut Buffer> {
        self.files.get_mut(self.current)
    }

    /// Executes one `sam` command script (which may contain multiple lines or `{...}`).
    pub fn exec(&mut self, script: &str, io: &mut dyn SamIo) -> Result<(), String> {
        let mut p = Parser::new(script);
        while !p.eof() {
            p.skip_ws_and_newlines();
            if p.eof() {
                break;
            }
            self.exec_one(&mut p, None, io)?;
            if self.quit {
                break;
            }
        }
        Ok(())
    }

    #[allow(clippy::too_many_lines)]
    fn exec_one(&mut self, p: &mut Parser<'_>, forced_range: Option<Range>, io: &mut dyn SamIo) -> Result<(), String> {
        p.skip_spaces();
        if p.eof() || p.peek() == Some('\n') {
            p.eat_if('\n');
            return Ok(());
        }

        let explicit_addr = if forced_range.is_some() {
            None
        } else {
            self.parse_addr(p)?
        };
        p.skip_spaces();

        // Bare address sets dot and prints (in sam -d, bare address selects and prints).
        if p.eof() || p.peek() == Some('\n') || p.peek() == Some('}') {
            if let Some(r) = explicit_addr {
                let idx = self.ensure_current();
                self.files[idx].dot = r;
            }
            p.eat_if('\n');
            return Ok(());
        }

        let Some(cmd) = p.next_char() else {
            return Ok(());
        };

        // Resolve working range for this command.
        let idx = self.ensure_current();
        let default_range = match cmd {
            'w' | 'x' | 'y' => {
                if forced_range.is_none() && explicit_addr.is_none() {
                    // `w` defaults to `0,$`; `x`/`y` default to dot (or `0,$` if empty dot? In sam, `x` defaults to dot;
                    // wait: in sam, `w` defaults to `0,$`, whereas `x` uses dot! Wait: when dot is 0..0 at start of file
                    // in `-d` mode `x/re/cmd` is often written `,x/re/cmd` or `x/re/cmd` — let's default `w` to `0,$`,
                    // and `x`/`y` to dot if non-empty else `0,$` when at top-level!)
                    if cmd == 'w' || self.files[idx].dot == Range::new(0, 0) {
                        Range::new(0, self.files[idx].text.len())
                    } else {
                        self.files[idx].dot
                    }
                } else {
                    self.files[idx].dot
                }
            }
            _ => self.files[idx].dot,
        };
        let range = forced_range.or(explicit_addr).unwrap_or(default_range);

        match cmd {
            '{' => {
                let body = p.read_brace_block()?;
                self.files[idx].dot = range;
                let mut sub = Parser::new(&body);
                while !sub.eof() {
                    sub.skip_ws_and_newlines();
                    if sub.eof() {
                        break;
                    }
                    let cur_dot = self.files[self.current].dot;
                    self.exec_one(&mut sub, Some(cur_dot), io)?;
                }
            }
            'p' => {
                let buf = &mut self.files[idx];
                let s = clamp_char_boundary(&buf.text, range.start.min(buf.text.len()));
                let e = clamp_char_boundary(&buf.text, range.end.min(buf.text.len()).max(s));
                buf.dot = Range::new(s, e);
                io.output(&buf.text[s..e]);
                p.eat_to_eol();
            }
            '=' => {
                let chars_only = p.eat_if('#');
                let buf = &mut self.files[idx];
                let s = clamp_char_boundary(&buf.text, range.start.min(buf.text.len()));
                let e = clamp_char_boundary(&buf.text, range.end.min(buf.text.len()).max(s));
                buf.dot = Range::new(s, e);
                if chars_only {
                    let c0 = buf.text[..s].chars().count();
                    let c1 = buf.text[..e].chars().count();
                    io.output(&format!("#{c0},#{c1}\n"));
                } else {
                    let l0 = line_of_byte(&buf.text, s);
                    let l1 = line_of_byte(
                        &buf.text,
                        e.saturating_sub(usize::from(e > s && buf.text.as_bytes()[e - 1] == b'\n')),
                    );
                    if l0 == l1 {
                        io.output(&format!("{l0}\n"));
                    } else {
                        io.output(&format!("{l0},{l1}\n"));
                    }
                }
                p.eat_to_eol();
            }
            'a' => {
                let text = p.read_text_arg();
                self.files[idx].replace_bytes(range.end, range.end, &text);
            }
            'i' => {
                let text = p.read_text_arg();
                self.files[idx].replace_bytes(range.start, range.start, &text);
            }
            'c' => {
                let text = p.read_text_arg();
                self.files[idx].replace_bytes(range.start, range.end, &text);
            }
            'd' => {
                self.files[idx].replace_bytes(range.start, range.end, "");
                p.eat_if('\n');
            }
            'k' => {
                self.files[idx].mark = range;
                p.eat_to_eol();
            }
            'm' | 't' => {
                p.skip_spaces();
                let dest = self
                    .parse_addr(p)?
                    .ok_or_else(|| String::from("missing destination address"))?;
                let src_text = {
                    let b = &self.files[idx];
                    let s = clamp_char_boundary(&b.text, range.start.min(b.text.len()));
                    let e = clamp_char_boundary(&b.text, range.end.min(b.text.len()).max(s));
                    String::from(&b.text[s..e])
                };
                if cmd == 't' {
                    self.files[idx].replace_bytes(dest.end, dest.end, &src_text);
                } else {
                    // Move: remove source then insert at adjusted destination.
                    let b = &mut self.files[idx];
                    let s = clamp_char_boundary(&b.text, range.start.min(b.text.len()));
                    let e = clamp_char_boundary(&b.text, range.end.min(b.text.len()).max(s));
                    let mut dpos = clamp_char_boundary(&b.text, dest.end.min(b.text.len()));
                    b.save_undo();
                    b.text.replace_range(s..e, "");
                    if dpos >= e {
                        dpos -= e - s;
                    } else if dpos > s {
                        dpos = s;
                    }
                    b.text.insert_str(dpos, &src_text);
                    b.dot = Range::new(dpos, dpos + src_text.len());
                    b.dirty = true;
                }
                p.eat_to_eol();
            }
            's' => {
                self.cmd_sub(idx, range, p)?;
            }
            'x' | 'y' => {
                self.cmd_xy(idx, range, cmd == 'x', p, io)?;
            }
            'g' | 'v' => {
                self.cmd_gv(idx, range, cmd == 'g', p, io)?;
            }
            'X' | 'Y' => {
                self.cmd_big_xy(cmd == 'X', p, io)?;
            }
            'u' => {
                p.skip_spaces();
                let n = p.read_uint().unwrap_or(1);
                if !self.files[idx].undo(n) {
                    io.output("?nothing to undo\n");
                }
                p.eat_to_eol();
            }
            'n' => {
                for (i, f) in self.files.iter().enumerate() {
                    let mut line = f.menu_line(i == self.current);
                    line.push('\n');
                    io.output(&line);
                }
                p.eat_to_eol();
            }
            'f' => {
                let arg = p.read_rest_of_line().trim().to_owned();
                if !arg.is_empty() {
                    self.files[idx].name = arg;
                }
                let mut line = self.files[idx].menu_line(true);
                line.push('\n');
                io.output(&line);
            }
            'B' => {
                let line = p.read_rest_of_line();
                for name in line.split_ascii_whitespace() {
                    self.open_file(name, io);
                }
            }
            'b' => {
                let name = p.read_rest_of_line().trim().to_owned();
                if let Some(pos) = self.files.iter().position(|f| f.name == name) {
                    self.current = pos;
                } else if let Some(pos) = self.files.iter().position(|f| f.name.ends_with(&name)) {
                    self.current = pos;
                } else {
                    return Err(format!("no such file: {name}"));
                }
            }
            'D' => {
                let line = p.read_rest_of_line();
                let names: Vec<&str> = line.split_ascii_whitespace().collect();
                if names.is_empty() {
                    if !self.files.is_empty() {
                        self.files.remove(idx);
                        if self.current >= self.files.len() && !self.files.is_empty() {
                            self.current = self.files.len() - 1;
                        }
                    }
                } else {
                    for name in names {
                        if let Some(pos) = self.files.iter().position(|f| f.name == name) {
                            self.files.remove(pos);
                            if self.current >= self.files.len() && !self.files.is_empty() {
                                self.current = self.files.len() - 1;
                            }
                        }
                    }
                }
            }
            'e' => {
                let arg = p.read_rest_of_line().trim().to_owned();
                let path = if arg.is_empty() {
                    self.files[idx].name.clone()
                } else {
                    self.files[idx].name.clone_from(&arg);
                    arg
                };
                let text = io.read_file(&path)?;
                let b = &mut self.files[idx];
                b.save_undo();
                b.text = text;
                b.dot = Range::new(0, 0);
                b.dirty = false;
            }
            'w' => {
                let arg = p.read_rest_of_line().trim().to_owned();
                let path = if arg.is_empty() {
                    self.files[idx].name.clone()
                } else {
                    arg
                };
                if path.is_empty() {
                    return Err(String::from("no file name"));
                }
                let b = &mut self.files[idx];
                let s = clamp_char_boundary(&b.text, range.start.min(b.text.len()));
                let e = clamp_char_boundary(&b.text, range.end.min(b.text.len()).max(s));
                let slice = &b.text[s..e];
                io.write_file(&path, slice)?;
                if s == 0 && e == b.text.len() && path == b.name {
                    b.dirty = false;
                }
                let chars = slice.chars().count();
                io.output(&format!("{path}: #{chars}\n"));
            }
            'q' => {
                p.eat_to_eol();
                self.quit = true;
            }
            '<' => {
                let cmd_str = p.read_rest_of_line().trim().to_owned();
                let out = io.run_shell(&cmd_str, None)?;
                self.files[idx].replace_bytes(range.start, range.end, &out);
            }
            '>' => {
                let cmd_str = p.read_rest_of_line().trim().to_owned();
                let slice = {
                    let b = &self.files[idx];
                    let s = clamp_char_boundary(&b.text, range.start.min(b.text.len()));
                    let e = clamp_char_boundary(&b.text, range.end.min(b.text.len()).max(s));
                    String::from(&b.text[s..e])
                };
                let out = io.run_shell(&cmd_str, Some(&slice))?;
                if !out.is_empty() {
                    io.output(&out);
                }
            }
            '|' => {
                let cmd_str = p.read_rest_of_line().trim().to_owned();
                let slice = {
                    let b = &self.files[idx];
                    let s = clamp_char_boundary(&b.text, range.start.min(b.text.len()));
                    let e = clamp_char_boundary(&b.text, range.end.min(b.text.len()).max(s));
                    String::from(&b.text[s..e])
                };
                let out = io.run_shell(&cmd_str, Some(&slice))?;
                self.files[idx].replace_bytes(range.start, range.end, &out);
            }
            '!' => {
                let cmd_str = p.read_rest_of_line().trim().to_owned();
                let out = io.run_shell(&cmd_str, None)?;
                if !out.is_empty() {
                    io.output(&out);
                }
            }
            other => {
                return Err(format!("unknown command: {other}"));
            }
        }
        Ok(())
    }

    fn cmd_sub(&mut self, idx: usize, range: Range, p: &mut Parser<'_>) -> Result<(), String> {
        p.skip_spaces();
        let mut nth = 1usize;
        if p.peek().is_some_and(|c| c.is_ascii_digit()) {
            nth = p.read_uint().unwrap_or(1).max(1);
        }
        let delim = p.next_char().ok_or_else(|| String::from("missing s delimiter"))?;
        let raw_pat = p.read_delimited(delim);
        let raw_repl = p.read_delimited(delim);
        let mut global = false;
        while let Some(c) = p.peek() {
            if c == 'g' {
                p.next_char();
                global = true;
            } else if c == 'p' {
                p.next_char();
            } else {
                break;
            }
        }
        p.eat_if('\n');

        let pat = if raw_pat.is_empty() {
            self.last_re.clone()
        } else {
            self.last_re = raw_pat;
            self.last_re.clone()
        };
        let prog = regcomp(pat.as_bytes()).map_err(|_| String::from("bad regexp"))?;

        let buf = &mut self.files[idx];
        let start = clamp_char_boundary(&buf.text, range.start.min(buf.text.len()));
        let end = clamp_char_boundary(&buf.text, range.end.min(buf.text.len()).max(start));
        let hay = &buf.text[start..end];

        let mut out = String::new();
        let mut pos = 0usize;
        let mut count = 0usize;
        let mut replaced_any = false;

        while pos <= hay.len() {
            let mut subs = [Resub::default(); NSUBEXP];
            let sub_hay = &hay.as_bytes()[pos..];
            if regexec(&prog, sub_hay, &mut subs) == 0 {
                break;
            }
            let (Some(sp), Some(ep)) = (subs[0].sp, subs[0].ep) else {
                break;
            };
            let ms = pos + sp;
            let me = pos + ep;
            count += 1;
            if global || count == nth {
                out.push_str(&hay[pos..ms]);
                expand_repl(&raw_repl, sub_hay, &subs, &mut out);
                replaced_any = true;
                pos = me;
                if ms == me {
                    if let Some(ch) = hay[pos..].chars().next() {
                        out.push(ch);
                        pos += ch.len_utf8();
                    } else {
                        break;
                    }
                }
                if !global {
                    break;
                }
            } else {
                let next_pos = if me > pos {
                    me
                } else if let Some(ch) = hay[pos..].chars().next() {
                    pos + ch.len_utf8()
                } else {
                    break;
                };
                out.push_str(&hay[pos..next_pos]);
                pos = next_pos;
            }
        }
        if !replaced_any {
            return Err(String::from("no match"));
        }
        out.push_str(&hay[pos..]);
        buf.replace_bytes(start, end, &out);
        Ok(())
    }

    fn cmd_xy(
        &mut self,
        idx: usize,
        range: Range,
        is_x: bool,
        p: &mut Parser<'_>,
        io: &mut dyn SamIo,
    ) -> Result<(), String> {
        p.skip_spaces();
        let pat = if p.peek() == Some('/') {
            p.next_char();
            let raw = p.read_delimited('/');
            if raw.is_empty() {
                self.last_re.clone()
            } else {
                self.last_re = raw;
                self.last_re.clone()
            }
        } else {
            String::from(".*\n")
        };
        let sub_cmd = p.read_subcommand()?;
        let prog = regcomp(pat.as_bytes()).map_err(|_| String::from("bad regexp"))?;

        let matches = {
            let b = &self.files[idx];
            let s = clamp_char_boundary(&b.text, range.start.min(b.text.len()));
            let e = clamp_char_boundary(&b.text, range.end.min(b.text.len()).max(s));
            collect_xy_ranges(&b.text, s, e, &prog, is_x)
        };

        let mut delta: isize = 0;
        for r in matches {
            let cur_len = self.files[idx].text.len();
            let rs = shift_pos(r.start, delta).min(cur_len);
            let re = shift_pos(r.end, delta).min(cur_len).max(rs);
            let before_len = cur_len;
            let mut sub_p = Parser::new(&sub_cmd);
            self.exec_one(&mut sub_p, Some(Range::new(rs, re)), io)?;
            let after_len = self.files[idx].text.len();
            delta += isize::try_from(after_len).unwrap_or(0) - isize::try_from(before_len).unwrap_or(0);
            if self.quit {
                break;
            }
        }
        Ok(())
    }

    fn cmd_gv(
        &mut self,
        idx: usize,
        range: Range,
        is_g: bool,
        p: &mut Parser<'_>,
        io: &mut dyn SamIo,
    ) -> Result<(), String> {
        p.skip_spaces();
        let delim = p.next_char().ok_or_else(|| String::from("missing g/v delimiter"))?;
        let raw = p.read_delimited(delim);
        let pat = if raw.is_empty() {
            self.last_re.clone()
        } else {
            self.last_re = raw;
            self.last_re.clone()
        };
        let sub_cmd = p.read_subcommand()?;
        let prog = regcomp(pat.as_bytes()).map_err(|_| String::from("bad regexp"))?;
        let matched = {
            let buf = &self.files[idx];
            let start = clamp_char_boundary(&buf.text, range.start.min(buf.text.len()));
            let end = clamp_char_boundary(&buf.text, range.end.min(buf.text.len()).max(start));
            let mut subs = [Resub::default(); NSUBEXP];
            regexec(&prog, &buf.text.as_bytes()[start..end], &mut subs) != 0
        };
        if matched == is_g {
            let mut sub_p = Parser::new(&sub_cmd);
            self.exec_one(&mut sub_p, Some(range), io)?;
        }
        Ok(())
    }

    fn cmd_big_xy(&mut self, is_x: bool, p: &mut Parser<'_>, io: &mut dyn SamIo) -> Result<(), String> {
        p.skip_spaces();
        let pat = if p.peek() == Some('/') {
            p.next_char();
            p.read_delimited('/')
        } else {
            String::from(".*")
        };
        let sub_cmd = p.read_subcommand()?;
        let prog = regcomp(pat.as_bytes()).map_err(|_| String::from("bad regexp"))?;

        let ids: Vec<u32> = self
            .files
            .iter()
            .enumerate()
            .filter(|(i, f)| {
                let line = f.menu_line(*i == self.current);
                let mut m = [Resub::default(); NSUBEXP];
                (regexec(&prog, line.as_bytes(), &mut m) != 0) == is_x
            })
            .map(|(_, f)| f.id)
            .collect();

        let saved_cur = self.current;
        for id in ids {
            if let Some(pos) = self.index_of(id) {
                self.current = pos;
                let mut sub_p = Parser::new(&sub_cmd);
                self.exec_one(&mut sub_p, None, io)?;
                if self.quit {
                    break;
                }
            }
        }
        if saved_cur < self.files.len() {
            self.current = saved_cur;
        }
        Ok(())
    }

    /// Parses a full compound address (`a1,a2`, `a1;a2`, `a1+a2`, `a1-a2`).
    fn parse_addr(&mut self, p: &mut Parser<'_>) -> Result<Option<Range>, String> {
        let idx = self.ensure_current();
        let mut lhs = self.parse_add_sub(p, idx)?;
        loop {
            p.skip_spaces();
            match p.peek() {
                Some(',') => {
                    p.next_char();
                    let a1 = lhs.unwrap_or(Range::new(0, 0));
                    let a2 = self.parse_add_sub(p, idx)?.unwrap_or_else(|| {
                        let len = self.files[idx].text.len();
                        Range::new(len, len)
                    });
                    lhs = Some(Range::new(a1.start.min(a2.end), a2.end));
                }
                Some(';') => {
                    p.next_char();
                    let a1 = lhs.unwrap_or(Range::new(0, 0));
                    self.files[idx].dot = a1;
                    let a2 = self.parse_add_sub(p, idx)?.unwrap_or_else(|| {
                        let len = self.files[idx].text.len();
                        Range::new(len, len)
                    });
                    lhs = Some(Range::new(a1.start.min(a2.end), a2.end));
                }
                _ => break,
            }
        }
        Ok(lhs)
    }

    fn parse_add_sub(&mut self, p: &mut Parser<'_>, idx: usize) -> Result<Option<Range>, String> {
        let mut base = self.parse_simple_addr(p, idx, None)?;
        loop {
            p.skip_spaces();
            match p.peek() {
                Some('+') => {
                    p.next_char();
                    let cur = base.unwrap_or(self.files[idx].dot);
                    let rhs = self.parse_simple_addr(p, idx, Some((cur.end, true)))?;
                    base = Some(rhs.unwrap_or_else(|| next_line_after(&self.files[idx].text, cur.end)));
                }
                Some('-') => {
                    p.next_char();
                    let cur = base.unwrap_or(self.files[idx].dot);
                    let rhs = self.parse_simple_addr(p, idx, Some((cur.start, false)))?;
                    base = Some(rhs.unwrap_or_else(|| prev_line_before(&self.files[idx].text, cur.start)));
                }
                _ => break,
            }
        }
        Ok(base)
    }

    fn parse_simple_addr(
        &mut self,
        p: &mut Parser<'_>,
        idx: usize,
        relative: Option<(usize, bool)>,
    ) -> Result<Option<Range>, String> {
        p.skip_spaces();
        let Some(ch) = p.peek() else {
            return Ok(None);
        };
        match ch {
            '.' => {
                p.next_char();
                Ok(Some(self.files[idx].dot))
            }
            '$' => {
                p.next_char();
                let len = self.files[idx].text.len();
                Ok(Some(Range::new(len, len)))
            }
            '\'' => {
                p.next_char();
                Ok(Some(self.files[idx].mark))
            }
            '#' => {
                p.next_char();
                let n = p.read_uint().unwrap_or(0);
                let text = &self.files[idx].text;
                if let Some((base_byte, forward)) = relative {
                    let base_c = text[..base_byte.min(text.len())].chars().count();
                    let target_c = if forward {
                        base_c.saturating_add(n)
                    } else {
                        base_c.saturating_sub(n)
                    };
                    let b = char_to_byte(text, target_c);
                    Ok(Some(Range::new(b, b)))
                } else {
                    let b = char_to_byte(text, n);
                    Ok(Some(Range::new(b, b)))
                }
            }
            '0'..='9' => {
                let n = p.read_uint().unwrap_or(0);
                let text = &self.files[idx].text;
                if let Some((base_byte, forward)) = relative {
                    let base_line = line_of_byte(text, base_byte);
                    let target = if forward {
                        base_line.saturating_add(n)
                    } else {
                        base_line.saturating_sub(n)
                    };
                    Ok(Some(line_range(text, target)))
                } else {
                    Ok(Some(line_range(text, n)))
                }
            }
            '/' | '?' => {
                let forward = ch == '/';
                p.next_char();
                let raw = p.read_delimited(ch);
                let pat = if raw.is_empty() {
                    self.last_re.clone()
                } else {
                    self.last_re = raw;
                    self.last_re.clone()
                };
                let prog = regcomp(pat.as_bytes()).map_err(|_| String::from("bad regexp"))?;
                let text = &self.files[idx].text;
                let from = relative.map_or(
                    if forward {
                        self.files[idx].dot.end
                    } else {
                        self.files[idx].dot.start
                    },
                    |(pos, _)| pos,
                );
                let found = if forward {
                    search_forward(text, from, &prog)
                } else {
                    search_backward(text, from, &prog)
                };
                found
                    .map(Some)
                    .ok_or_else(|| format!("address regexp not found: {pat}"))
            }
            _ => Ok(None),
        }
    }
}

/// Evaluates an address string against a buffer (used by `samterm` and plumber).
pub fn eval_address(session: &mut SamSession, addr: &str) -> Result<Option<Range>, String> {
    let mut p = Parser::new(addr);
    session.parse_addr(&mut p)
}

fn collect_xy_ranges(text: &str, start: usize, end: usize, prog: &regexp::Reprog, is_x: bool) -> Vec<Range> {
    let hay = &text[start..end];
    let mut matches = Vec::new();
    let mut pos = 0usize;
    while pos <= hay.len() {
        let mut subs = [Resub::default(); NSUBEXP];
        if regexec(prog, &hay.as_bytes()[pos..], &mut subs) == 0 {
            break;
        }
        let (Some(sp), Some(ep)) = (subs[0].sp, subs[0].ep) else {
            break;
        };
        let ms = pos + sp;
        let me = pos + ep;
        matches.push(Range::new(start + ms, start + me));
        if me > pos {
            pos = me;
        } else if let Some(ch) = hay[pos..].chars().next() {
            pos += ch.len_utf8();
        } else {
            break;
        }
    }
    if is_x {
        matches
    } else {
        let mut between = Vec::new();
        let mut cur = start;
        for m in matches {
            between.push(Range::new(cur, m.start));
            cur = m.end;
        }
        between.push(Range::new(cur, end));
        between
    }
}

fn search_forward(text: &str, from: usize, prog: &regexp::Reprog) -> Option<Range> {
    let start = clamp_char_boundary(text, from.min(text.len()));
    let mut subs = [Resub::default(); NSUBEXP];
    if regexec(prog, &text.as_bytes()[start..], &mut subs) != 0
        && let (Some(sp), Some(ep)) = (subs[0].sp, subs[0].ep)
    {
        return Some(Range::new(start + sp, start + ep));
    }
    if start > 0
        && regexec(prog, text.as_bytes(), &mut subs) != 0
        && let (Some(sp), Some(ep)) = (subs[0].sp, subs[0].ep)
    {
        return Some(Range::new(sp, ep));
    }
    None
}

fn search_backward(text: &str, from: usize, prog: &regexp::Reprog) -> Option<Range> {
    let limit = clamp_char_boundary(text, from.min(text.len()));
    let all = collect_xy_ranges(text, 0, text.len(), prog, true);
    all.iter()
        .rev()
        .find(|r| r.end <= limit)
        .or_else(|| all.last())
        .copied()
}

fn expand_repl(repl: &str, hay: &[u8], subs: &[Resub; NSUBEXP], out: &mut String) {
    let mut chars = repl.chars();
    while let Some(c) = chars.next() {
        match c {
            '&' => {
                if let (Some(sp), Some(ep)) = (subs[0].sp, subs[0].ep)
                    && ep >= sp
                    && ep <= hay.len()
                {
                    out.push_str(&String::from_utf8_lossy(&hay[sp..ep]));
                }
            }
            '\\' => match chars.next() {
                Some('n') => out.push('\n'),
                Some('t') => out.push('\t'),
                Some(d @ '0'..='9') => {
                    let i = (d as usize) - ('0' as usize);
                    if i < NSUBEXP
                        && let (Some(sp), Some(ep)) = (subs[i].sp, subs[i].ep)
                        && ep >= sp
                        && ep <= hay.len()
                    {
                        out.push_str(&String::from_utf8_lossy(&hay[sp..ep]));
                    }
                }
                Some(other) => out.push(other),
                None => out.push('\\'),
            },
            other => out.push(other),
        }
    }
}

fn line_range(text: &str, line: usize) -> Range {
    if line == 0 {
        return Range::new(0, 0);
    }
    let mut cur = 1usize;
    let mut start = 0usize;
    for (idx, b) in text.bytes().enumerate() {
        if b == b'\n' {
            if cur == line {
                return Range::new(start, idx + 1);
            }
            cur += 1;
            start = idx + 1;
        }
    }
    if cur == line {
        Range::new(start, text.len())
    } else {
        Range::new(text.len(), text.len())
    }
}

fn line_of_byte(text: &str, byte_off: usize) -> usize {
    let lim = byte_off.min(text.len());
    let mut lines = 1usize;
    for &b in &text.as_bytes()[..lim] {
        if b == b'\n' {
            lines += 1;
        }
    }
    lines
}

fn next_line_after(text: &str, pos: usize) -> Range {
    let line = line_of_byte(text, pos);
    line_range(text, line + 1)
}

fn prev_line_before(text: &str, pos: usize) -> Range {
    let line = line_of_byte(text, pos);
    line_range(text, line.saturating_sub(1))
}

fn char_to_byte(text: &str, char_idx: usize) -> usize {
    text.char_indices().nth(char_idx).map_or(text.len(), |(b, _)| b)
}

fn clamp_char_boundary(s: &str, mut idx: usize) -> usize {
    idx = idx.min(s.len());
    while idx > 0 && !s.is_char_boundary(idx) {
        idx -= 1;
    }
    idx
}

fn shift_pos(pos: usize, delta: isize) -> usize {
    if delta >= 0 {
        pos.saturating_add(usize::try_from(delta).unwrap_or(0))
    } else {
        pos.saturating_sub(usize::try_from(-delta).unwrap_or(0))
    }
}

struct Parser<'a> {
    src: &'a str,
    pos: usize,
}

impl<'a> Parser<'a> {
    const fn new(src: &'a str) -> Self {
        Self { src, pos: 0 }
    }

    const fn eof(&self) -> bool {
        self.pos >= self.src.len()
    }

    fn peek(&self) -> Option<char> {
        self.src[self.pos..].chars().next()
    }

    fn next_char(&mut self) -> Option<char> {
        let ch = self.peek()?;
        self.pos += ch.len_utf8();
        Some(ch)
    }

    fn eat_if(&mut self, expected: char) -> bool {
        if self.peek() == Some(expected) {
            self.next_char();
            true
        } else {
            false
        }
    }

    fn skip_spaces(&mut self) {
        while matches!(self.peek(), Some(' ' | '\t')) {
            self.next_char();
        }
    }

    fn skip_ws_and_newlines(&mut self) {
        while matches!(self.peek(), Some(' ' | '\t' | '\r' | '\n')) {
            self.next_char();
        }
    }

    fn eat_to_eol(&mut self) {
        while let Some(c) = self.next_char() {
            if c == '\n' {
                break;
            }
        }
    }

    fn read_rest_of_line(&mut self) -> String {
        let mut s = String::new();
        while let Some(c) = self.next_char() {
            if c == '\n' {
                break;
            }
            if c != '\r' {
                s.push(c);
            }
        }
        s
    }

    fn read_uint(&mut self) -> Option<usize> {
        let start = self.pos;
        while self.peek().is_some_and(|c| c.is_ascii_digit()) {
            self.next_char();
        }
        if self.pos == start {
            None
        } else {
            self.src[start..self.pos].parse().ok()
        }
    }

    fn read_delimited(&mut self, delim: char) -> String {
        let mut out = String::new();
        while let Some(c) = self.next_char() {
            if c == delim || c == '\n' {
                return out;
            }
            if c == '\\' {
                match self.next_char() {
                    Some('n') => out.push('\n'),
                    Some('t') => out.push('\t'),
                    Some(next) if next == delim => out.push(delim),
                    Some(next) => {
                        out.push('\\');
                        out.push(next);
                    }
                    None => out.push('\\'),
                }
            } else {
                out.push(c);
            }
        }
        out
    }

    fn read_text_arg(&mut self) -> String {
        self.skip_spaces();
        match self.peek() {
            Some('\n') | None => {
                self.eat_if('\n');
                let mut out = String::new();
                while !self.eof() {
                    let line = self.read_rest_of_line();
                    if line == "." {
                        break;
                    }
                    out.push_str(&line);
                    out.push('\n');
                }
                out
            }
            Some(delim) => {
                self.next_char();
                let mut out = String::new();
                while let Some(c) = self.next_char() {
                    if c == delim || c == '\n' {
                        break;
                    }
                    if c == '\\' {
                        match self.next_char() {
                            Some('n') => out.push('\n'),
                            Some('t') => out.push('\t'),
                            Some(other) => out.push(other),
                            None => out.push('\\'),
                        }
                    } else {
                        out.push(c);
                    }
                }
                self.eat_if('\n');
                out
            }
        }
    }

    fn read_brace_block(&mut self) -> Result<String, String> {
        let mut depth = 1usize;
        let mut out = String::new();
        while let Some(c) = self.next_char() {
            match c {
                '{' => {
                    depth += 1;
                    out.push(c);
                }
                '}' => {
                    depth -= 1;
                    if depth == 0 {
                        self.eat_if('\n');
                        return Ok(out);
                    }
                    out.push(c);
                }
                _ => out.push(c),
            }
        }
        Err(String::from("unclosed { block"))
    }

    fn read_subcommand(&mut self) -> Result<String, String> {
        self.skip_spaces();
        if self.peek() == Some('{') {
            self.next_char();
            let inner = self.read_brace_block()?;
            Ok(format!("{{{inner}}}"))
        } else {
            Ok(self.read_rest_of_line())
        }
    }
}

/// In-memory `SamIo` useful for tests and embedded execution.
#[derive(Debug, Default)]
pub struct MemIo {
    pub files: Vec<(String, String)>,
    pub out: String,
}

impl MemIo {
    pub fn add_file(&mut self, name: &str, text: &str) {
        if let Some((_, t)) = self.files.iter_mut().find(|(n, _)| n == name) {
            *t = String::from(text);
        } else {
            self.files.push((String::from(name), String::from(text)));
        }
    }

    #[must_use]
    pub fn file(&self, name: &str) -> Option<&str> {
        self.files.iter().find(|(n, _)| n == name).map(|(_, t)| t.as_str())
    }
}

impl SamIo for MemIo {
    fn read_file(&mut self, path: &str) -> Result<String, String> {
        self.file(path)
            .map(String::from)
            .ok_or_else(|| format!("file not found: {path}"))
    }

    fn write_file(&mut self, path: &str, data: &str) -> Result<(), String> {
        self.add_file(path, data);
        Ok(())
    }

    fn run_shell(&mut self, _cmd: &str, stdin: Option<&str>) -> Result<String, String> {
        Ok(String::from(stdin.unwrap_or("")))
    }

    fn output(&mut self, text: &str) {
        self.out.push_str(text);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn structural_x_change_and_undo() {
        let mut io = MemIo::default();
        io.add_file("a.txt", "alpha\nbeta\ngamma\nbeta\n");
        let mut s = SamSession::new();
        s.open_file("a.txt", &mut io);

        s.exec(",x/beta/c/BETA/\n", &mut io).unwrap();
        assert_eq!(s.cur_buf().unwrap().text, "alpha\nBETA\ngamma\nBETA\n");

        s.exec("u 2\n", &mut io).unwrap();
        assert_eq!(s.cur_buf().unwrap().text, "alpha\nbeta\ngamma\nbeta\n");
    }

    #[test]
    fn guard_g_v_and_compound_braces() {
        let mut io = MemIo::default();
        io.add_file("code.rs", "let a = 1;\n// skip\nlet b = 2;\n");
        let mut s = SamSession::new();
        s.open_file("code.rs", &mut io);

        s.exec(",x/.*\\n/v/^\\/\\//s/let/const/\n", &mut io).unwrap();
        assert_eq!(s.cur_buf().unwrap().text, "const a = 1;\n// skip\nconst b = 2;\n");

        io.out.clear();
        s.exec("1,2{p\n=\n}\n", &mut io).unwrap();
        assert_eq!(io.out, "const a = 1;\n// skip\n1,2\n");
    }

    #[test]
    fn y_between_matches_and_multi_file_big_x() {
        let mut io = MemIo::default();
        io.add_file("one.txt", "foo:bar:baz");
        io.add_file("two.txt", "123");
        let mut s = SamSession::new();
        s.open_file("one.txt", &mut io);
        s.open_file("two.txt", &mut io);

        s.exec("b one.txt\n,y/:/a/!/\n", &mut io).unwrap();
        assert_eq!(s.cur_buf().unwrap().text, "foo!:bar!:baz!");

        s.exec("X/\\.txt/w\n", &mut io).unwrap();
        assert_eq!(io.file("one.txt"), Some("foo!:bar!:baz!"));
        assert_eq!(io.file("two.txt"), Some("123"));
    }

    #[test]
    fn addresses_move_copy_and_append() {
        let mut io = MemIo::default();
        io.add_file("f.txt", "l1\nl2\nl3\n");
        let mut s = SamSession::new();
        s.open_file("f.txt", &mut io);

        s.exec("1m3\n", &mut io).unwrap();
        assert_eq!(s.cur_buf().unwrap().text, "l2\nl3\nl1\n");

        s.exec("2t0\n", &mut io).unwrap();
        assert_eq!(s.cur_buf().unwrap().text, "l3\nl2\nl3\nl1\n");

        s.exec("/l2/a/ (ok)/\n", &mut io).unwrap();
        assert_eq!(s.cur_buf().unwrap().text, "l3\nl2 (ok)\nl3\nl1\n");
    }
}

//! `diff` core, ported from 9front's `/sys/src/cmd/diff` (`diffreg.c` and
//! `diffio.c`): Harold Stone's / Hunt-McIlroy longest common subsequence
//! algorithm, binary-file heuristic, whitespace modes (`-b`, `-w`), and all
//! output formats (normal, `-e`, `-f`, `-n`, `-c`, `-a`, `-u`, `-m`).

#![cfg_attr(not(test), no_std)]

extern crate alloc;

use alloc::vec;
use alloc::vec::Vec;
use core::fmt::Write as _;

/// Output format selected by flags (last one wins, as in 9front `diff.c`).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum Mode {
    /// Default normal diff (`1,2c3,4`).
    #[default]
    Normal,
    /// `-e`: ed script (reverse order).
    Ed,
    /// `-f`: forward ed script.
    ForwardEd,
    /// `-n`: Plan 9 `file1:range verb file2:range`.
    Named,
    /// `-c`: Plan 9 context diff (3 lines of context).
    Context,
    /// `-a`: entire file in context format.
    All,
    /// `-u`: unified diff (`---`/`+++`/`@@`).
    Unified,
}

impl Mode {
    /// The single-letter flag for `-m` headers, or `None` for normal mode.
    #[must_use]
    pub const fn flag_char(self) -> Option<char> {
        match self {
            Mode::Normal => None,
            Mode::Ed => Some('e'),
            Mode::ForwardEd => Some('f'),
            Mode::Named => Some('n'),
            Mode::Context => Some('c'),
            Mode::All => Some('a'),
            Mode::Unified => Some('u'),
        }
    }
}

/// Whitespace comparison mode (`-b` and `-w`).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum BlankMode {
    #[default]
    Exact,
    /// `-b`: coalesce runs of whitespace, ignore trailing whitespace.
    Coalesce,
    /// `-w`: ignore all whitespace.
    IgnoreAll,
}

/// Options controlling a diff run.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Options {
    pub mode: Mode,
    pub blank: BlankMode,
    pub recursive: bool,
    pub multi: bool,
}

/// Context lines shown around each change in `-c` and `-u` modes.
const CONTEXT_LINES: isize = 3;

/// Maximum UTF-8 sequence length, matching Plan 9's `UTFmax`.
const UTF_MAX: usize = 4;

/// A hashed line entry (1-based `serial`, matching 9front `Line`).
#[derive(Debug, Clone, Copy, Default)]
struct Line {
    serial: usize,
    value: i32,
}

/// A candidate LCS node (9front `Cand`).
#[derive(Debug, Clone, Copy)]
struct Cand {
    x: usize,
    y: usize,
    pred: usize,
}

/// A recorded change hunk for `-c`, `-a`, and `-u` modes.
#[derive(Debug, Clone, Copy)]
struct Change {
    oldx: isize,
    oldy: isize,
    newx: isize,
    newy: isize,
}

fn is_c_space(b: u8) -> bool {
    matches!(b, b' ' | b'\t' | b'\n' | b'\r' | 0x0b | 0x0c)
}

/// 9front's binary-file heuristic (`diffio.c:121-134`): inspect the first
/// 1024 bytes up to `nbytes - UTFmax` and treat as binary if any decoded rune
/// is NUL or in `0x80..=0xa0`.
#[must_use]
pub fn is_binary(data: &[u8]) -> bool {
    let nbytes = data.len().min(1024);
    let limit = nbytes.saturating_sub(UTF_MAX);
    let mut i = 0;
    while i < limit {
        let (r, w) = r::utf::decode(&data[i..nbytes]);
        let code = u32::from(r);
        if code == 0 || (code > 0x7f && code <= 0xa0) {
            return true;
        }
        i += w.max(1);
    }
    false
}

/// Splits `data` into lines, each including its trailing `\n` if present.
fn split_lines(data: &[u8]) -> Vec<&[u8]> {
    if data.is_empty() {
        return Vec::new();
    }
    data.split_inclusive(|&b| b == b'\n').collect()
}

/// 9front's `readhash` (`diffio.c:46-99`) on a single line.
fn hash_line(line: &[u8], blank: BlankMode) -> i32 {
    let mut sum: i64 = 1;
    let mut shift: u32 = 0;
    match blank {
        BlankMode::Exact => {
            for &b in line {
                let s = i64::from(i8::from_ne_bytes([b]));
                sum = sum.wrapping_add(s << (shift & 15));
                shift = shift.wrapping_add(7);
            }
        }
        BlankMode::Coalesce => {
            let mut space = false;
            for &b in line {
                if is_c_space(b) {
                    space = true;
                    continue;
                }
                if space {
                    shift = shift.wrapping_add(7);
                    space = false;
                }
                let s = i64::from(i8::from_ne_bytes([b]));
                sum = sum.wrapping_add(s << (shift & 15));
                shift = shift.wrapping_add(7);
            }
        }
        BlankMode::IgnoreAll => {
            for &b in line {
                if is_c_space(b) {
                    continue;
                }
                let s = i64::from(i8::from_ne_bytes([b]));
                sum = sum.wrapping_add(s << (shift & 15));
                shift = shift.wrapping_add(7);
            }
        }
    }
    let low = sum & 0xffff;
    let high = sum >> 16;
    let folded = low.wrapping_add(high);
    #[allow(clippy::cast_possible_truncation)] // exact 16-bit signed fold as C's `(short)low + (short)high`
    let res = i32::from((folded & 0xffff) as i16) + i32::from((folded >> 16) as i16);
    res
}

/// 9front's `squishspace` (`diffio.c:147-165`) for exact verification after
/// hash matching.
fn squish_space(line: &[u8], blank: BlankMode) -> Vec<u8> {
    let mut out = Vec::with_capacity(line.len());
    let mut space = false;
    for &b in line {
        if is_c_space(b) {
            space = true;
            continue;
        }
        if space && blank == BlankMode::Coalesce {
            out.push(b' ');
            space = false;
        }
        out.push(b);
    }
    out
}

fn lines_equal(a: &[u8], b: &[u8], blank: BlankMode) -> bool {
    match blank {
        BlankMode::Exact => a == b,
        BlankMode::Coalesce | BlankMode::IgnoreAll => squish_space(a, blank) == squish_space(b, blank),
    }
}

/// Builds Hunt-McIlroy equivalence classes for `sfile0` and `sfile1` (both
/// sorted by `(value, serial)`): `member[p]` is `sfile1[p - 1].serial`, negated
/// on the last entry of each equal-hash run; `class[x]` is the first 1-based
/// index into `member` matching line `x` of file 0, or 0 if none.
fn build_member_and_class(sfile0: &[Line], sfile1: &[Line]) -> (Vec<isize>, Vec<usize>) {
    let n0 = sfile0.len();
    let n1 = sfile1.len();
    let mut member = vec![0isize; n1 + 2];
    for idx in 1..=n1 {
        #[allow(clippy::cast_possible_wrap)]
        let mut serial = sfile1[idx - 1].serial as isize;
        if idx == n1 || sfile1[idx].value != sfile1[idx - 1].value {
            serial = -serial;
        }
        member[idx] = serial;
    }
    let mut class = vec![0usize; n0 + 2];
    let mut i0 = 0usize;
    let mut i1 = 0usize;
    while i0 < n0 && i1 < n1 {
        match sfile0[i0].value.cmp(&sfile1[i1].value) {
            core::cmp::Ordering::Less => i0 += 1,
            core::cmp::Ordering::Greater => i1 += 1,
            core::cmp::Ordering::Equal => {
                let val = sfile0[i0].value;
                let start = i1 + 1;
                while i0 < n0 && sfile0[i0].value == val {
                    class[sfile0[i0].serial] = start;
                    i0 += 1;
                }
                while i1 < n1 && sfile1[i1].value == val {
                    i1 += 1;
                }
            }
        }
    }
    (member, class)
}

/// Binary search in `klist[low..=high]` for the largest index whose `y < target_y`
/// (9front `search`, `diffreg.c:219`).
fn search(clist: &[Cand], klist: &[usize], low: usize, high: usize, y: usize) -> Option<usize> {
    if clist[klist[low]].y >= y {
        return None;
    }
    let mut lo = low;
    let mut hi = high;
    while hi - lo > 1 {
        let mid = usize::midpoint(lo, hi);
        if clist[klist[mid]].y < y {
            lo = mid;
        } else {
            hi = mid;
        }
    }
    if clist[klist[hi]].y < y {
        Some(hi)
    } else if clist[klist[lo]].y < y {
        Some(lo)
    } else {
        None
    }
}

/// Stone's candidate loop on the pruned middle ranges.
fn stone(class: &[usize], slen0: usize, slen1: usize, member: &[isize]) -> (Vec<Cand>, usize) {
    let mut clist = Vec::with_capacity(slen0 + 2);
    clist.push(Cand { x: 0, y: 0, pred: 0 });
    clist.push(Cand {
        x: slen0 + 1,
        y: slen1 + 1,
        pred: 0,
    });
    let mut klist = vec![0usize; slen0 + 2];
    klist[0] = 0;
    klist[1] = 1;
    let mut max_k = 0usize;

    for (line_x, &start_j) in class.iter().enumerate().take(slen0 + 1).skip(1) {
        if start_j == 0 {
            continue;
        }
        let mut j = start_j;
        let mut prev_l = 0usize;
        let mut prev_cand = klist[0];
        loop {
            let raw = member[j];
            let y = raw.unsigned_abs();
            let mut cur_l = prev_l;
            if y > clist[klist[cur_l]].y {
                if let Some(found) = search(&clist, &klist, cur_l, max_k + 1, y) {
                    cur_l = found;
                }
                if clist[klist[cur_l + 1]].y > y {
                    let newc = clist.len();
                    clist.push(Cand {
                        x: line_x,
                        y,
                        pred: klist[cur_l],
                    });
                    klist[prev_l] = prev_cand;
                    prev_l = cur_l + 1;
                    prev_cand = newc;
                    if cur_l == max_k {
                        max_k += 1;
                        klist[max_k + 1] = 1;
                        break;
                    }
                }
            }
            if raw < 0 {
                break;
            }
            j += 1;
        }
        klist[prev_l] = prev_cand;
    }
    let head = klist[max_k];
    (clist, head)
}

/// Harold Stone's LCS algorithm (9front `stone`, `diffreg.c:72-145`).
/// Returns `J[1..=len0]` where `J[i] = j` (1-based) if line `i` of file 0
/// matches line `j` of file 1, else `0`.
fn compute_lcs(lines0: &[&[u8]], lines1: &[&[u8]], blank: BlankMode) -> Vec<usize> {
    let len0 = lines0.len();
    let len1 = lines1.len();

    let h0: Vec<i32> = lines0.iter().map(|l| hash_line(l, blank)).collect();
    let h1: Vec<i32> = lines1.iter().map(|l| hash_line(l, blank)).collect();

    // Prune matching prefix and suffix (9front `prune`, `diffreg.c:24`).
    let mut pref = 0usize;
    while pref < len0 && pref < len1 && h0[pref] == h1[pref] {
        pref += 1;
    }
    let mut suff = 0usize;
    while suff < len0 - pref && suff < len1 - pref && h0[len0 - 1 - suff] == h1[len1 - 1 - suff] {
        suff += 1;
    }

    let slen0 = len0 - pref - suff;
    let slen1 = len1 - pref - suff;

    let mut j_map = vec![0usize; len0 + 2];
    for (i, slot) in j_map.iter_mut().enumerate().take(pref + 1).skip(1) {
        *slot = i;
    }
    for s in 0..suff {
        j_map[len0 - s] = len1 - s;
    }

    if slen0 > 0 && slen1 > 0 {
        let mut sfile0: Vec<Line> = (1..=slen0)
            .map(|i| Line {
                serial: i,
                value: h0[pref + i - 1],
            })
            .collect();
        let mut sfile1: Vec<Line> = (1..=slen1)
            .map(|i| Line {
                serial: i,
                value: h1[pref + i - 1],
            })
            .collect();

        sfile0.sort_by_key(|l| (l.value, l.serial));
        sfile1.sort_by_key(|l| (l.value, l.serial));

        let (member, class) = build_member_and_class(&sfile0, &sfile1);
        let (clist, mut idx) = stone(&class, slen0, slen1, &member);
        while idx != 0 {
            let c = clist[idx];
            j_map[c.x + pref] = c.y + pref;
            idx = c.pred;
        }
    }

    // Verify every matched pair against actual line content (9front `check`).
    for i in 1..=len0 {
        let j = j_map[i];
        if j != 0 && !lines_equal(lines0[i - 1], lines1[j - 1], blank) {
            j_map[i] = 0;
        }
    }

    j_map
}

struct Emitter<'a, W: r::Write> {
    opts: Options,
    file1: &'a str,
    file2: &'a str,
    lines0: &'a [&'a [u8]],
    lines1: &'a [&'a [u8]],
    out: &'a mut W,
    anychange: bool,
    firstchange: bool,
    changes: Vec<Change>,
}

impl<W: r::Write> Emitter<'_, W> {
    fn write_str(&mut self, s: &str) {
        let _ = self.out.write_all(s.as_bytes());
    }

    fn write_bytes(&mut self, b: &[u8]) {
        let _ = self.out.write_all(b);
    }

    fn range(&mut self, a: isize, b: isize, sep: &str) {
        let mut buf = alloc::string::String::new();
        let _ = write!(buf, "{}", if a > b { b } else { a });
        if a < b {
            let _ = write!(buf, "{sep}{b}");
        }
        self.write_str(&buf);
    }

    fn fetch(&mut self, which: usize, a: isize, b: isize, prefix: &str) {
        let lines = if which == 0 { self.lines0 } else { self.lines1 };
        #[allow(clippy::cast_possible_wrap)]
        let maxb = lines.len() as isize;
        let a = a.max(1);
        let b = b.min(maxb);
        if a > maxb || a > b {
            return;
        }
        for idx in a..=b {
            #[allow(clippy::cast_sign_loss)]
            let line = lines[(idx - 1) as usize];
            self.write_str(prefix);
            self.write_bytes(line);
            if line.last() != Some(&b'\n') {
                self.write_str("\n\\ No newline at end of file\n");
            }
        }
    }

    fn change(&mut self, a: isize, b: isize, c: isize, d: isize) {
        if a > b && c > d {
            return;
        }
        self.anychange = true;
        if self.opts.multi && !self.firstchange {
            self.write_str("diff ");
            if let Some(ch) = self.opts.mode.flag_char() {
                let flag = [b'-', ch as u8, b' '];
                self.write_bytes(&flag);
            }
            self.write_str(self.file1);
            self.write_str(" ");
            self.write_str(self.file2);
            self.write_str("\n");
            self.firstchange = true;
        }
        let verb = if a > b {
            "a"
        } else if c > d {
            "d"
        } else {
            "c"
        };
        match self.opts.mode {
            Mode::Ed => {
                self.range(a, b, ",");
                self.write_str(verb);
            }
            Mode::Normal => {
                self.range(a, b, ",");
                self.write_str(verb);
                self.range(c, d, ",");
            }
            Mode::Named => {
                self.write_str(self.file1);
                self.write_str(":");
                self.range(a, b, ",");
                self.write_str(" ");
                self.write_str(verb);
                self.write_str(" ");
                self.write_str(self.file2);
                self.write_str(":");
                self.range(c, d, ",");
            }
            Mode::ForwardEd => {
                self.write_str(verb);
                self.range(a, b, " ");
            }
            Mode::Context | Mode::All | Mode::Unified => {
                self.changes.push(Change {
                    oldx: a,
                    oldy: b,
                    newx: c,
                    newy: d,
                });
                return;
            }
        }
        self.write_str("\n");
        if matches!(self.opts.mode, Mode::Normal | Mode::Named) {
            self.fetch(0, a, b, "< ");
            if a <= b && c <= d {
                self.write_str("---\n");
            }
        }
        let new_prefix = if matches!(self.opts.mode, Mode::Normal | Mode::Named) {
            "> "
        } else {
            ""
        };
        self.fetch(1, c, d, new_prefix);
        if !matches!(self.opts.mode, Mode::Normal | Mode::Named) && c <= d {
            self.write_str(".\n");
        }
    }

    fn changeset(&self, mut i: usize) -> usize {
        while i + 1 < self.changes.len() && self.changes[i].oldy + 1 + 2 * CONTEXT_LINES > self.changes[i + 1].oldx {
            i += 1;
        }
        (i + 1).min(self.changes.len())
    }

    fn flush_changes(&mut self) {
        if self.changes.is_empty() {
            return;
        }
        #[allow(clippy::cast_possible_wrap)]
        let len0 = self.lines0.len() as isize;
        #[allow(clippy::cast_possible_wrap)]
        let len1 = self.lines1.len() as isize;
        let mut hdr = false;
        let mut idx = 0usize;
        while idx < self.changes.len() {
            let mut end = self.changeset(idx);
            let (old_lo, old_hi, new_lo, new_hi) = if self.opts.mode == Mode::All {
                end = self.changes.len();
                (1, len0, 1, len1)
            } else {
                (
                    (self.changes[idx].oldx - CONTEXT_LINES).max(1),
                    (self.changes[end - 1].oldy + CONTEXT_LINES).min(len0),
                    (self.changes[idx].newx - CONTEXT_LINES).max(1),
                    (self.changes[end - 1].newy + CONTEXT_LINES).min(len1),
                )
            };
            if self.opts.mode == Mode::Unified {
                if !hdr {
                    self.write_str("--- ");
                    self.write_str(self.file1);
                    self.write_str("\n+++ ");
                    self.write_str(self.file2);
                    self.write_str("\n");
                    hdr = true;
                }
                let mut buf = alloc::string::String::new();
                let _ = writeln!(
                    buf,
                    "@@ -{old_lo},{} +{new_lo},{} @@",
                    old_hi - old_lo + 1,
                    new_hi - new_lo + 1
                );
                self.write_str(&buf);
            } else {
                self.write_str(self.file1);
                self.write_str(":");
                self.range(old_lo, old_hi, ",");
                self.write_str(" - ");
                self.write_str(self.file2);
                self.write_str(":");
                self.range(new_lo, new_hi, ",");
                self.write_str("\n");
            }
            let (p_ctx, p_old, p_new) = if self.opts.mode == Mode::Unified {
                (" ", "-", "+")
            } else {
                ("  ", "- ", "+ ")
            };
            let mut at = old_lo;
            while idx < end {
                let ch = self.changes[idx];
                self.fetch(0, at, ch.oldx - 1, p_ctx);
                self.fetch(0, ch.oldx, ch.oldy, p_old);
                self.fetch(1, ch.newx, ch.newy, p_new);
                at = ch.oldy + 1;
                idx += 1;
            }
            self.fetch(0, at, old_hi, p_ctx);
        }
        self.changes.clear();
    }
}

/// Diffs two files given their display names and byte contents, writing output
/// to `out`. Returns `true` if any textual difference was emitted (`anychange`).
pub fn diff_bytes<W: r::Write>(
    opts: Options,
    file1: &str,
    data1: &[u8],
    file2: &str,
    data2: &[u8],
    out: &mut W,
) -> bool {
    if is_binary(data1) || is_binary(data2) {
        if data1 != data2 {
            let _ = out.write_all(b"binary files ");
            let _ = out.write_all(file1.as_bytes());
            let _ = out.write_all(b" ");
            let _ = out.write_all(file2.as_bytes());
            let _ = out.write_all(b" differ\n");
            return true;
        }
        return false;
    }

    let lines0 = split_lines(data1);
    let lines1 = split_lines(data2);
    let m = lines0.len();
    let n = lines1.len();

    let mut j_map = compute_lcs(&lines0, &lines1, opts.blank);
    j_map[0] = 0;
    j_map[m + 1] = n + 1;

    let mut em = Emitter {
        opts,
        file1,
        file2,
        lines0: &lines0,
        lines1: &lines1,
        out,
        anychange: false,
        firstchange: false,
        changes: Vec::new(),
    };

    #[allow(clippy::cast_possible_wrap)]
    if opts.mode == Mode::Ed {
        let mut i0 = m;
        while i0 >= 1 {
            while i0 >= 1 && j_map[i0] == j_map[i0 + 1] - 1 && j_map[i0] != 0 {
                i0 -= 1;
            }
            if i0 == 0 {
                break;
            }
            let j0 = j_map[i0 + 1] - 1;
            let mut i1 = i0 + 1;
            while i1 > 1 && j_map[i1 - 1] == 0 {
                i1 -= 1;
            }
            let j1 = j_map[i1 - 1] + 1;
            j_map[i1] = j1;
            em.change(i1 as isize, i0 as isize, j1 as isize, j0 as isize);
            i0 = i1 - 1;
        }
    } else {
        let mut i0 = 1usize;
        while i0 <= m {
            while i0 <= m && j_map[i0] == j_map[i0 - 1] + 1 {
                i0 += 1;
            }
            let j0 = j_map[i0 - 1] + 1;
            let mut i1 = i0 - 1;
            while i1 < m && j_map[i1 + 1] == 0 {
                i1 += 1;
            }
            let j1 = j_map[i1 + 1] - 1;
            j_map[i1] = j1;
            em.change(i0 as isize, i1 as isize, j0 as isize, j1 as isize);
            i0 = i1 + 1;
        }
    }

    if m == 0 {
        #[allow(clippy::cast_possible_wrap)]
        em.change(1, 0, 1, n as isize);
    }
    em.flush_changes();
    em.anychange
}

#[cfg(test)]
mod tests {
    use super::*;
    use alloc::string::String;

    fn run(opts: Options, a: &[u8], b: &[u8]) -> (String, bool) {
        let mut out = Vec::new();
        let changed = diff_bytes(opts, "a", a, "b", b, &mut out);
        (String::from_utf8(out).unwrap(), changed)
    }

    #[test]
    fn identical_and_empty() {
        let (out, ch) = run(Options::default(), b"hello\nworld\n", b"hello\nworld\n");
        assert!(!ch);
        assert_eq!(out, "");

        let (out, ch) = run(Options::default(), b"", b"");
        assert!(!ch);
        assert_eq!(out, "");

        let (out, ch) = run(Options::default(), b"", b"one\ntwo\n");
        assert!(ch);
        assert_eq!(out, "0a1,2\n> one\n> two\n");

        let (out, ch) = run(Options::default(), b"one\ntwo\n", b"");
        assert!(ch);
        assert_eq!(out, "1,2d0\n< one\n< two\n");
    }

    #[test]
    fn normal_change_add_delete() {
        let a = b"a\nb\nc\nd\n";
        let b = b"a\nB\nc\ne\nf\n";
        let (out, ch) = run(Options::default(), a, b);
        assert!(ch);
        assert_eq!(out, "2c2\n< b\n---\n> B\n4c4,5\n< d\n---\n> e\n> f\n");
    }

    #[test]
    fn ed_and_forward_ed() {
        let a = b"a\nb\nc\nd\n";
        let b = b"a\nB\nc\ne\nf\n";
        let (out, _) = run(
            Options {
                mode: Mode::Ed,
                ..Options::default()
            },
            a,
            b,
        );
        assert_eq!(out, "4c\ne\nf\n.\n2c\nB\n.\n");

        let (out, _) = run(
            Options {
                mode: Mode::ForwardEd,
                ..Options::default()
            },
            a,
            b,
        );
        assert_eq!(out, "c2\nB\n.\nc4\ne\nf\n.\n");
    }

    #[test]
    fn named_context_all_unified_multi() {
        let a = b"1\n2\n3\n4\n5\n";
        let b = b"1\n2\nX\n4\n5\n";

        let (out, _) = run(
            Options {
                mode: Mode::Named,
                multi: true,
                ..Options::default()
            },
            a,
            b,
        );
        assert_eq!(out, "diff -n a b\na:3 c b:3\n< 3\n---\n> X\n");

        let (out, _) = run(
            Options {
                mode: Mode::Context,
                ..Options::default()
            },
            a,
            b,
        );
        assert_eq!(out, "a:1,5 - b:1,5\n  1\n  2\n- 3\n+ X\n  4\n  5\n");

        let (out, _) = run(
            Options {
                mode: Mode::Unified,
                ..Options::default()
            },
            a,
            b,
        );
        assert_eq!(out, "--- a\n+++ b\n@@ -1,5 +1,5 @@\n 1\n 2\n-3\n+X\n 4\n 5\n");

        let (out, _) = run(
            Options {
                mode: Mode::All,
                ..Options::default()
            },
            b"1\n2\n3\n4\n5\n6\n7\n8\n9\n",
            b"1\nX\n3\n4\n5\n6\n7\n8\n9\n",
        );
        assert!(out.starts_with("a:1,9 - b:1,9\n"));
        assert!(out.ends_with("  9\n"));
    }

    #[test]
    fn blank_modes_and_no_newline_and_binary() {
        let (out, ch) = run(
            Options {
                blank: BlankMode::Coalesce,
                ..Options::default()
            },
            b"foo   bar  \n",
            b"foo bar\n",
        );
        assert!(!ch);
        assert_eq!(out, "");

        let (out, ch) = run(
            Options {
                blank: BlankMode::IgnoreAll,
                ..Options::default()
            },
            b"  foo\tbar \n",
            b"foobar\n",
        );
        assert!(!ch);
        assert_eq!(out, "");

        let (out, ch) = run(Options::default(), b"a\nb", b"a\nc");
        assert!(ch);
        assert_eq!(
            out,
            "2c2\n< b\n\\ No newline at end of file\n---\n> c\n\\ No newline at end of file\n"
        );

        let (out, ch) = run(Options::default(), b"\0\0\0\0\0a", b"\0\0\0\0\0b");
        assert!(ch);
        assert_eq!(out, "binary files a b differ\n");

        let (out, ch) = run(Options::default(), b"\0\0\0\0\0a", b"\0\0\0\0\0a");
        assert!(!ch);
        assert_eq!(out, "");
    }
}

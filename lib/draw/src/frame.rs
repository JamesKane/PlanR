//! `Frame` (`libframe` equivalent): multi-line wrapped text layout, selection,
//! caret/tick rendering, scrolling, and hit-testing shared by `rio`, `acme`,
//! and `samterm`.

use alloc::string::String;
use alloc::vec::Vec;

use memdraw::{Point, Rectangle};

use crate::display::{COL_ACME_BODY, COL_ACME_SEL, COL_BLACK, Display};
use crate::font::Font;

/// Color theme for a [`Frame`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FrameColors {
    pub bg: u32,
    pub fg: u32,
    pub sel_bg: u32,
    pub sel_fg: u32,
    pub tick: u32,
}

impl Default for FrameColors {
    fn default() -> Self {
        Self {
            bg: COL_ACME_BODY,
            fg: COL_BLACK,
            sel_bg: COL_ACME_SEL,
            sel_fg: COL_BLACK,
            tick: COL_BLACK,
        }
    }
}

/// One wrapped visual line inside a [`Frame`], referencing `[start..end)` in `Frame::chars`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct VisualLine {
    pub start: usize,
    pub end: usize,
    /// True if this line ends with a hard `'\n'` (at `end - 1`).
    pub has_newline: bool,
}

/// Editable multi-line text frame.
#[derive(Debug, Clone)]
pub struct Frame {
    pub rect: Rectangle,
    pub colors: FrameColors,
    pub chars: Vec<char>,
    /// Selection start (character index, inclusive).
    pub p0: usize,
    /// Selection end (character index, exclusive; `p0 == p1` draws a caret tick).
    pub p1: usize,
    /// Index of the top visible visual line.
    pub top_line: usize,
    pub show_tick: bool,
    pub pad: i32,
}

impl Frame {
    #[must_use]
    pub fn new(rect: Rectangle, colors: FrameColors) -> Self {
        Self {
            rect,
            colors,
            chars: Vec::new(),
            p0: 0,
            p1: 0,
            top_line: 0,
            show_tick: true,
            pad: 4,
        }
    }

    pub fn set_rect(&mut self, rect: Rectangle) {
        self.rect = rect;
    }

    #[must_use]
    pub fn len(&self) -> usize {
        self.chars.len()
    }

    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.chars.is_empty()
    }

    #[must_use]
    pub fn text(&self) -> String {
        self.chars.iter().collect()
    }

    #[must_use]
    pub fn selected_text(&self) -> String {
        let lo = self.p0.min(self.p1).min(self.chars.len());
        let hi = self.p0.max(self.p1).min(self.chars.len());
        self.chars[lo..hi].iter().collect()
    }

    pub fn set_text(&mut self, s: &str) {
        self.chars = s.chars().collect();
        self.p0 = self.p0.min(self.chars.len());
        self.p1 = self.p1.min(self.chars.len());
        self.top_line = 0;
    }

    /// Inserts UTF-8 string `s` at character offset `pos`, advancing selection.
    pub fn insert(&mut self, pos: usize, s: &str) -> usize {
        let pos = pos.min(self.chars.len());
        let ins: Vec<char> = s.chars().collect();
        let n = ins.len();
        self.chars.splice(pos..pos, ins);
        if self.p0 >= pos {
            self.p0 += n;
        }
        if self.p1 >= pos {
            self.p1 += n;
        }
        n
    }

    /// Deletes characters in `[p0..p1)` and returns the deleted string.
    pub fn delete(&mut self, p0: usize, p1: usize) -> String {
        let lo = p0.min(p1).min(self.chars.len());
        let hi = p0.max(p1).min(self.chars.len());
        if lo == hi {
            return String::new();
        }
        let removed: String = self.chars.drain(lo..hi).collect();
        let n = hi - lo;
        self.p0 = adjust_after_delete(self.p0, lo, n);
        self.p1 = adjust_after_delete(self.p1, lo, n);
        removed
    }

    /// Replaces the current selection `[p0..p1)` with `s`, placing caret at end.
    pub fn replace_selection(&mut self, s: &str) {
        let lo = self.p0.min(self.p1).min(self.chars.len());
        let hi = self.p0.max(self.p1).min(self.chars.len());
        self.delete(lo, hi);
        let n = self.insert(lo, s);
        self.p0 = lo + n;
        self.p1 = lo + n;
    }

    #[must_use]
    pub fn inner_rect(&self) -> Rectangle {
        self.rect.inset(self.pad)
    }

    /// Computes wrapped visual lines given `font` and `self.inner_rect().dx()`.
    #[must_use]
    pub fn layout(&self, font: &mut Font) -> Vec<VisualLine> {
        let max_w = self.inner_rect().dx().max(font.height);
        let mut lines = Vec::new();
        let n = self.chars.len();
        let mut start = 0usize;
        let mut x = 0i32;

        for (i, &ch) in self.chars.iter().enumerate() {
            if ch == '\n' {
                lines.push(VisualLine {
                    start,
                    end: i + 1,
                    has_newline: true,
                });
                start = i + 1;
                x = 0;
                continue;
            }
            let cw = font.char_width(ch).max(1);
            if x > 0 && x + cw > max_w {
                lines.push(VisualLine {
                    start,
                    end: i,
                    has_newline: false,
                });
                start = i;
                x = cw;
            } else {
                x += cw;
            }
        }
        lines.push(VisualLine {
            start,
            end: n,
            has_newline: false,
        });
        lines
    }

    /// Maximum whole visual lines that fit in `self.inner_rect()`.
    #[must_use]
    pub fn visible_lines(&self, font: &Font) -> usize {
        let h = self.inner_rect().dy().max(0);
        let lh = font.height.max(1);
        (h / lh).max(1) as usize
    }

    /// Scrolls `top_line` by signed `delta` lines, clamped to valid range.
    pub fn scroll(&mut self, delta: i32, font: &mut Font) {
        let lines = self.layout(font);
        let max_top = lines.len().saturating_sub(1);
        let cur = self.top_line as i64 + i64::from(delta);
        self.top_line = cur.clamp(0, max_top as i64) as usize;
    }

    /// Ensures character index `pos` is visible inside the viewport.
    pub fn ensure_visible(&mut self, pos: usize, font: &mut Font) {
        if self.inner_rect().is_empty() {
            return;
        }
        let lines = self.layout(font);
        let vis = self.visible_lines(font);
        let line_idx = lines
            .iter()
            .position(|l| pos <= l.end && (pos < l.end || !l.has_newline))
            .unwrap_or(lines.len().saturating_sub(1));
        if line_idx < self.top_line {
            self.top_line = line_idx;
        } else if line_idx >= self.top_line + vis {
            self.top_line = line_idx + 1 - vis;
        }
    }

    /// Maps screen point `pt` to the nearest character offset in `self.chars`.
    #[must_use]
    pub fn char_of_pt(&self, pt: Point, font: &mut Font) -> usize {
        let inner = self.inner_rect();
        let lines = self.layout(font);
        if lines.is_empty() {
            return 0;
        }
        let lh = font.height.max(1);
        let rel_row = ((pt.y - inner.min.y) / lh).max(0) as usize;
        let line_idx = (self.top_line + rel_row).min(lines.len() - 1);
        let line = lines[line_idx];
        let limit = if line.has_newline { line.end - 1 } else { line.end };

        let mut x = inner.min.x;
        for i in line.start..limit {
            let cw = font.char_width(self.chars[i]);
            if pt.x < x + cw / 2 {
                return i;
            }
            x += cw;
        }
        limit
    }

    /// Maps character index `pos` to its top-left screen pixel coordinate.
    #[must_use]
    pub fn pt_of_char(&self, pos: usize, font: &mut Font) -> Point {
        let inner = self.inner_rect();
        let lines = self.layout(font);
        let lh = font.height.max(1);
        let pos = pos.min(self.chars.len());
        let line_idx = lines
            .iter()
            .position(|l| pos <= l.end && (pos < l.end || !l.has_newline))
            .unwrap_or(lines.len().saturating_sub(1));
        let line = lines[line_idx];
        let mut x = inner.min.x;
        let limit = pos.min(if line.has_newline { line.end - 1 } else { line.end });
        for &ch in &self.chars[line.start..limit] {
            x += font.char_width(ch);
        }
        let y = inner.min.y + ((line_idx as i32) - (self.top_line as i32)) * lh;
        Point::new(x, y)
    }

    /// Renders the complete frame (background, selection highlight, text, and caret).
    pub fn draw(&self, display: &mut Display, dst: u32, font: &mut Font) {
        if self.rect.is_empty() {
            return;
        }
        display.fill_rect(dst, self.rect, self.colors.bg);
        let inner = self.inner_rect();
        if inner.is_empty() {
            return;
        }
        let lines = self.layout(font);
        let vis = self.visible_lines(font);
        let lh = font.height.max(1);
        let sel_lo = self.p0.min(self.p1);
        let sel_hi = self.p0.max(self.p1);

        let end_line = (self.top_line + vis + 1).min(lines.len());
        for (row, line) in lines[self.top_line.min(lines.len())..end_line].iter().enumerate() {
            let y = inner.min.y + (row as i32) * lh;
            if y >= inner.max.y {
                break;
            }
            let text_end = if line.has_newline { line.end - 1 } else { line.end };

            // Draw selection background for this line if it intersects [sel_lo..sel_hi).
            if sel_lo < sel_hi && sel_hi > line.start && sel_lo < line.end {
                let s0 = sel_lo.max(line.start);
                let s1 = sel_hi.min(text_end);
                let mut x0 = inner.min.x;
                for &ch in &self.chars[line.start..s0] {
                    x0 += font.char_width(ch);
                }
                let mut x1 = x0;
                for &ch in &self.chars[s0..s1] {
                    x1 += font.char_width(ch);
                }
                if line.has_newline && sel_hi >= line.end {
                    x1 = inner.max.x;
                }
                let sr = Rectangle::new(x0, y, x1.min(inner.max.x), (y + lh).min(inner.max.y));
                display.fill_rect(dst, sr, self.colors.sel_bg);
            }

            // Draw text on this visual line.
            if line.start < text_end {
                let line_str: String = self.chars[line.start..text_end].iter().collect();
                let clip = Rectangle::new(inner.min.x, y, inner.max.x, (y + lh).min(inner.max.y));
                font.draw_string(
                    display,
                    dst,
                    Point::new(inner.min.x, y),
                    self.colors.fg,
                    clip,
                    &line_str,
                );
            }

            // Draw caret tick when selection is empty (`p0 == p1`).
            if self.show_tick
                && sel_lo == sel_hi
                && sel_lo >= line.start
                && (sel_lo < line.end || (!line.has_newline && sel_lo == line.end))
            {
                let mut tx = inner.min.x;
                for &ch in &self.chars[line.start..sel_lo.min(text_end)] {
                    tx += font.char_width(ch);
                }
                let tick_r = Rectangle::new(tx, y, (tx + 1).min(inner.max.x), (y + lh).min(inner.max.y));
                display.fill_rect(dst, tick_r, self.colors.tick);
                // Classic Plan 9 top/bottom caret triangles (3px serif).
                let top_cap = Rectangle::new(
                    (tx - 1).max(inner.min.x),
                    y,
                    (tx + 2).min(inner.max.x),
                    (y + 2).min(inner.max.y),
                );
                let bot_cap = Rectangle::new(
                    (tx - 1).max(inner.min.x),
                    (y + lh - 2).max(y),
                    (tx + 2).min(inner.max.x),
                    (y + lh).min(inner.max.y),
                );
                display.fill_rect(dst, top_cap, self.colors.tick);
                display.fill_rect(dst, bot_cap, self.colors.tick);
            }
        }
    }
}

fn adjust_after_delete(idx: usize, start: usize, len: usize) -> usize {
    if idx <= start {
        idx
    } else if idx <= start + len {
        start
    } else {
        idx - len
    }
}

//! On-demand Plan 9 subfont builder (`Subfont` + `FontChar` + `GREY8` strip
//! [`MemImage`]), ready to upload into `#i` font caches.

use alloc::vec;
use alloc::vec::Vec;

use memdraw::{Chan, MemImage, Rectangle};

use crate::raster::{rasterize_char, scaled_metrics};
use crate::sfnt::FontFace;

/// Per-glyph metric entry matching Plan 9's `Fontchar` (`subfont(2)`).
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct FontChar {
    /// Left X coordinate in the subfont `bits` strip.
    pub x: u16,
    /// Top Y offset from top of line.
    pub top: u8,
    /// Bottom Y offset from top of line (exclusive).
    pub bottom: u8,
    /// Horizontal offset from pen position when drawing.
    pub left: i8,
    /// Horizontal pen advance in pixels.
    pub width: u8,
}

/// One rasterized Plan 9-style subfont covering `[min_rune .. min_rune + n)`.
#[derive(Debug, Clone)]
pub struct Subfont {
    pub min_rune: u32,
    pub n: usize,
    pub height: u16,
    pub ascent: u16,
    /// `n + 1` entries (`info[i].x..info[i+1].x` gives glyph `i`'s strip width).
    pub info: Vec<FontChar>,
    /// `GREY8` horizontal glyph strip (`[0..strip_width) × [0..height)`).
    pub bits: MemImage,
}

impl Subfont {
    /// Rasterizes a contiguous Unicode range `[min_rune .. min_rune + count)`
    /// from `face` at `px_height` pixels per em into a Plan 9 subfont strip.
    #[must_use]
    pub fn build_range(face: &FontFace<'_>, px_height: i32, min_rune: u32, count: usize) -> Self {
        let sm = scaled_metrics(face, px_height);
        let line_h = sm.height.clamp(1, 255) as usize;
        let ascent = sm.ascent.clamp(0, 255) as u16;

        let mut glyphs = Vec::with_capacity(count);
        let mut total_w = 0usize;
        for i in 0..count {
            let cp = min_rune + i as u32;
            let ch = char::from_u32(cp).unwrap_or('\u{FFFD}');
            let g = rasterize_char(face, ch, px_height);
            total_w += g.width;
            glyphs.push(g);
        }

        let strip_w = total_w.max(1);
        let mut strip = vec![0u8; strip_w * line_h];
        let mut info = Vec::with_capacity(count + 1);
        let mut cur_x = 0usize;

        for g in &glyphs {
            let mut top_y = line_h;
            let mut bot_y = 0usize;
            for gy in 0..g.height {
                let dst_y = g.top + gy as i32;
                if dst_y < 0 || dst_y >= line_h as i32 {
                    continue;
                }
                let dy = dst_y as usize;
                top_y = top_y.min(dy);
                bot_y = bot_y.max(dy + 1);
                let src_row = &g.bitmap[gy * g.width..(gy + 1) * g.width];
                let dst_off = dy * strip_w + cur_x;
                strip[dst_off..dst_off + g.width].copy_from_slice(src_row);
            }
            if top_y >= bot_y {
                top_y = 0;
                bot_y = 0;
            }
            info.push(FontChar {
                x: cur_x.min(u16::MAX as usize) as u16,
                top: top_y.min(255) as u8,
                bottom: bot_y.min(255) as u8,
                left: g.left.clamp(i32::from(i8::MIN), i32::from(i8::MAX)) as i8,
                width: g.advance.clamp(0, 255) as u8,
            });
            cur_x += g.width;
        }
        info.push(FontChar {
            x: cur_x.min(u16::MAX as usize) as u16,
            top: 0,
            bottom: 0,
            left: 0,
            width: 0,
        });

        let r = Rectangle::new(0, 0, strip_w as i32, line_h as i32);
        let bits = MemImage::from_grey8(r, &strip)
            .unwrap_or_else(|_| MemImage::new(Rectangle::new(0, 0, 1, 1), Chan::GREY8, false, 0).expect("1x1"));

        Self {
            min_rune,
            n: count,
            height: line_h as u16,
            ascent,
            info,
            bits,
        }
    }

    /// Computes horizontal pixel advance of a UTF-8 string using this subfont's metrics
    /// (missing characters fall back to index 0).
    #[must_use]
    pub fn glyph_char(&self, ch: char) -> Option<(usize, FontChar, Rectangle)> {
        let cp = u32::from(ch);
        if cp < self.min_rune || cp >= self.min_rune + self.n as u32 {
            return None;
        }
        let idx = (cp - self.min_rune) as usize;
        let fc = self.info[idx];
        let next_x = self.info[idx + 1].x;
        let r = Rectangle::new(
            i32::from(fc.x),
            i32::from(fc.top),
            i32::from(next_x),
            i32::from(fc.bottom),
        );
        Some((idx, fc, r))
    }
}

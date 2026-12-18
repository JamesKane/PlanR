//! Pure-integer fixed-point (Q24.8) analytic antialiased TrueType outline
//! rasterizer.
//!
//! Zero floating-point instructions: deterministic bit-identical output across
//! `amd64`, `arm64`, and host tests.

use alloc::vec;
use alloc::vec::Vec;

use crate::sfnt::{FontFace, GlyphOutline};

/// Subpixel precision per device pixel (`256` = 8 fractional bits).
const SUB: i32 = 256;

/// One rasterized antialiased `GREY8` glyph bitmap plus Plan 9 placement metrics.
#[derive(Debug, Clone)]
pub struct RasterGlyph {
    /// Width of `bitmap` in pixels.
    pub width: usize,
    /// Height of `bitmap` in pixels.
    pub height: usize,
    /// Horizontal offset from pen x to left edge of bitmap (can be negative).
    pub left: i32,
    /// Vertical offset from top of font line (`ascent` above baseline) to top of bitmap.
    pub top: i32,
    /// Horizontal advance to next glyph in pixels.
    pub advance: i32,
    /// Row-major `GREY8` alpha coverage (`0..=255`), `width * height` bytes.
    pub bitmap: Vec<u8>,
}

/// Directed straight edge in Q24.8 fixed-point pixels.
#[derive(Debug, Clone, Copy)]
struct Edge {
    x0: i32,
    y0: i32,
    x1: i32,
    y1: i32,
}

/// Scales font design unit `v` into Q24.8 fixed-point pixels at `px_height`.
#[inline]
fn scale_sub(v: i32, px_height: i32, upem: i32) -> i32 {
    ((i64::from(v) * i64::from(px_height) * i64::from(SUB)) / i64::from(upem)) as i32
}

/// Scales font design unit `v` into rounded integer pixels at `px_height`.
#[inline]
#[must_use]
pub fn scale_px(v: i32, px_height: i32, upem: i32) -> i32 {
    let num = i64::from(v) * i64::from(px_height);
    let den = i64::from(upem);
    if num >= 0 {
        ((num + den / 2) / den) as i32
    } else {
        ((num - den / 2) / den) as i32
    }
}

/// Line metrics scaled to `px_height` device pixels.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ScaledMetrics {
    pub ascent: i32,
    pub descent: i32,
    pub height: i32,
}

#[must_use]
pub fn scaled_metrics(face: &FontFace<'_>, px_height: i32) -> ScaledMetrics {
    let m = face.metrics();
    let upem = i32::from(m.units_per_em);
    let ascent = scale_px(i32::from(m.ascent), px_height, upem).max(1);
    let descent = scale_px(-i32::from(m.descent), px_height, upem).max(0);
    let gap = scale_px(i32::from(m.line_gap), px_height, upem).max(0);
    let height = (ascent + descent + gap).max(px_height);
    ScaledMetrics {
        ascent,
        descent,
        height,
    }
}

/// Rasterizes Unicode scalar `ch` from `face` at `px_height` pixels per em.
#[must_use]
pub fn rasterize_char(face: &FontFace<'_>, ch: char, px_height: i32) -> RasterGlyph {
    let gid = face.glyph_id(ch);
    rasterize_glyph(face, gid, px_height)
}

/// Rasterizes glyph `gid` from `face` at `px_height` pixels per em.
#[must_use]
pub fn rasterize_glyph(face: &FontFace<'_>, gid: u16, px_height: i32) -> RasterGlyph {
    let px_height = px_height.clamp(4, 256);
    let m = face.metrics();
    let upem = i32::from(m.units_per_em);
    let sm = scaled_metrics(face, px_height);
    let hm = face.hmetrics(gid);
    let advance = scale_px(i32::from(hm.advance_width), px_height, upem).max(0);

    let Ok(outline) = face.glyph_outline(gid) else {
        return RasterGlyph {
            width: 0,
            height: 0,
            left: 0,
            top: sm.ascent,
            advance,
            bitmap: Vec::new(),
        };
    };

    rasterize_outline(&outline, px_height, upem, sm.ascent, advance)
}

#[allow(clippy::too_many_lines)]
fn rasterize_outline(outline: &GlyphOutline, px_height: i32, upem: i32, ascent_px: i32, advance: i32) -> RasterGlyph {
    if outline.contours.is_empty() {
        return RasterGlyph {
            width: 0,
            height: 0,
            left: 0,
            top: ascent_px,
            advance,
            bitmap: Vec::new(),
        };
    }

    // Flatten all quadratic Bézier contours into straight edges in Q24.8 screen
    // coordinates (`y = 0` at baseline, negative above baseline, positive below).
    let mut edges: Vec<Edge> = Vec::new();
    let (mut min_x, mut min_y, mut max_x, mut max_y) = (i32::MAX, i32::MAX, i32::MIN, i32::MIN);

    for contour in &outline.contours {
        if contour.len() < 2 {
            continue;
        }
        // Convert font points to Q24.8 screen coords (y inverted).
        let pts: Vec<(i32, i32, bool)> = contour
            .iter()
            .map(|p| {
                let sx = scale_sub(p.x, px_height, upem);
                let sy = -scale_sub(p.y, px_height, upem);
                min_x = min_x.min(sx);
                max_x = max_x.max(sx);
                min_y = min_y.min(sy);
                max_y = max_y.max(sy);
                (sx, sy, p.on_curve)
            })
            .collect();

        // Find starting on-curve point (synthesizing midpoint if first two are off-curve).
        let n = pts.len();
        let (start_x, start_y, start_idx) = if pts[0].2 {
            (pts[0].0, pts[0].1, 1usize)
        } else if pts[n - 1].2 {
            (pts[n - 1].0, pts[n - 1].1, 0usize)
        } else {
            ((pts[n - 1].0 + pts[0].0) >> 1, (pts[n - 1].1 + pts[0].1) >> 1, 0usize)
        };

        let mut cur = (start_x, start_y);
        let mut i = 0usize;
        let limit = if pts[0].2 { n - 1 } else { n };
        while i < limit {
            let p = pts[(start_idx + i) % n];
            if p.2 {
                push_edge(&mut edges, cur.0, cur.1, p.0, p.1);
                cur = (p.0, p.1);
                i += 1;
            } else {
                // Off-curve control point `p`: next point is either on-curve or
                // another off-curve point whose midpoint is an implied on-curve point.
                let next = if i + 1 < limit {
                    pts[(start_idx + i + 1) % n]
                } else {
                    (start_x, start_y, true)
                };
                if next.2 {
                    flatten_quad(&mut edges, cur, (p.0, p.1), (next.0, next.1), 0);
                    cur = (next.0, next.1);
                    i += 2;
                } else {
                    let mid = ((p.0 + next.0) >> 1, (p.1 + next.1) >> 1);
                    flatten_quad(&mut edges, cur, (p.0, p.1), mid, 0);
                    cur = mid;
                    i += 1;
                }
            }
        }
        // Close contour back to start.
        push_edge(&mut edges, cur.0, cur.1, start_x, start_y);
    }

    if edges.is_empty() || min_x >= max_x || min_y >= max_y {
        return RasterGlyph {
            width: 0,
            height: 0,
            left: 0,
            top: ascent_px,
            advance,
            bitmap: Vec::new(),
        };
    }

    let x0_px = min_x.div_euclid(SUB);
    let y0_px = min_y.div_euclid(SUB);
    let x1_px = (max_x + SUB - 1).div_euclid(SUB);
    let y1_px = (max_y + SUB - 1).div_euclid(SUB);
    let width = (x1_px - x0_px).clamp(0, 512) as usize;
    let height = (y1_px - y0_px).clamp(0, 512) as usize;
    if width == 0 || height == 0 {
        return RasterGlyph {
            width: 0,
            height: 0,
            left: 0,
            top: ascent_px,
            advance,
            bitmap: Vec::new(),
        };
    }

    // Shift edges into local bitmap origin `[0..width*256) × [0..height*256)`.
    let ox = x0_px * SUB;
    let oy = y0_px * SUB;

    // Analytic trapezoidal area-delta buffer: one extra column for prefix sum spill.
    let stride = width + 1;
    let mut deltas = vec![0i64; height * stride];

    for e in edges {
        if e.y0 == e.y1 {
            continue;
        }
        let (x0, y0, x1, y1, dir) = if e.y0 < e.y1 {
            (e.x0 - ox, e.y0 - oy, e.x1 - ox, e.y1 - oy, 1i64)
        } else {
            (e.x1 - ox, e.y1 - oy, e.x0 - ox, e.y0 - oy, -1i64)
        };
        let row_start = (y0 / SUB).max(0) as usize;
        let row_end = ((y1 + SUB - 1) / SUB).min(height as i32) as usize;
        let total_dy = i64::from(y1 - y0);
        let total_dx = i64::from(x1 - x0);

        for row in row_start..row_end {
            let ry0 = (row as i32) * SUB;
            let ry1 = ry0 + SUB;
            let sy0 = y0.max(ry0);
            let sy1 = y1.min(ry1);
            if sy1 <= sy0 {
                continue;
            }
            let sx0 = i64::from(x0) + (total_dx * i64::from(sy0 - y0)) / total_dy;
            let sx1 = i64::from(x0) + (total_dx * i64::from(sy1 - y0)) / total_dy;
            accumulate_row_segment(
                &mut deltas[row * stride..(row + 1) * stride],
                width,
                sx0,
                sx1,
                i64::from(sy1 - sy0),
                dir,
            );
        }
    }

    // Prefix sum across each scanline -> exact non-zero winding coverage in 0..=255.
    let mut bitmap = vec![0u8; width * height];
    for row in 0..height {
        let mut acc = 0i64;
        let d_row = &deltas[row * stride..(row + 1) * stride];
        let b_row = &mut bitmap[row * width..(row + 1) * width];
        for col in 0..width {
            acc += d_row[col];
            // Full pixel area is 256 * 256 = 65536.
            let cov = ((acc.abs() * 255 + 32768) >> 16).min(255);
            b_row[col] = cov as u8;
        }
    }

    RasterGlyph {
        width,
        height,
        left: x0_px,
        top: ascent_px + y0_px,
        advance,
        bitmap,
    }
}

/// Splits one scanline edge segment `(sx0 -> sx1, dy)` across the pixel columns
/// it touches and accumulates exact trapezoidal coverage deltas.
fn accumulate_row_segment(row_deltas: &mut [i64], width: usize, sx0: i64, sx1: i64, dy: i64, dir: i64) {
    let sub = i64::from(SUB);
    let c0 = sx0.div_euclid(sub);
    let c1 = sx1.div_euclid(sub);

    if c0 == c1 {
        let fx = ((sx0 + sx1) >> 1) - c0 * sub;
        add_cell(row_deltas, width, c0, dy, fx, dir);
        return;
    }

    let (x_lo, x_hi) = if sx0 < sx1 { (sx0, sx1) } else { (sx1, sx0) };
    let span_x = x_hi - x_lo;
    let col_lo = x_lo.div_euclid(sub);
    let col_hi = (x_hi - 1).div_euclid(sub);

    for col in col_lo..=col_hi {
        let seg_l = x_lo.max(col * sub);
        let seg_r = x_hi.min((col + 1) * sub);
        if seg_r <= seg_l {
            continue;
        }
        let seg_dy = (dy * (seg_r - seg_l)) / span_x;
        let fx = ((seg_l + seg_r) >> 1) - col * sub;
        add_cell(row_deltas, width, col, seg_dy, fx, dir);
    }
}

#[inline]
fn add_cell(row_deltas: &mut [i64], width: usize, col: i64, dy: i64, fx: i64, dir: i64) {
    let sub = i64::from(SUB);
    let fx = fx.clamp(0, sub);
    if col < 0 {
        row_deltas[0] += dir * dy * sub;
    } else if (col as usize) < width {
        let c = col as usize;
        row_deltas[c] += dir * dy * (sub - fx);
        row_deltas[c + 1] += dir * dy * fx;
    }
}

#[inline]
fn push_edge(edges: &mut Vec<Edge>, x0: i32, y0: i32, x1: i32, y1: i32) {
    if y0 != y1 {
        edges.push(Edge { x0, y0, x1, y1 });
    }
}

/// Recursively flattens a quadratic Bézier curve `(p0, p1, p2)` in Q24.8 coords
/// until deviation from the chord is <= 1/16th of a pixel.
fn flatten_quad(edges: &mut Vec<Edge>, p0: (i32, i32), p1: (i32, i32), p2: (i32, i32), depth: u8) {
    let err = (p0.0 - 2 * p1.0 + p2.0).abs() + (p0.1 - 2 * p1.1 + p2.1).abs();
    if err <= 16 || depth >= 7 {
        push_edge(edges, p0.0, p0.1, p2.0, p2.1);
        return;
    }
    let m01 = ((p0.0 + p1.0) >> 1, (p0.1 + p1.1) >> 1);
    let m12 = ((p1.0 + p2.0) >> 1, (p1.1 + p2.1) >> 1);
    let mid = ((m01.0 + m12.0) >> 1, (m01.1 + m12.1) >> 1);
    flatten_quad(edges, p0, m01, mid, depth + 1);
    flatten_quad(edges, mid, m12, p2, depth + 1);
}

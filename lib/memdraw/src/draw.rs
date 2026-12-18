//! Core `memdraw` compositing and 2D vector drawing primitives:
//! `memdraw`, `memline`, `memellipse`, `memfill_ellipse`, `mempoly`, `memfill_poly`.

use alloc::vec::Vec;

use crate::geom::{Point, Rectangle};
use crate::image::{MemImage, clip_draw_rect};
use crate::pixel::{Chan, DrawOp, Rgba, composite, mul255};

/// Plan 9 line endcap styles (`draw(2)`).
pub const END_SQUARE: i32 = 0;
pub const END_DISC: i32 = 1;
pub const END_ARROW: i32 = 2;

/// General Plan 9 3-image Porter-Duff compositing blit:
/// `dst[r] = (src[sp..] IN mask[mp..]) op dst[r]`.
///
/// If `mask` is `None`, an implicit opaque mask (`alpha = 255`) is used.
pub fn memdraw(
    dst: &mut MemImage,
    r: Rectangle,
    src: &MemImage,
    sp: Point,
    mask: Option<&MemImage>,
    mp: Point,
    op: DrawOp,
) {
    let (clip, sp, mp) = clip_draw_rect(dst, r, src, sp, mask, mp);
    if clip.is_empty() {
        return;
    }
    let dst_opaque =
        !dst.chan.has_alpha() && !matches!(dst.chan, Chan::GREY8 | Chan::GREY4 | Chan::GREY2 | Chan::GREY1);

    let w = (clip.max.x - clip.min.x) as usize;
    let h = (clip.max.y - clip.min.y) as usize;
    let dst_x0 = (clip.min.x - dst.r.min.x) as usize;
    let dst_y0 = (clip.min.y - dst.r.min.y) as usize;

    // Fast path 1: solid source + no mask (or solid opaque mask) + SoverD/S.
    let mask_solid = match mask {
        None => Some(255u8),
        Some(m) if m.repl && m.width == 1 && m.height == 1 => Some(m.get_mask_alpha(m.r.min.x, m.r.min.y)),
        _ => None,
    };

    if let (Some(src_px), Some(ma)) = (src.as_solid(), mask_solid) {
        if (op == DrawOp::S || (op == DrawOp::SoverD && src_px.a == 255 && ma == 255)) && ma == 255 {
            let mut fill = src_px;
            if dst_opaque {
                fill.a = 255;
            }
            for row in 0..h {
                let off = (dst_y0 + row) * dst.width + dst_x0;
                dst.pixels[off..off + w].fill(fill);
            }
            return;
        }
        for row in 0..h {
            let off = (dst_y0 + row) * dst.width + dst_x0;
            for px in &mut dst.pixels[off..off + w] {
                let mut out = composite(src_px, ma, *px, op);
                if dst_opaque {
                    out.a = 255;
                }
                *px = out;
            }
        }
        return;
    }

    // Fast path 2: solid source + non-replicated GREY8 mask + SoverD (antialiased text glyphs!).
    if op == DrawOp::SoverD
        && let (Some(src_px), Some(m)) = (src.as_solid(), mask)
        && !m.repl
    {
        let mx0 = (mp.x - m.r.min.x) as usize;
        let my0 = (mp.y - m.r.min.y) as usize;
        for row in 0..h {
            let dst_off = (dst_y0 + row) * dst.width + dst_x0;
            let mask_off = (my0 + row) * m.width + mx0;
            let d_slice = &mut dst.pixels[dst_off..dst_off + w];
            let m_slice = &m.pixels[mask_off..mask_off + w];
            for (d, mp_px) in d_slice.iter_mut().zip(m_slice.iter()) {
                let ma = mp_px.a;
                if ma == 0 {
                    continue;
                }
                if ma == 255 && src_px.a == 255 {
                    *d = if dst_opaque {
                        Rgba::new(src_px.r, src_px.g, src_px.b, 255)
                    } else {
                        src_px
                    };
                } else {
                    let sr = mul255(src_px.r, ma);
                    let sg = mul255(src_px.g, ma);
                    let sb = mul255(src_px.b, ma);
                    let sa = mul255(src_px.a, ma);
                    let inv = 255 - sa;
                    let r_out = sr.saturating_add(mul255(d.r, inv));
                    let g_out = sg.saturating_add(mul255(d.g, inv));
                    let b_out = sb.saturating_add(mul255(d.b, inv));
                    let a_out = if dst_opaque {
                        255
                    } else {
                        sa.saturating_add(mul255(d.a, inv))
                    };
                    *d = Rgba::new(r_out, g_out, b_out, a_out);
                }
            }
        }
        return;
    }

    // Fast path 3: non-replicated opaque source copy (`S` or opaque `SoverD`) without mask.
    if mask_solid == Some(255)
        && !src.repl
        && (op == DrawOp::S || (op == DrawOp::SoverD && !src.chan.has_alpha() && src.chan != Chan::GREY8))
    {
        let sx0 = (sp.x - src.r.min.x) as usize;
        let sy0 = (sp.y - src.r.min.y) as usize;
        for row in 0..h {
            let dst_off = (dst_y0 + row) * dst.width + dst_x0;
            let src_off = (sy0 + row) * src.width + sx0;
            dst.pixels[dst_off..dst_off + w].copy_from_slice(&src.pixels[src_off..src_off + w]);
            if dst_opaque {
                for px in &mut dst.pixels[dst_off..dst_off + w] {
                    px.a = 255;
                }
            }
        }
        return;
    }

    // General path (handles arbitrary replication, masks, and all 12 Porter-Duff ops).
    for row in 0..h {
        let dy = clip.min.y + row as i32;
        let sy = sp.y + row as i32;
        let my = mp.y + row as i32;
        let dst_off = (dst_y0 + row) * dst.width + dst_x0;
        for col in 0..w {
            let sx = sp.x + col as i32;
            let mx = mp.x + col as i32;
            let s_px = src.get_pixel(sx, sy);
            let ma = match mask {
                None => 255,
                Some(m) => m.get_mask_alpha(mx, my),
            };
            let d_px = dst.pixels[dst_off + col];
            let mut out = composite(s_px, ma, d_px, op);
            if dst_opaque {
                out.a = 255;
            }
            dst.pixels[dst_off + col] = out;
        }
        let _ = dy;
    }
}

/// Self-blit (`dst` == `src`) safely handling overlapping scroll regions.
pub fn memdraw_self(dst: &mut MemImage, r: Rectangle, sp: Point, op: DrawOp) {
    let snap = dst.clone();
    memdraw(dst, r, &snap, sp, None, Point::ZERO, op);
}

/// Draws a single pixel in `dst` sampled from `src` with `op`.
#[inline]
fn plot(dst: &mut MemImage, p: Point, src: &MemImage, sp: Point, op: DrawOp) {
    if !p.in_rect(dst.clipr) || !p.in_rect(dst.r) {
        return;
    }
    let s_px = src.get_pixel(sp.x, sp.y);
    let d_px = dst.get_pixel(p.x, p.y);
    dst.set_pixel(p.x, p.y, composite(s_px, 255, d_px, op));
}

/// Draws a filled disc of radius `radius` centered at `c`.
fn draw_disc(dst: &mut MemImage, c: Point, radius: i32, src: &MemImage, sp: Point, op: DrawOp) {
    if radius <= 0 {
        plot(dst, c, src, sp, op);
        return;
    }
    let r2 = i64::from(radius) * i64::from(radius);
    for dy in -radius..=radius {
        let y = c.y + dy;
        let rem = r2 - i64::from(dy) * i64::from(dy);
        let dx_max = isqrt(rem) as i32;
        let span = Rectangle::new(c.x - dx_max, y, c.x + dx_max + 1, y + 1);
        memdraw(
            dst,
            span,
            src,
            Point::new(sp.x + (span.min.x - c.x), sp.y + dy),
            None,
            Point::ZERO,
            op,
        );
    }
}

/// Draws a line from `p0` to `p1` with thickness `2 * radius + 1` and Plan 9 endcaps.
#[allow(clippy::too_many_arguments)]
pub fn memline(
    dst: &mut MemImage,
    p0: Point,
    p1: Point,
    end0: i32,
    end1: i32,
    radius: i32,
    src: &MemImage,
    sp: Point,
    op: DrawOp,
) {
    let radius = radius.max(0);
    // Axis-aligned fast path.
    if p0.x == p1.x || p0.y == p1.y {
        let r = Rectangle::new(
            p0.x.min(p1.x) - radius,
            p0.y.min(p1.y) - radius,
            p0.x.max(p1.x) + radius + 1,
            p0.y.max(p1.y) + radius + 1,
        );
        memdraw(dst, r, src, sp + (r.min - p0), None, Point::ZERO, op);
        return;
    }

    // Integer Bresenham walk with circular brush of `radius`.
    let mut x0 = p0.x;
    let mut y0 = p0.y;
    let x1 = p1.x;
    let y1 = p1.y;
    let dx = (x1 - x0).abs();
    let sx = if x0 < x1 { 1 } else { -1 };
    let dy = -(y1 - y0).abs();
    let sy = if y0 < y1 { 1 } else { -1 };
    let mut err = dx + dy;

    loop {
        let cur = Point::new(x0, y0);
        let csp = sp + (cur - p0);
        if radius == 0 {
            plot(dst, cur, src, csp, op);
        } else {
            draw_disc(dst, cur, radius, src, csp, op);
        }
        if x0 == x1 && y0 == y1 {
            break;
        }
        let e2 = 2 * err;
        if e2 >= dy {
            err += dy;
            x0 += sx;
        }
        if e2 <= dx {
            err += dx;
            y0 += sy;
        }
    }

    if end0 == END_DISC && radius > 0 {
        draw_disc(dst, p0, radius, src, sp, op);
    }
    if end1 == END_DISC && radius > 0 {
        draw_disc(dst, p1, radius, src, sp + (p1 - p0), op);
    }
    let _ = (END_SQUARE, END_ARROW);
}

/// Draws a filled ellipse centered at `c` with semiaxes `(a, b)`.
pub fn memfill_ellipse(dst: &mut MemImage, c: Point, a: i32, b: i32, src: &MemImage, sp: Point, op: DrawOp) {
    let (a, b) = (a.abs(), b.abs());
    if a == 0 && b == 0 {
        plot(dst, c, src, sp, op);
        return;
    }
    if a == 0 {
        let r = Rectangle::new(c.x, c.y - b, c.x + 1, c.y + b + 1);
        memdraw(dst, r, src, sp + (r.min - c), None, Point::ZERO, op);
        return;
    }
    if b == 0 {
        let r = Rectangle::new(c.x - a, c.y, c.x + a + 1, c.y + 1);
        memdraw(dst, r, src, sp + (r.min - c), None, Point::ZERO, op);
        return;
    }
    let a2 = i64::from(a) * i64::from(a);
    let b2 = i64::from(b) * i64::from(b);
    for dy in -b..=b {
        // x^2 / a^2 + y^2 / b^2 <= 1 => x^2 <= a^2 * (b^2 - y^2) / b^2
        let num = a2.saturating_mul(b2 - i64::from(dy) * i64::from(dy));
        let dx = isqrt(num / b2) as i32;
        let span = Rectangle::new(c.x - dx, c.y + dy, c.x + dx + 1, c.y + dy + 1);
        memdraw(dst, span, src, sp + (span.min - c), None, Point::ZERO, op);
    }
}

/// Draws an outlined ellipse centered at `c` with semiaxes `(a, b)` and stroke
/// thickness `2 * thick + 1` (or filled when `thick < 0`, per Plan 9 `draw(3)`).
#[allow(clippy::too_many_arguments)]
pub fn memellipse(dst: &mut MemImage, c: Point, a: i32, b: i32, thick: i32, src: &MemImage, sp: Point, op: DrawOp) {
    if thick < 0 {
        memfill_ellipse(dst, c, a, b, src, sp, op);
        return;
    }
    let (a, b) = (a.abs(), b.abs());
    let oa = a + thick;
    let ob = b + thick;
    let ia = (a - thick - 1).max(0);
    let ib = (b - thick - 1).max(0);
    if ia == 0 || ib == 0 {
        memfill_ellipse(dst, c, oa, ob, src, sp, op);
        return;
    }
    let oa2 = i64::from(oa) * i64::from(oa);
    let ob2 = i64::from(ob) * i64::from(ob);
    let ia2 = i64::from(ia) * i64::from(ia);
    let ib2 = i64::from(ib) * i64::from(ib);

    for dy in -ob..=ob {
        let odx = isqrt(oa2.saturating_mul(ob2 - i64::from(dy) * i64::from(dy)) / ob2) as i32;
        if dy.abs() <= ib {
            let idx = isqrt(ia2.saturating_mul(ib2 - i64::from(dy) * i64::from(dy)) / ib2) as i32;
            let left = Rectangle::new(c.x - odx, c.y + dy, c.x - idx, c.y + dy + 1);
            let right = Rectangle::new(c.x + idx + 1, c.y + dy, c.x + odx + 1, c.y + dy + 1);
            if !left.is_empty() {
                memdraw(dst, left, src, sp + (left.min - c), None, Point::ZERO, op);
            }
            if !right.is_empty() {
                memdraw(dst, right, src, sp + (right.min - c), None, Point::ZERO, op);
            }
        } else {
            let span = Rectangle::new(c.x - odx, c.y + dy, c.x + odx + 1, c.y + dy + 1);
            memdraw(dst, span, src, sp + (span.min - c), None, Point::ZERO, op);
        }
    }
}

/// Draws a polyline connecting `pts`.
#[allow(clippy::too_many_arguments)]
pub fn mempoly(
    dst: &mut MemImage,
    pts: &[Point],
    end0: i32,
    end1: i32,
    radius: i32,
    src: &MemImage,
    sp: Point,
    op: DrawOp,
) {
    if pts.is_empty() {
        return;
    }
    if pts.len() == 1 {
        draw_disc(dst, pts[0], radius.max(0), src, sp, op);
        return;
    }
    let origin = pts[0];
    for (i, w) in pts.windows(2).enumerate() {
        let e0 = if i == 0 { end0 } else { END_DISC };
        let e1 = if i + 2 == pts.len() { end1 } else { END_DISC };
        memline(dst, w[0], w[1], e0, e1, radius, src, sp + (w[0] - origin), op);
    }
}

/// Scanline polygon filler supporting both even-odd (`wind == 0`) and non-zero
/// (`wind != 0`) winding rules (Plan 9 `fillpoly` / `P` message).
pub fn memfill_poly(dst: &mut MemImage, pts: &[Point], wind: i32, src: &MemImage, sp: Point, op: DrawOp) {
    if pts.len() < 3 {
        return;
    }
    let clip = dst.clipr.clip(dst.r);
    if clip.is_empty() {
        return;
    }
    let mut min_y = i32::MAX;
    let mut max_y = i32::MIN;
    for &p in pts {
        min_y = min_y.min(p.y);
        max_y = max_y.max(p.y);
    }
    let y_start = min_y.max(clip.min.y);
    let y_end = max_y.min(clip.max.y - 1);
    if y_start > y_end {
        return;
    }

    let origin = pts[0];
    let mut crossings: Vec<(i32, i32)> = Vec::new();

    for y in y_start..=y_end {
        crossings.clear();
        for i in 0..pts.len() {
            let a = pts[i];
            let b = pts[(i + 1) % pts.len()];
            if a.y == b.y {
                continue;
            }
            let (lo, hi, dir) = if a.y < b.y { (a, b, 1) } else { (b, a, -1) };
            // Half-open in y: [lo.y, hi.y) avoids double-counting vertices.
            if y < lo.y || y >= hi.y {
                continue;
            }
            let dy = i64::from(hi.y - lo.y);
            let dx = i64::from(hi.x - lo.x);
            let x = i64::from(lo.x) + (dx * i64::from(y - lo.y)) / dy;
            #[allow(clippy::cast_possible_truncation)]
            crossings.push((x as i32, dir));
        }
        crossings.sort_unstable_by_key(|&(x, _)| x);
        if wind == 0 {
            // Even-odd rule.
            for pair in crossings.as_chunks::<2>().0 {
                let r = Rectangle::new(pair[0].0, y, pair[1].0 + 1, y + 1);
                memdraw(dst, r, src, sp + (r.min - origin), None, Point::ZERO, op);
            }
        } else {
            // Non-zero winding rule.
            let mut acc = 0i32;
            let mut span_start = 0i32;
            for &(x, dir) in &crossings {
                let was = acc != 0;
                acc += dir;
                let now = acc != 0;
                if !was && now {
                    span_start = x;
                } else if was && !now {
                    let r = Rectangle::new(span_start, y, x + 1, y + 1);
                    memdraw(dst, r, src, sp + (r.min - origin), None, Point::ZERO, op);
                }
            }
        }
    }
}

/// Draws a rectangle outline of thickness `thick` inside `r`.
pub fn memborder(dst: &mut MemImage, r: Rectangle, thick: i32, src: &MemImage, sp: Point, op: DrawOp) {
    if thick <= 0 || r.is_empty() {
        return;
    }
    let t = thick;
    let top = Rectangle::new(r.min.x, r.min.y, r.max.x, (r.min.y + t).min(r.max.y));
    let bot = Rectangle::new(r.min.x, (r.max.y - t).max(r.min.y), r.max.x, r.max.y);
    let left = Rectangle::new(r.min.x, top.max.y, (r.min.x + t).min(r.max.x), bot.min.y);
    let right = Rectangle::new((r.max.x - t).max(r.min.x), top.max.y, r.max.x, bot.min.y);
    for part in [top, bot, left, right] {
        if !part.is_empty() {
            memdraw(dst, part, src, sp + (part.min - r.min), None, Point::ZERO, op);
        }
    }
}

/// Exact integer floor square root for non-negative `i64`.
fn isqrt(n: i64) -> i64 {
    if n <= 0 {
        return 0;
    }
    let mut x = n as u64;
    let mut r = 0u64;
    let mut bit = 1u64 << 62;
    while bit > x {
        bit >>= 2;
    }
    while bit != 0 {
        if x >= r + bit {
            x -= r + bit;
            r = (r >> 1) + bit;
        } else {
            r >>= 1;
        }
        bit >>= 2;
    }
    r as i64
}

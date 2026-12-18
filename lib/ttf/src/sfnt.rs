//! Zero-copy SFNT / TrueType table parser (`head`, `hhea`, `maxp`, `hmtx`,
//! `loca`, `glyf` simple + compound, `cmap` format 4 & 12).

use alloc::vec::Vec;

/// Errors returned by TrueType parsing.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Error {
    BadHeader,
    MissingTable,
    BadTable,
    BadGlyph,
    UnsupportedCmap,
    RecursionLimit,
}

/// Global vertical and unit metrics from `head` and `hhea`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FontMetrics {
    pub units_per_em: u16,
    pub ascent: i16,
    pub descent: i16,
    pub line_gap: i16,
    pub num_glyphs: u16,
}

/// Horizontal metrics for one glyph from `hmtx`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct HMetrics {
    pub advance_width: u16,
    pub left_side_bearing: i16,
}

/// One outline point in font design units.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct OutlinePoint {
    pub x: i32,
    pub y: i32,
    pub on_curve: bool,
}

/// Decoded glyph outline (closed contours of quadratic Bézier points).
#[derive(Debug, Clone, Default)]
pub struct GlyphOutline {
    pub x_min: i32,
    pub y_min: i32,
    pub x_max: i32,
    pub y_max: i32,
    pub contours: Vec<Vec<OutlinePoint>>,
}

/// Parsed TrueType font borrowing its raw `.ttf` bytes.
#[derive(Debug, Clone, Copy)]
pub struct FontFace<'a> {
    data: &'a [u8],
    metrics: FontMetrics,
    index_to_loc_format: i16,
    num_hmetrics: u16,
    cmap_subtable: usize,
    cmap_format: u16,
    hmtx: &'a [u8],
    loca: &'a [u8],
    glyf: &'a [u8],
}

fn u16_be(b: &[u8], off: usize) -> Result<u16, Error> {
    let s = b.get(off..off + 2).ok_or(Error::BadTable)?;
    Ok(u16::from_be_bytes([s[0], s[1]]))
}

fn i16_be(b: &[u8], off: usize) -> Result<i16, Error> {
    Ok(u16_be(b, off)? as i16)
}

fn u32_be(b: &[u8], off: usize) -> Result<u32, Error> {
    let s = b.get(off..off + 4).ok_or(Error::BadTable)?;
    Ok(u32::from_be_bytes([s[0], s[1], s[2], s[3]]))
}

impl<'a> FontFace<'a> {
    /// Parses an SFNT TrueType font from raw `.ttf` bytes.
    pub fn parse(data: &'a [u8]) -> Result<Self, Error> {
        if data.len() < 12 {
            return Err(Error::BadHeader);
        }
        let sfnt_ver = u32_be(data, 0)?;
        if sfnt_ver != 0x0001_0000 && sfnt_ver != u32::from_be_bytes(*b"true") {
            return Err(Error::BadHeader);
        }
        let num_tables = usize::from(u16_be(data, 4)?);
        let mut head = None;
        let mut hhea = None;
        let mut maxp = None;
        let mut hmtx = None;
        let mut loca = None;
        let mut glyf = None;
        let mut cmap = None;

        for i in 0..num_tables {
            let rec = 12 + i * 16;
            let tag = data.get(rec..rec + 4).ok_or(Error::BadHeader)?;
            let offset = u32_be(data, rec + 8)? as usize;
            let length = u32_be(data, rec + 12)? as usize;
            let slice = data.get(offset..offset.checked_add(length).ok_or(Error::BadHeader)?);
            let Some(slice) = slice else {
                return Err(Error::BadHeader);
            };
            match tag {
                b"head" => head = Some(slice),
                b"hhea" => hhea = Some(slice),
                b"maxp" => maxp = Some(slice),
                b"hmtx" => hmtx = Some(slice),
                b"loca" => loca = Some(slice),
                b"glyf" => glyf = Some(slice),
                b"cmap" => cmap = Some((offset, slice)),
                _ => {}
            }
        }

        let head = head.ok_or(Error::MissingTable)?;
        let hhea = hhea.ok_or(Error::MissingTable)?;
        let maxp = maxp.ok_or(Error::MissingTable)?;
        let hmtx = hmtx.ok_or(Error::MissingTable)?;
        let loca = loca.ok_or(Error::MissingTable)?;
        let glyf = glyf.ok_or(Error::MissingTable)?;
        let (cmap_off, cmap_slice) = cmap.ok_or(Error::MissingTable)?;

        let units_per_em = u16_be(head, 18)?;
        if units_per_em == 0 {
            return Err(Error::BadTable);
        }
        let index_to_loc_format = i16_be(head, 50)?;
        let ascent = i16_be(hhea, 4)?;
        let descent = i16_be(hhea, 6)?;
        let line_gap = i16_be(hhea, 8)?;
        let num_hmetrics = u16_be(hhea, 34)?;
        let num_glyphs = u16_be(maxp, 4)?;

        let (cmap_subtable, cmap_format) = select_cmap(cmap_off, cmap_slice)?;

        Ok(Self {
            data,
            metrics: FontMetrics {
                units_per_em,
                ascent,
                descent,
                line_gap,
                num_glyphs,
            },
            index_to_loc_format,
            num_hmetrics,
            cmap_subtable,
            cmap_format,
            hmtx,
            loca,
            glyf,
        })
    }

    #[must_use]
    pub const fn metrics(&self) -> FontMetrics {
        self.metrics
    }

    /// Maps a Unicode scalar value to its TrueType glyph index (`0` = `.notdef`).
    #[must_use]
    pub fn glyph_id(&self, ch: char) -> u16 {
        let cp = u32::from(ch);
        let sub = &self.data[self.cmap_subtable..];
        match self.cmap_format {
            4 => lookup_cmap4(sub, cp).unwrap_or(0),
            12 => lookup_cmap12(sub, cp).unwrap_or(0),
            _ => 0,
        }
    }

    /// Reads horizontal advance and left side bearing for glyph `gid`.
    #[must_use]
    pub fn hmetrics(&self, gid: u16) -> HMetrics {
        let nh = usize::from(self.num_hmetrics);
        if nh == 0 {
            return HMetrics {
                advance_width: 0,
                left_side_bearing: 0,
            };
        }
        let idx = usize::from(gid);
        if idx < nh {
            let off = idx * 4;
            HMetrics {
                advance_width: u16_be(self.hmtx, off).unwrap_or(0),
                left_side_bearing: i16_be(self.hmtx, off + 2).unwrap_or(0),
            }
        } else {
            let adv = u16_be(self.hmtx, (nh - 1) * 4).unwrap_or(0);
            let lsb_off = nh * 4 + (idx - nh) * 2;
            let lsb = i16_be(self.hmtx, lsb_off).unwrap_or(0);
            HMetrics {
                advance_width: adv,
                left_side_bearing: lsb,
            }
        }
    }

    /// Decodes the outline of glyph `gid` (empty outline for whitespace glyphs).
    pub fn glyph_outline(&self, gid: u16) -> Result<GlyphOutline, Error> {
        let mut out = GlyphOutline::default();
        self.decode_glyph_into(gid, [0x10000, 0, 0, 0x10000], 0, 0, 0, &mut out)?;
        Ok(out)
    }

    fn glyph_slice(&self, gid: u16) -> Result<&'a [u8], Error> {
        if gid >= self.metrics.num_glyphs {
            return Err(Error::BadGlyph);
        }
        let idx = usize::from(gid);
        let (start, end) = if self.index_to_loc_format == 0 {
            let s = usize::from(u16_be(self.loca, idx * 2)?) * 2;
            let e = usize::from(u16_be(self.loca, (idx + 1) * 2)?) * 2;
            (s, e)
        } else {
            let s = u32_be(self.loca, idx * 4)? as usize;
            let e = u32_be(self.loca, (idx + 1) * 4)? as usize;
            (s, e)
        };
        if end < start {
            return Err(Error::BadGlyph);
        }
        self.glyf.get(start..end).ok_or(Error::BadGlyph)
    }

    /// Decodes a simple or compound glyph applying Q16.16 affine transform
    /// `mat = [a, b, c, d]` and translation `(dx, dy)`.
    fn decode_glyph_into(
        &self,
        gid: u16,
        mat: [i32; 4],
        dx: i32,
        dy: i32,
        depth: usize,
        out: &mut GlyphOutline,
    ) -> Result<(), Error> {
        if depth > 8 {
            return Err(Error::RecursionLimit);
        }
        let slice = self.glyph_slice(gid)?;
        if slice.is_empty() {
            return Ok(());
        }
        if slice.len() < 10 {
            return Err(Error::BadGlyph);
        }
        let n_contours = i16_be(slice, 0)?;
        let x_min = i32::from(i16_be(slice, 2)?);
        let y_min = i32::from(i16_be(slice, 4)?);
        let x_max = i32::from(i16_be(slice, 6)?);
        let y_max = i32::from(i16_be(slice, 8)?);
        if depth == 0 {
            out.x_min = x_min;
            out.y_min = y_min;
            out.x_max = x_max;
            out.y_max = y_max;
        }
        if n_contours >= 0 {
            decode_simple_glyph(slice, n_contours as usize, mat, dx, dy, out)
        } else {
            self.decode_compound_glyph(slice, mat, dx, dy, depth, out)
        }
    }

    fn decode_compound_glyph(
        &self,
        slice: &[u8],
        parent_mat: [i32; 4],
        parent_dx: i32,
        parent_dy: i32,
        depth: usize,
        out: &mut GlyphOutline,
    ) -> Result<(), Error> {
        const ARG_1_AND_2_ARE_WORDS: u16 = 0x0001;
        const ARGS_ARE_XY_VALUES: u16 = 0x0002;
        const WE_HAVE_A_SCALE: u16 = 0x0008;
        const MORE_COMPONENTS: u16 = 0x0020;
        const WE_HAVE_AN_X_AND_Y_SCALE: u16 = 0x0040;
        const WE_HAVE_A_TWO_BY_TWO: u16 = 0x0080;

        let mut pos = 10usize;
        loop {
            let flags = u16_be(slice, pos)?;
            let comp_gid = u16_be(slice, pos + 2)?;
            pos += 4;

            let (arg1, arg2) = if flags & ARG_1_AND_2_ARE_WORDS != 0 {
                let a = i32::from(i16_be(slice, pos)?);
                let b = i32::from(i16_be(slice, pos + 2)?);
                pos += 4;
                (a, b)
            } else {
                let a = i32::from(*slice.get(pos).ok_or(Error::BadGlyph)? as i8);
                let b = i32::from(*slice.get(pos + 1).ok_or(Error::BadGlyph)? as i8);
                pos += 2;
                (a, b)
            };

            let (cdx, cdy) = if flags & ARGS_ARE_XY_VALUES != 0 {
                (arg1, arg2)
            } else {
                (0, 0)
            };

            // F2Dot14 -> Q16.16 (shift left by 2).
            let mut cmat = [0x10000i32, 0, 0, 0x10000i32];
            if flags & WE_HAVE_A_SCALE != 0 {
                let s = i32::from(i16_be(slice, pos)?) << 2;
                pos += 2;
                cmat = [s, 0, 0, s];
            } else if flags & WE_HAVE_AN_X_AND_Y_SCALE != 0 {
                let sx = i32::from(i16_be(slice, pos)?) << 2;
                let sy = i32::from(i16_be(slice, pos + 2)?) << 2;
                pos += 4;
                cmat = [sx, 0, 0, sy];
            } else if flags & WE_HAVE_A_TWO_BY_TWO != 0 {
                let a = i32::from(i16_be(slice, pos)?) << 2;
                let b = i32::from(i16_be(slice, pos + 2)?) << 2;
                let c = i32::from(i16_be(slice, pos + 4)?) << 2;
                let d = i32::from(i16_be(slice, pos + 6)?) << 2;
                pos += 8;
                cmat = [a, b, c, d];
            }

            let combined_mat = mul_mat(parent_mat, cmat);
            let (tx, ty) = apply_mat(parent_mat, cdx, cdy);
            self.decode_glyph_into(comp_gid, combined_mat, parent_dx + tx, parent_dy + ty, depth + 1, out)?;

            if flags & MORE_COMPONENTS == 0 {
                break;
            }
        }
        Ok(())
    }
}

fn mul_mat(p: [i32; 4], c: [i32; 4]) -> [i32; 4] {
    let f = |a: i32, b: i32, x: i32, y: i32| -> i32 {
        ((i64::from(a) * i64::from(x) + i64::from(b) * i64::from(y)) >> 16) as i32
    };
    [
        f(p[0], p[1], c[0], c[2]),
        f(p[0], p[1], c[1], c[3]),
        f(p[2], p[3], c[0], c[2]),
        f(p[2], p[3], c[1], c[3]),
    ]
}

fn apply_mat(m: [i32; 4], x: i32, y: i32) -> (i32, i32) {
    let nx = ((i64::from(m[0]) * i64::from(x) + i64::from(m[1]) * i64::from(y) + 0x8000) >> 16) as i32;
    let ny = ((i64::from(m[2]) * i64::from(x) + i64::from(m[3]) * i64::from(y) + 0x8000) >> 16) as i32;
    (nx, ny)
}

fn decode_simple_glyph(
    slice: &[u8],
    n_contours: usize,
    mat: [i32; 4],
    dx: i32,
    dy: i32,
    out: &mut GlyphOutline,
) -> Result<(), Error> {
    if n_contours == 0 {
        return Ok(());
    }
    let mut end_pts = Vec::with_capacity(n_contours);
    for i in 0..n_contours {
        end_pts.push(usize::from(u16_be(slice, 10 + i * 2)?));
    }
    let n_pts = end_pts.last().copied().ok_or(Error::BadGlyph)? + 1;
    let instr_off = 10 + n_contours * 2;
    let instr_len = usize::from(u16_be(slice, instr_off)?);
    let mut pos = instr_off + 2 + instr_len;

    // Decode flags with repeat counts.
    let mut flags = Vec::with_capacity(n_pts);
    while flags.len() < n_pts {
        let f = *slice.get(pos).ok_or(Error::BadGlyph)?;
        pos += 1;
        flags.push(f);
        if f & 0x08 != 0 {
            let rep = usize::from(*slice.get(pos).ok_or(Error::BadGlyph)?);
            pos += 1;
            for _ in 0..rep {
                if flags.len() >= n_pts {
                    break;
                }
                flags.push(f);
            }
        }
    }

    // Decode X coordinates.
    let mut xs = Vec::with_capacity(n_pts);
    let mut x = 0i32;
    for &f in &flags {
        let short = f & 0x02 != 0;
        let same_or_pos = f & 0x10 != 0;
        let delta = if short {
            let v = i32::from(*slice.get(pos).ok_or(Error::BadGlyph)?);
            pos += 1;
            if same_or_pos { v } else { -v }
        } else if same_or_pos {
            0
        } else {
            let v = i32::from(i16_be(slice, pos)?);
            pos += 2;
            v
        };
        x += delta;
        xs.push(x);
    }

    // Decode Y coordinates.
    let mut ys = Vec::with_capacity(n_pts);
    let mut y = 0i32;
    for &f in &flags {
        let short = f & 0x04 != 0;
        let same_or_pos = f & 0x20 != 0;
        let delta = if short {
            let v = i32::from(*slice.get(pos).ok_or(Error::BadGlyph)?);
            pos += 1;
            if same_or_pos { v } else { -v }
        } else if same_or_pos {
            0
        } else {
            let v = i32::from(i16_be(slice, pos)?);
            pos += 2;
            v
        };
        y += delta;
        ys.push(y);
    }

    let mut start = 0usize;
    for end in end_pts {
        if end >= n_pts || end < start {
            return Err(Error::BadGlyph);
        }
        let mut contour = Vec::with_capacity(end - start + 1);
        for i in start..=end {
            let (tx, ty) = apply_mat(mat, xs[i], ys[i]);
            contour.push(OutlinePoint {
                x: tx + dx,
                y: ty + dy,
                on_curve: flags[i] & 0x01 != 0,
            });
        }
        out.contours.push(contour);
        start = end + 1;
    }
    Ok(())
}

/// Selects the best Unicode `cmap` subtable (preferring format 12 full Unicode,
/// then format 4 BMP).
fn select_cmap(cmap_off: usize, cmap: &[u8]) -> Result<(usize, u16), Error> {
    let n_tables = usize::from(u16_be(cmap, 2)?);
    let mut best: Option<(u8, usize, u16)> = None;
    for i in 0..n_tables {
        let rec = 4 + i * 8;
        let platform = u16_be(cmap, rec)?;
        let encoding = u16_be(cmap, rec + 2)?;
        let sub_off = u32_be(cmap, rec + 4)? as usize;
        if sub_off + 2 > cmap.len() {
            continue;
        }
        let fmt = u16_be(cmap, sub_off)?;
        let prio = match (platform, encoding, fmt) {
            (3, 10, 12) | (0, 4, 12) => 4,
            (0, _, 12) => 3,
            (3, 1, 4) | (0, 3, 4) => 2,
            (0, _, 4) => 1,
            _ => 0,
        };
        if prio > 0 && best.is_none_or(|b| prio > b.0) {
            best = Some((prio, cmap_off + sub_off, fmt));
        }
    }
    best.map(|(_, off, fmt)| (off, fmt)).ok_or(Error::UnsupportedCmap)
}

fn lookup_cmap4(sub: &[u8], cp: u32) -> Option<u16> {
    if cp > 0xffff {
        return None;
    }
    let cp = cp as u16;
    let seg_count_x2 = usize::from(u16_be(sub, 6).ok()?);
    let seg_count = seg_count_x2 / 2;
    let end_codes = 14usize;
    let start_codes = end_codes + seg_count_x2 + 2;
    let id_deltas = start_codes + seg_count_x2;
    let id_range_offsets = id_deltas + seg_count_x2;

    // Binary search end_codes.
    let mut lo = 0usize;
    let mut hi = seg_count;
    while lo < hi {
        let mid = lo + (hi - lo) / 2;
        let end = u16_be(sub, end_codes + mid * 2).ok()?;
        if cp > end {
            lo = mid + 1;
        } else {
            hi = mid;
        }
    }
    if lo >= seg_count {
        return None;
    }
    let start = u16_be(sub, start_codes + lo * 2).ok()?;
    if cp < start {
        return None;
    }
    let delta = i16_be(sub, id_deltas + lo * 2).ok()?;
    let ro_off = id_range_offsets + lo * 2;
    let ro = usize::from(u16_be(sub, ro_off).ok()?);
    if ro == 0 {
        Some(cp.wrapping_add(delta as u16))
    } else {
        let gid_off = ro_off + ro + usize::from(cp - start) * 2;
        let raw = u16_be(sub, gid_off).ok()?;
        if raw == 0 {
            Some(0)
        } else {
            Some(raw.wrapping_add(delta as u16))
        }
    }
}

fn lookup_cmap12(sub: &[u8], cp: u32) -> Option<u16> {
    let n_groups = u32_be(sub, 12).ok()? as usize;
    let mut lo = 0usize;
    let mut hi = n_groups;
    while lo < hi {
        let mid = lo + (hi - lo) / 2;
        let off = 16 + mid * 12;
        let start = u32_be(sub, off).ok()?;
        let end = u32_be(sub, off + 4).ok()?;
        if cp < start {
            hi = mid;
        } else if cp > end {
            lo = mid + 1;
        } else {
            let gid_start = u32_be(sub, off + 8).ok()?;
            return Some((gid_start + (cp - start)) as u16);
        }
    }
    None
}

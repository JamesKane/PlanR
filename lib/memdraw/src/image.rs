//! `MemImage`: in-memory pixel surface supporting all Plan 9 channel formats,
//! tile replication, clipping, and raw / RLE (`Y`) load & unload.

use alloc::vec;
use alloc::vec::Vec;

use crate::geom::{Point, Rectangle};
use crate::pixel::{Chan, Rgba, cmap8_to_rgba, mul255};

/// Maximum pixels allowed in a single `MemImage` (64 MiB of RGBA32 = 16M px).
pub const MAX_IMAGE_PIXELS: usize = 16 * 1024 * 1024;

/// Errors returned by `memdraw` operations.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Error {
    InvalidRect,
    InvalidChan,
    TooLarge,
    ShortBuffer,
    BadCompressedData,
    BadWireMessage,
    BadPng,
    BadPpm,
    NotFound,
}

/// An in-memory Plan R image storing pixels in canonical premultiplied RGBA
/// (`Vec<Rgba>`) while preserving the Plan 9 `chan`, `r`, `clipr`, and `repl`
/// metadata for exact `#i` protocol interoperability.
#[derive(Debug, Clone)]
pub struct MemImage {
    pub r: Rectangle,
    pub clipr: Rectangle,
    pub chan: Chan,
    pub repl: bool,
    pub width: usize,
    pub height: usize,
    pub pixels: Vec<Rgba>,
}

impl MemImage {
    /// Allocates a new image over `r` filled with Plan 9 color `color`
    /// (`0xRRGGBBAA`, straight alpha converted to premultiplied).
    pub fn new(r: Rectangle, chan: Chan, repl: bool, color: u32) -> Result<Self, Error> {
        let r = r.canon();
        if chan.depth() == 0 {
            return Err(Error::InvalidChan);
        }
        let w = usize::try_from(r.dx()).map_err(|_| Error::InvalidRect)?;
        let h = usize::try_from(r.dy()).map_err(|_| Error::InvalidRect)?;
        let total = w.checked_mul(h).ok_or(Error::TooLarge)?;
        if total > MAX_IMAGE_PIXELS {
            return Err(Error::TooLarge);
        }
        let mut fill = Rgba::from_plan9_color(color);
        if !chan.has_alpha() && chan != Chan::GREY8 && chan != Chan::GREY1 && chan != Chan::GREY2 && chan != Chan::GREY4
        {
            fill.a = 255;
        }
        let clipr = if repl {
            Rectangle::new(-0x3fff_ffff, -0x3fff_ffff, 0x3fff_ffff, 0x3fff_ffff)
        } else {
            r
        };
        Ok(Self {
            r,
            clipr,
            chan,
            repl,
            width: w,
            height: h,
            pixels: vec![fill; total],
        })
    }

    /// Creates a 1×1 replicated solid-color image.
    #[must_use]
    pub fn solid(color: u32) -> Self {
        Self::new(Rectangle::new(0, 0, 1, 1), Chan::RGBA32, true, color).expect("1x1 fits")
    }

    /// True if this image is a 1×1 replicated solid color; returns its pixel.
    #[must_use]
    pub fn as_solid(&self) -> Option<Rgba> {
        if self.repl && self.width == 1 && self.height == 1 {
            self.pixels.first().copied()
        } else {
            None
        }
    }

    /// Sets the clipping rectangle and replicate flag (`c` draw message).
    pub fn set_clip(&mut self, repl: bool, clipr: Rectangle) {
        self.repl = repl;
        self.clipr = if repl { clipr } else { clipr.clip(self.r) };
    }

    /// Maps `(x, y)` in image coordinates to a flat pixel index, wrapping if
    /// `self.repl` is set.
    #[inline]
    #[must_use]
    pub fn pixel_index(&self, x: i32, y: i32) -> Option<usize> {
        if self.width == 0 || self.height == 0 {
            return None;
        }
        let (rx, ry) = if self.repl {
            let w = i32::try_from(self.width).ok()?;
            let h = i32::try_from(self.height).ok()?;
            (
                (x - self.r.min.x).rem_euclid(w) as usize,
                (y - self.r.min.y).rem_euclid(h) as usize,
            )
        } else {
            if x < self.r.min.x || x >= self.r.max.x || y < self.r.min.y || y >= self.r.max.y {
                return None;
            }
            ((x - self.r.min.x) as usize, (y - self.r.min.y) as usize)
        };
        Some(ry * self.width + rx)
    }

    /// Reads the pixel at `(x, y)` (wrapping when `repl` is true).
    #[inline]
    #[must_use]
    pub fn get_pixel(&self, x: i32, y: i32) -> Rgba {
        self.pixel_index(x, y).map_or(Rgba::TRANSPARENT, |idx| self.pixels[idx])
    }

    /// Reads the effective mask alpha at `(x, y)`: for `GREY*` channels the
    /// greyscale value is the coverage alpha, for RGBA channels `a` is used,
    /// and for opaque channels without alpha `255` is returned.
    #[inline]
    #[must_use]
    pub fn get_mask_alpha(&self, x: i32, y: i32) -> u8 {
        let p = self.get_pixel(x, y);
        if matches!(self.chan, Chan::GREY8 | Chan::GREY4 | Chan::GREY2 | Chan::GREY1) || self.chan.has_alpha() {
            p.a
        } else {
            255
        }
    }

    /// Writes a pixel at `(x, y)` if inside `self.r`.
    #[inline]
    pub fn set_pixel(&mut self, x: i32, y: i32, mut px: Rgba) {
        if x < self.r.min.x || x >= self.r.max.x || y < self.r.min.y || y >= self.r.max.y {
            return;
        }
        if !self.chan.has_alpha() && !matches!(self.chan, Chan::GREY8 | Chan::GREY4 | Chan::GREY2 | Chan::GREY1) {
            px.a = 255;
        }
        let idx = (y - self.r.min.y) as usize * self.width + (x - self.r.min.x) as usize;
        self.pixels[idx] = px;
    }

    /// Fills `rect` (clipped to `self.clipr.clip(self.r)`) with `px`.
    pub fn fill_rect(&mut self, rect: Rectangle, mut px: Rgba) {
        let clip = rect.clip(self.clipr).clip(self.r);
        if clip.is_empty() {
            return;
        }
        if !self.chan.has_alpha() && !matches!(self.chan, Chan::GREY8 | Chan::GREY4 | Chan::GREY2 | Chan::GREY1) {
            px.a = 255;
        }
        let x0 = (clip.min.x - self.r.min.x) as usize;
        let x1 = (clip.max.x - self.r.min.x) as usize;
        for y in clip.min.y..clip.max.y {
            let row = (y - self.r.min.y) as usize * self.width;
            self.pixels[row + x0..row + x1].fill(px);
        }
    }

    /// Loads raw Plan 9 pixel bytes in `self.chan` format into rectangle `rect`.
    pub fn load(&mut self, rect: Rectangle, data: &[u8]) -> Result<usize, Error> {
        let rect = rect.canon();
        if !self.r.contains_rect(rect) {
            return Err(Error::InvalidRect);
        }
        let w = usize::try_from(rect.dx()).map_err(|_| Error::InvalidRect)?;
        let h = usize::try_from(rect.dy()).map_err(|_| Error::InvalidRect)?;
        let bpl = self.chan.bytes_per_line(w);
        let need = bpl.checked_mul(h).ok_or(Error::TooLarge)?;
        if data.len() < need {
            return Err(Error::ShortBuffer);
        }
        for row in 0..h {
            let src = &data[row * bpl..(row + 1) * bpl];
            let dy = rect.min.y + i32::try_from(row).map_err(|_| Error::InvalidRect)?;
            let dst_base = (dy - self.r.min.y) as usize * self.width + (rect.min.x - self.r.min.x) as usize;
            unpack_scanline(self.chan, src, &mut self.pixels[dst_base..dst_base + w])?;
        }
        Ok(need)
    }

    /// Loads Plan 9 compressed (`Y` command) image data into rectangle `rect`.
    ///
    /// Implements Plan 9 `image(6)` LZ77/literal compression:
    /// - Byte `c >= 0x80`: literal run of `(c & 0x7f) + 1` bytes.
    /// - Byte `c < 0x80`: back-reference with length `(c >> 2) + 3` and
    ///   10-bit offset `(((c & 3) << 8) | next_byte) + 1`.
    pub fn load_compressed(&mut self, rect: Rectangle, data: &[u8]) -> Result<usize, Error> {
        let rect = rect.canon();
        if !self.r.contains_rect(rect) {
            return Err(Error::InvalidRect);
        }
        let w = usize::try_from(rect.dx()).map_err(|_| Error::InvalidRect)?;
        let h = usize::try_from(rect.dy()).map_err(|_| Error::InvalidRect)?;
        let bpl = self.chan.bytes_per_line(w);
        let total = bpl.checked_mul(h).ok_or(Error::TooLarge)?;
        let raw = decompress_plan9_rle(data, total)?;
        self.load(rect, &raw)
    }

    /// Unloads rectangle `rect` into Plan 9 raw pixel bytes in `self.chan` format.
    pub fn unload(&self, rect: Rectangle, out: &mut [u8]) -> Result<usize, Error> {
        let rect = rect.canon();
        if !self.r.contains_rect(rect) {
            return Err(Error::InvalidRect);
        }
        let w = usize::try_from(rect.dx()).map_err(|_| Error::InvalidRect)?;
        let h = usize::try_from(rect.dy()).map_err(|_| Error::InvalidRect)?;
        let bpl = self.chan.bytes_per_line(w);
        let need = bpl.checked_mul(h).ok_or(Error::TooLarge)?;
        if out.len() < need {
            return Err(Error::ShortBuffer);
        }
        for row in 0..h {
            let sy = rect.min.y + i32::try_from(row).map_err(|_| Error::InvalidRect)?;
            let src_base = (sy - self.r.min.y) as usize * self.width + (rect.min.x - self.r.min.x) as usize;
            pack_scanline(
                self.chan,
                &self.pixels[src_base..src_base + w],
                &mut out[row * bpl..(row + 1) * bpl],
            )?;
        }
        Ok(need)
    }

    /// Encodes the full image in Plan 9 `image(6)` file format (60-byte ASCII
    /// header + raw scanlines), used by `/dev/screen`.
    #[must_use]
    pub fn to_plan9_image_file(&self) -> Vec<u8> {
        let hdr = alloc::format!(
            "{:>11} {:>11} {:>11} {:>11} {:>11} ",
            self.chan.to_plan9_str(),
            self.r.min.x,
            self.r.min.y,
            self.r.max.x,
            self.r.max.y,
        );
        let bpl = self.chan.bytes_per_line(self.width);
        let mut out = vec![0u8; hdr.len() + bpl * self.height];
        out[..hdr.len()].copy_from_slice(hdr.as_bytes());
        let _ = self.unload(self.r, &mut out[hdr.len()..]);
        out
    }

    /// Copies rectangle `rect` (in image coordinates) into a flat `u32` buffer
    /// formatted as little-endian `B,G,R,A` (`B8G8R8X8_UNORM` / X11 `ZPixmap`).
    pub fn copy_rect_to_bgra(&self, rect: Rectangle, dst: &mut [u32], dst_stride: usize) {
        let clip = rect.clip(self.r);
        if clip.is_empty() {
            return;
        }
        for y in clip.min.y..clip.max.y {
            let sy = (y - self.r.min.y) as usize;
            let dy = (y - rect.min.y) as usize;
            let src_row = sy * self.width + (clip.min.x - self.r.min.x) as usize;
            let dst_row = dy * dst_stride + (clip.min.x - rect.min.x) as usize;
            let n = (clip.max.x - clip.min.x) as usize;
            if dst_row + n <= dst.len() {
                for i in 0..n {
                    dst[dst_row + i] = self.pixels[src_row + i].to_bgra_u32();
                }
            }
        }
    }

    /// Copies rectangle `rect` into a flat `u32` buffer formatted as
    /// little-endian `R,G,B,A` (`Rgbx` GOP).
    pub fn copy_rect_to_rgba_le(&self, rect: Rectangle, dst: &mut [u32], dst_stride: usize) {
        let clip = rect.clip(self.r);
        if clip.is_empty() {
            return;
        }
        for y in clip.min.y..clip.max.y {
            let sy = (y - self.r.min.y) as usize;
            let dy = (y - rect.min.y) as usize;
            let src_row = sy * self.width + (clip.min.x - self.r.min.x) as usize;
            let dst_row = dy * dst_stride + (clip.min.x - rect.min.x) as usize;
            let n = (clip.max.x - clip.min.x) as usize;
            if dst_row + n <= dst.len() {
                for i in 0..n {
                    dst[dst_row + i] = self.pixels[src_row + i].to_rgba_le_u32();
                }
            }
        }
    }

    /// Helper for building a `GREY8` alpha-mask image directly from coverage bytes.
    pub fn from_grey8(r: Rectangle, bytes: &[u8]) -> Result<Self, Error> {
        let mut img = Self::new(r, Chan::GREY8, false, 0)?;
        img.load(r, bytes)?;
        Ok(img)
    }
}

/// Decompresses Plan 9 `image(6)` LZ77 compressed pixel stream into `expected` bytes.
pub fn decompress_plan9_rle(src: &[u8], expected: usize) -> Result<Vec<u8>, Error> {
    let mut out = Vec::with_capacity(expected);
    let mut i = 0usize;
    while out.len() < expected {
        let c = *src.get(i).ok_or(Error::BadCompressedData)?;
        i += 1;
        if c >= 0x80 {
            let cnt = usize::from(c & 0x7f) + 1;
            let end = i.checked_add(cnt).ok_or(Error::BadCompressedData)?;
            let slice = src.get(i..end).ok_or(Error::BadCompressedData)?;
            out.extend_from_slice(slice);
            i = end;
        } else {
            let low = *src.get(i).ok_or(Error::BadCompressedData)?;
            i += 1;
            let len = usize::from(c >> 2) + 3;
            let offs = ((usize::from(c & 3) << 8) | usize::from(low)) + 1;
            if offs > out.len() {
                return Err(Error::BadCompressedData);
            }
            for _ in 0..len {
                if out.len() >= expected {
                    break;
                }
                let b = out[out.len() - offs];
                out.push(b);
            }
        }
    }
    if out.len() < expected {
        return Err(Error::BadCompressedData);
    }
    out.truncate(expected);
    Ok(out)
}

/// Unpacks one scanline from Plan 9 wire format `chan` into premultiplied `Rgba`.
///
/// Plan 9 `image(6)` stores multi-byte pixels in **little-endian** order with
/// the rightmost channel in the least-significant bits:
/// e.g. `RGBA32` (`r8g8b8a8`) has bytes `[a, b, g, r]`, `XRGB32` (`x8r8g8b8`)
/// has `[b, g, r, x]`, `ARGB32` (`a8r8g8b8`) has `[b, g, r, a]`, `RGB24`
/// (`r8g8b8`) has `[b, g, r]`.
fn unpack_scanline(chan: Chan, src: &[u8], dst: &mut [Rgba]) -> Result<(), Error> {
    match chan {
        Chan::RGBA32 => {
            for (px, chunk) in dst.iter_mut().zip(src.as_chunks::<4>().0) {
                let (a, b, g, r) = (chunk[0], chunk[1], chunk[2], chunk[3]);
                // Plan 9 `RGBA32` carries premultiplied channels already.
                *px = Rgba::new(r, g, b, a);
            }
        }
        Chan::ARGB32 => {
            for (px, chunk) in dst.iter_mut().zip(src.as_chunks::<4>().0) {
                *px = Rgba::new(chunk[2], chunk[1], chunk[0], chunk[3]);
            }
        }
        Chan::ABGR32 => {
            for (px, chunk) in dst.iter_mut().zip(src.as_chunks::<4>().0) {
                *px = Rgba::new(chunk[0], chunk[1], chunk[2], chunk[3]);
            }
        }
        Chan::XRGB32 => {
            for (px, chunk) in dst.iter_mut().zip(src.as_chunks::<4>().0) {
                *px = Rgba::new(chunk[2], chunk[1], chunk[0], 255);
            }
        }
        Chan::XBGR32 => {
            for (px, chunk) in dst.iter_mut().zip(src.as_chunks::<4>().0) {
                *px = Rgba::new(chunk[0], chunk[1], chunk[2], 255);
            }
        }
        Chan::RGBX32 => {
            for (px, chunk) in dst.iter_mut().zip(src.as_chunks::<4>().0) {
                *px = Rgba::new(chunk[3], chunk[2], chunk[1], 255);
            }
        }
        Chan::BGRX32 => {
            for (px, chunk) in dst.iter_mut().zip(src.as_chunks::<4>().0) {
                *px = Rgba::new(chunk[1], chunk[2], chunk[3], 255);
            }
        }
        Chan::RGB24 => {
            for (px, chunk) in dst.iter_mut().zip(src.as_chunks::<3>().0) {
                *px = Rgba::new(chunk[2], chunk[1], chunk[0], 255);
            }
        }
        Chan::BGR24 => {
            for (px, chunk) in dst.iter_mut().zip(src.as_chunks::<3>().0) {
                *px = Rgba::new(chunk[0], chunk[1], chunk[2], 255);
            }
        }
        Chan::GREY8 => {
            for (px, &k) in dst.iter_mut().zip(src.iter()) {
                *px = Rgba::new(k, k, k, k);
            }
        }
        Chan::CMAP8 => {
            for (px, &m) in dst.iter_mut().zip(src.iter()) {
                *px = cmap8_to_rgba(m);
            }
        }
        Chan::GREY1 => {
            for (i, px) in dst.iter_mut().enumerate() {
                let bit = (src[i >> 3] >> (7 - (i & 7))) & 1;
                let k = if bit != 0 { 255 } else { 0 };
                *px = Rgba::new(k, k, k, k);
            }
        }
        Chan::GREY2 => {
            for (i, px) in dst.iter_mut().enumerate() {
                let shift = 6 - 2 * (i & 3);
                let v = (src[i >> 2] >> shift) & 3;
                let k = v * 85;
                *px = Rgba::new(k, k, k, k);
            }
        }
        Chan::GREY4 => {
            for (i, px) in dst.iter_mut().enumerate() {
                let v = if i & 1 == 0 {
                    src[i >> 1] >> 4
                } else {
                    src[i >> 1] & 0xf
                };
                let k = v * 17;
                *px = Rgba::new(k, k, k, k);
            }
        }
        _ => return Err(Error::InvalidChan),
    }
    Ok(())
}

/// Packs one scanline from canonical premultiplied `Rgba` into Plan 9 wire format.
fn pack_scanline(chan: Chan, src: &[Rgba], dst: &mut [u8]) -> Result<(), Error> {
    match chan {
        Chan::RGBA32 => {
            for (px, chunk) in src.iter().zip(dst.as_chunks_mut::<4>().0) {
                chunk[0] = px.a;
                chunk[1] = px.b;
                chunk[2] = px.g;
                chunk[3] = px.r;
            }
        }
        Chan::ARGB32 => {
            for (px, chunk) in src.iter().zip(dst.as_chunks_mut::<4>().0) {
                chunk[0] = px.b;
                chunk[1] = px.g;
                chunk[2] = px.r;
                chunk[3] = px.a;
            }
        }
        Chan::ABGR32 => {
            for (px, chunk) in src.iter().zip(dst.as_chunks_mut::<4>().0) {
                chunk[0] = px.r;
                chunk[1] = px.g;
                chunk[2] = px.b;
                chunk[3] = px.a;
            }
        }
        Chan::XRGB32 => {
            for (px, chunk) in src.iter().zip(dst.as_chunks_mut::<4>().0) {
                chunk[0] = px.b;
                chunk[1] = px.g;
                chunk[2] = px.r;
                chunk[3] = 0xff;
            }
        }
        Chan::XBGR32 => {
            for (px, chunk) in src.iter().zip(dst.as_chunks_mut::<4>().0) {
                chunk[0] = px.r;
                chunk[1] = px.g;
                chunk[2] = px.b;
                chunk[3] = 0xff;
            }
        }
        Chan::RGBX32 => {
            for (px, chunk) in src.iter().zip(dst.as_chunks_mut::<4>().0) {
                chunk[0] = 0xff;
                chunk[1] = px.b;
                chunk[2] = px.g;
                chunk[3] = px.r;
            }
        }
        Chan::BGRX32 => {
            for (px, chunk) in src.iter().zip(dst.as_chunks_mut::<4>().0) {
                chunk[0] = 0xff;
                chunk[1] = px.r;
                chunk[2] = px.g;
                chunk[3] = px.b;
            }
        }
        Chan::RGB24 => {
            for (px, chunk) in src.iter().zip(dst.as_chunks_mut::<3>().0) {
                chunk[0] = px.b;
                chunk[1] = px.g;
                chunk[2] = px.r;
            }
        }
        Chan::BGR24 => {
            for (px, chunk) in src.iter().zip(dst.as_chunks_mut::<3>().0) {
                chunk[0] = px.r;
                chunk[1] = px.g;
                chunk[2] = px.b;
            }
        }
        Chan::GREY8 => {
            for (px, out) in src.iter().zip(dst.iter_mut()) {
                *out = px.a;
            }
        }
        Chan::CMAP8 => {
            for (px, out) in src.iter().zip(dst.iter_mut()) {
                let r = (px.r >> 6) & 3;
                let g = (px.g >> 6) & 3;
                let b = (px.b >> 6) & 3;
                *out = (r << 6) | (g << 4) | (b << 2);
            }
        }
        Chan::GREY1 => {
            dst.fill(0);
            for (i, px) in src.iter().enumerate() {
                if px.a >= 128 {
                    dst[i >> 3] |= 1 << (7 - (i & 7));
                }
            }
        }
        Chan::GREY2 => {
            dst.fill(0);
            for (i, px) in src.iter().enumerate() {
                let v = px.a >> 6;
                let shift = 6 - 2 * (i & 3);
                dst[i >> 2] |= v << shift;
            }
        }
        Chan::GREY4 => {
            dst.fill(0);
            for (i, px) in src.iter().enumerate() {
                let v = px.a >> 4;
                if i & 1 == 0 {
                    dst[i >> 1] |= v << 4;
                } else {
                    dst[i >> 1] |= v;
                }
            }
        }
        _ => return Err(Error::InvalidChan),
    }
    Ok(())
}

/// Premultiplies straight RGB by `alpha` (`0..=255`).
#[inline]
#[must_use]
pub const fn premul(r: u8, g: u8, b: u8, a: u8) -> Rgba {
    Rgba::new(mul255(r, a), mul255(g, a), mul255(b, a), a)
}

/// Helper: computes `p + (r.min - origin)` clipping `r` against an optional source image.
#[must_use]
pub fn clip_draw_rect(
    dst: &MemImage,
    mut r: Rectangle,
    src: &MemImage,
    mut sp: Point,
    mask: Option<&MemImage>,
    mut mp: Point,
) -> (Rectangle, Point, Point) {
    let orig_min = r.min;
    r = r.clip(dst.clipr).clip(dst.r);
    if r.is_empty() {
        return (Rectangle::ZERO, sp, mp);
    }
    let delta = r.min - orig_min;
    sp = sp + delta;
    mp = mp + delta;

    if !src.repl {
        let s_clip = src.clipr.clip(src.r);
        let sr = Rectangle::new(sp.x, sp.y, sp.x + r.dx(), sp.y + r.dy()).clip(s_clip);
        if sr.is_empty() {
            return (Rectangle::ZERO, sp, mp);
        }
        let sd = sr.min - sp;
        r = Rectangle::new(
            r.min.x + sd.x,
            r.min.y + sd.y,
            r.min.x + sd.x + sr.dx(),
            r.min.y + sd.y + sr.dy(),
        );
        sp = sr.min;
        mp = mp + sd;
    }

    if let Some(m) = mask
        && !m.repl
    {
        let m_clip = m.clipr.clip(m.r);
        let mr = Rectangle::new(mp.x, mp.y, mp.x + r.dx(), mp.y + r.dy()).clip(m_clip);
        if mr.is_empty() {
            return (Rectangle::ZERO, sp, mp);
        }
        let md = mr.min - mp;
        r = Rectangle::new(
            r.min.x + md.x,
            r.min.y + md.y,
            r.min.x + md.x + mr.dx(),
            r.min.y + md.y + mr.dy(),
        );
        sp = sp + md;
        mp = mr.min;
    }

    (r, sp, mp)
}

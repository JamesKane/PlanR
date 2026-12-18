//! Plan 9 / Plan R `#i` (`devdraw`) binary wire protocol codec (ADR 0013).
//!
//! Matches 9front `draw(3)` little-endian framing for all standard commands
//! (`A,b,c,d,D,e,E,f,F,i,l,L,n,N,o,O,p,P,r,s,S,t,v,x,y,Y`) plus Plan R's
//! `/dev/draw/dpi` formatting helpers.

use alloc::format;
use alloc::string::String;
use alloc::vec::Vec;

use crate::geom::{Point, Rectangle};
use crate::image::Error;
use crate::layer::Refresh;
use crate::pixel::{Chan, DrawOp};

/// Parsed `#i` `/dev/draw/n/ctl` header (12 × 12-byte = 144 bytes).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CtlInfo {
    pub client_id: u32,
    pub image_id: u32,
    pub chan: Chan,
    pub repl: bool,
    pub r: Rectangle,
    pub clipr: Rectangle,
}

impl CtlInfo {
    /// Formats the 144-byte Plan 9 `ctl` / `/dev/draw/new` reply string.
    #[must_use]
    pub fn format(&self) -> String {
        format!(
            "{:>11} {:>11} {:>11} {:>11} {:>11} {:>11} {:>11} {:>11} {:>11} {:>11} {:>11} {:>11} ",
            self.client_id,
            self.image_id,
            self.chan.to_plan9_str(),
            i32::from(self.repl),
            self.r.min.x,
            self.r.min.y,
            self.r.max.x,
            self.r.max.y,
            self.clipr.min.x,
            self.clipr.min.y,
            self.clipr.max.x,
            self.clipr.max.y,
        )
    }

    /// Parses the 12-field Plan 9 `ctl` / `/dev/draw/new` string.
    #[must_use]
    pub fn parse(s: &str) -> Option<Self> {
        let fields: Vec<&str> = s.split_ascii_whitespace().collect();
        if fields.len() < 12 {
            return None;
        }
        let client_id = fields[0].parse().ok()?;
        let image_id = fields[1].parse().ok()?;
        let chan = Chan::parse(fields[2])?;
        let repl = fields[3].parse::<i32>().ok()? != 0;
        let r = Rectangle::new(
            fields[4].parse().ok()?,
            fields[5].parse().ok()?,
            fields[6].parse().ok()?,
            fields[7].parse().ok()?,
        );
        let clipr = Rectangle::new(
            fields[8].parse().ok()?,
            fields[9].parse().ok()?,
            fields[10].parse().ok()?,
            fields[11].parse().ok()?,
        );
        Some(Self {
            client_id,
            image_id,
            chan,
            repl,
            r,
            clipr,
        })
    }
}

/// High-DPI display scale info exposed via `/dev/draw/dpi` (ADR 0013).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DpiInfo {
    pub dpi: u32,
    pub scale_num: u32,
    pub scale_den: u32,
}

impl Default for DpiInfo {
    fn default() -> Self {
        Self {
            dpi: 96,
            scale_num: 1,
            scale_den: 1,
        }
    }
}

impl DpiInfo {
    #[must_use]
    pub fn from_dpi(dpi: u32) -> Self {
        let dpi = dpi.clamp(72, 600);
        let (num, den) = match dpi {
            0..=119 => (1, 1),
            120..=143 => (5, 4),
            144..=167 => (3, 2),
            168..=215 => (2, 1),
            216..=263 => (5, 2),
            _ => (3, 1),
        };
        Self {
            dpi,
            scale_num: num,
            scale_den: den,
        }
    }

    #[must_use]
    pub fn format(&self) -> String {
        format!("{} {} {}\n", self.dpi, self.scale_num, self.scale_den)
    }

    #[must_use]
    pub fn parse(s: &str) -> Option<Self> {
        let mut it = s.split_ascii_whitespace();
        let dpi: u32 = it.next()?.parse().ok()?;
        let scale_num = it.next().and_then(|v| v.parse().ok()).unwrap_or(1);
        let scale_den = it.next().and_then(|v| v.parse().ok()).unwrap_or(1);
        if dpi == 0 || scale_num == 0 || scale_den == 0 {
            return None;
        }
        Some(Self {
            dpi,
            scale_num,
            scale_den,
        })
    }

    /// Scales a logical pixel measurement (at 96 DPI) to physical device pixels.
    #[must_use]
    pub const fn scale_px(&self, logical: i32) -> i32 {
        let num = self.scale_num as i64;
        let den = self.scale_den as i64;
        #[allow(clippy::cast_possible_truncation)]
        let out = ((logical as i64) * num + den / 2) / den;
        out as i32
    }
}

/// One `#i` binary draw command written to `/dev/draw/<n>/data`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DrawMsg {
    /// `A`: allocate a `MemScreen`.
    AllocScreen {
        id: u32,
        image_id: u32,
        fill_id: u32,
        public: bool,
    },
    /// `b`: allocate an image or window layer (if `screen_id != 0`).
    AllocImage {
        id: u32,
        screen_id: u32,
        refresh: Refresh,
        chan: Chan,
        repl: bool,
        r: Rectangle,
        clipr: Rectangle,
        color: u32,
    },
    /// `c`: set clipping rectangle and replicate flag.
    SetClip { id: u32, repl: bool, clipr: Rectangle },
    /// `d`: Porter-Duff composite draw.
    Draw {
        dst_id: u32,
        src_id: u32,
        mask_id: u32,
        dstr: Rectangle,
        srcp: Point,
        maskp: Point,
    },
    /// `D`: toggle debug output.
    Debug { on: bool },
    /// `e` / `E`: outlined (`filled = false`) or filled (`filled = true`) ellipse/arc.
    Ellipse {
        filled: bool,
        dst_id: u32,
        src_id: u32,
        center: Point,
        a: i32,
        b: i32,
        thick: i32,
        sp: Point,
        alpha: i32,
        phi: i32,
    },
    /// `f`: free image.
    FreeImage { id: u32 },
    /// `F`: free screen.
    FreeScreen { id: u32 },
    /// `i`: initialize image as a font cache of `n` glyphs with `ascent`.
    InitFont { id: u32, n: u32, ascent: u8 },
    /// `l`: load glyph `index` from `src_id` into font cache `cache_id`.
    LoadGlyph {
        cache_id: u32,
        src_id: u32,
        index: u16,
        r: Rectangle,
        sp: Point,
        left: i8,
        width: u8,
    },
    /// `L`: draw line.
    Line {
        dst_id: u32,
        p0: Point,
        p1: Point,
        end0: i32,
        end1: i32,
        radius: i32,
        src_id: u32,
        sp: Point,
    },
    /// `N`: publish (`attach = true`) or unpublish (`attach = false`) named image.
    NameImage { id: u32, attach: bool, name: String },
    /// `n`: attach client `id` to existing public named image `name`.
    AttachNamed { id: u32, name: String },
    /// `o`: reposition layer logical and screen origin.
    Origin { id: u32, log: Point, scr: Point },
    /// `O`: set compositing operator for the next draw op.
    SetOp { op: DrawOp },
    /// `p`: draw polyline.
    Poly {
        dst_id: u32,
        end0: i32,
        end1: i32,
        radius: i32,
        src_id: u32,
        sp: Point,
        pts: Vec<Point>,
    },
    /// `P`: draw filled polygon.
    FillPoly {
        dst_id: u32,
        wind: i32,
        src_id: u32,
        sp: Point,
        pts: Vec<Point>,
    },
    /// `r`: queue pixel readback of rectangle `r` from image `id`.
    ReadPixels { id: u32, r: Rectangle },
    /// `s` / `x`: draw glyph string (optionally with background fill `bg`).
    String {
        dst_id: u32,
        src_id: u32,
        font_id: u32,
        dp: Point,
        clipr: Rectangle,
        sp: Point,
        bg: Option<(u32, Point)>,
        indices: Vec<u16>,
    },
    /// `S`: attach to public screen `id`.
    AttachScreen { id: u32, chan: Chan },
    /// `t`: move layers to top (`top = true`) or bottom (`top = false`).
    OrderLayers { top: bool, ids: Vec<u32> },
    /// `v`: flush soft screen changes to display hardware.
    Flush,
    /// `y` / `Y`: load uncompressed (`compressed = false`) or compressed (`compressed = true`) pixels.
    LoadPixels {
        id: u32,
        r: Rectangle,
        compressed: bool,
        data: Vec<u8>,
    },
}

// ---------------------------------------------------------------------------
// Little-endian wire encoding helpers
// ---------------------------------------------------------------------------

fn put_u16(out: &mut Vec<u8>, v: u16) {
    out.extend_from_slice(&v.to_le_bytes());
}

fn put_u32(out: &mut Vec<u8>, v: u32) {
    out.extend_from_slice(&v.to_le_bytes());
}

fn put_i32(out: &mut Vec<u8>, v: i32) {
    out.extend_from_slice(&v.to_le_bytes());
}

fn put_pt(out: &mut Vec<u8>, p: Point) {
    put_i32(out, p.x);
    put_i32(out, p.y);
}

fn put_rect(out: &mut Vec<u8>, r: Rectangle) {
    put_pt(out, r.min);
    put_pt(out, r.max);
}

/// Plan 9 `drawcoord` encoder (1-byte delta if in `-64..=63`, else 3-byte abs).
fn put_coord(out: &mut Vec<u8>, val: i32, prev: i32) {
    let d = val.wrapping_sub(prev);
    if (-64..=63).contains(&d) {
        #[allow(clippy::cast_possible_truncation)]
        out.push((d + 64) as u8);
    } else {
        let u = val as u32;
        #[allow(clippy::cast_possible_truncation)]
        out.push(0x80 | ((u & 0x7f) as u8));
        #[allow(clippy::cast_possible_truncation)]
        out.push(((u >> 7) & 0xff) as u8);
        #[allow(clippy::cast_possible_truncation)]
        out.push(((u >> 15) & 0xff) as u8);
    }
}

/// Encodes one [`DrawMsg`] into `out`.
pub fn encode_msg(msg: &DrawMsg, out: &mut Vec<u8>) {
    match msg {
        DrawMsg::AllocScreen {
            id,
            image_id,
            fill_id,
            public,
        } => {
            out.push(b'A');
            put_u32(out, *id);
            put_u32(out, *image_id);
            put_u32(out, *fill_id);
            out.push(u8::from(*public));
        }
        DrawMsg::AllocImage {
            id,
            screen_id,
            refresh,
            chan,
            repl,
            r,
            clipr,
            color,
        } => {
            out.push(b'b');
            put_u32(out, *id);
            put_u32(out, *screen_id);
            out.push(*refresh as u8);
            put_u32(out, chan.0);
            out.push(u8::from(*repl));
            put_rect(out, *r);
            put_rect(out, *clipr);
            put_u32(out, *color);
        }
        DrawMsg::SetClip { id, repl, clipr } => {
            out.push(b'c');
            put_u32(out, *id);
            out.push(u8::from(*repl));
            put_rect(out, *clipr);
        }
        DrawMsg::Draw {
            dst_id,
            src_id,
            mask_id,
            dstr,
            srcp,
            maskp,
        } => {
            out.push(b'd');
            put_u32(out, *dst_id);
            put_u32(out, *src_id);
            put_u32(out, *mask_id);
            put_rect(out, *dstr);
            put_pt(out, *srcp);
            put_pt(out, *maskp);
        }
        DrawMsg::Debug { on } => {
            out.push(b'D');
            out.push(u8::from(*on));
        }
        DrawMsg::Ellipse {
            filled,
            dst_id,
            src_id,
            center,
            a,
            b,
            thick,
            sp,
            alpha,
            phi,
        } => {
            out.push(if *filled { b'E' } else { b'e' });
            put_u32(out, *dst_id);
            put_u32(out, *src_id);
            put_pt(out, *center);
            put_i32(out, *a);
            put_i32(out, *b);
            put_i32(out, *thick);
            put_pt(out, *sp);
            put_i32(out, *alpha);
            put_i32(out, *phi);
        }
        DrawMsg::FreeImage { id } => {
            out.push(b'f');
            put_u32(out, *id);
        }
        DrawMsg::FreeScreen { id } => {
            out.push(b'F');
            put_u32(out, *id);
        }
        DrawMsg::InitFont { id, n, ascent } => {
            out.push(b'i');
            put_u32(out, *id);
            put_u32(out, *n);
            out.push(*ascent);
        }
        DrawMsg::LoadGlyph {
            cache_id,
            src_id,
            index,
            r,
            sp,
            left,
            width,
        } => {
            out.push(b'l');
            put_u32(out, *cache_id);
            put_u32(out, *src_id);
            put_u16(out, *index);
            put_rect(out, *r);
            put_pt(out, *sp);
            out.push(*left as u8);
            out.push(*width);
        }
        DrawMsg::Line {
            dst_id,
            p0,
            p1,
            end0,
            end1,
            radius,
            src_id,
            sp,
        } => {
            out.push(b'L');
            put_u32(out, *dst_id);
            put_pt(out, *p0);
            put_pt(out, *p1);
            put_i32(out, *end0);
            put_i32(out, *end1);
            put_i32(out, *radius);
            put_u32(out, *src_id);
            put_pt(out, *sp);
        }
        DrawMsg::NameImage { id, attach, name } => {
            let bytes = name.as_bytes();
            let len = bytes.len().min(255);
            out.push(b'N');
            put_u32(out, *id);
            out.push(u8::from(*attach));
            #[allow(clippy::cast_possible_truncation)]
            out.push(len as u8);
            out.extend_from_slice(&bytes[..len]);
        }
        DrawMsg::AttachNamed { id, name } => {
            let bytes = name.as_bytes();
            let len = bytes.len().min(255);
            out.push(b'n');
            put_u32(out, *id);
            #[allow(clippy::cast_possible_truncation)]
            out.push(len as u8);
            out.extend_from_slice(&bytes[..len]);
        }
        DrawMsg::Origin { id, log, scr } => {
            out.push(b'o');
            put_u32(out, *id);
            put_pt(out, *log);
            put_pt(out, *scr);
        }
        DrawMsg::SetOp { op } => {
            out.push(b'O');
            out.push(*op as u8);
        }
        DrawMsg::Poly {
            dst_id,
            end0,
            end1,
            radius,
            src_id,
            sp,
            pts,
        } => {
            if pts.is_empty() {
                return;
            }
            out.push(b'p');
            put_u32(out, *dst_id);
            #[allow(clippy::cast_possible_truncation)]
            put_u16(out, (pts.len() - 1) as u16);
            put_i32(out, *end0);
            put_i32(out, *end1);
            put_i32(out, *radius);
            put_u32(out, *src_id);
            put_pt(out, *sp);
            let mut prev = Point::ZERO;
            for &p in pts {
                put_coord(out, p.x, prev.x);
                put_coord(out, p.y, prev.y);
                prev = p;
            }
        }
        DrawMsg::FillPoly {
            dst_id,
            wind,
            src_id,
            sp,
            pts,
        } => {
            if pts.is_empty() {
                return;
            }
            out.push(b'P');
            put_u32(out, *dst_id);
            #[allow(clippy::cast_possible_truncation)]
            put_u16(out, (pts.len() - 1) as u16);
            put_i32(out, *wind);
            put_i32(out, 0);
            put_i32(out, 0);
            put_u32(out, *src_id);
            put_pt(out, *sp);
            let mut prev = Point::ZERO;
            for &p in pts {
                put_coord(out, p.x, prev.x);
                put_coord(out, p.y, prev.y);
                prev = p;
            }
        }
        DrawMsg::ReadPixels { id, r } => {
            out.push(b'r');
            put_u32(out, *id);
            put_rect(out, *r);
        }
        DrawMsg::String {
            dst_id,
            src_id,
            font_id,
            dp,
            clipr,
            sp,
            bg,
            indices,
        } => {
            out.push(if bg.is_some() { b'x' } else { b's' });
            put_u32(out, *dst_id);
            put_u32(out, *src_id);
            put_u32(out, *font_id);
            put_pt(out, *dp);
            put_rect(out, *clipr);
            put_pt(out, *sp);
            #[allow(clippy::cast_possible_truncation)]
            put_u16(out, indices.len() as u16);
            if let Some((bg_id, bp)) = bg {
                put_u32(out, *bg_id);
                put_pt(out, *bp);
            }
            for &idx in indices {
                put_u16(out, idx);
            }
        }
        DrawMsg::AttachScreen { id, chan } => {
            out.push(b'S');
            put_u32(out, *id);
            put_u32(out, chan.0);
        }
        DrawMsg::OrderLayers { top, ids } => {
            out.push(b't');
            out.push(u8::from(*top));
            #[allow(clippy::cast_possible_truncation)]
            put_u16(out, ids.len() as u16);
            for &id in ids {
                put_u32(out, id);
            }
        }
        DrawMsg::Flush => {
            out.push(b'v');
        }
        DrawMsg::LoadPixels {
            id,
            r,
            compressed,
            data,
        } => {
            out.push(if *compressed { b'Y' } else { b'y' });
            put_u32(out, *id);
            put_rect(out, *r);
            out.extend_from_slice(data);
        }
    }
}

// ---------------------------------------------------------------------------
// Little-endian wire decoding
// ---------------------------------------------------------------------------

struct Cursor<'a> {
    buf: &'a [u8],
    pos: usize,
}

impl<'a> Cursor<'a> {
    fn new(buf: &'a [u8]) -> Self {
        Self { buf, pos: 0 }
    }

    fn remaining(&self) -> usize {
        self.buf.len().saturating_sub(self.pos)
    }

    fn take(&mut self, n: usize) -> Result<&'a [u8], Error> {
        let end = self.pos.checked_add(n).ok_or(Error::BadWireMessage)?;
        let s = self.buf.get(self.pos..end).ok_or(Error::BadWireMessage)?;
        self.pos = end;
        Ok(s)
    }

    fn u8(&mut self) -> Result<u8, Error> {
        Ok(self.take(1)?[0])
    }

    fn u16(&mut self) -> Result<u16, Error> {
        let b = self.take(2)?;
        Ok(u16::from_le_bytes([b[0], b[1]]))
    }

    fn u32(&mut self) -> Result<u32, Error> {
        let b = self.take(4)?;
        Ok(u32::from_le_bytes([b[0], b[1], b[2], b[3]]))
    }

    fn i32(&mut self) -> Result<i32, Error> {
        Ok(self.u32()? as i32)
    }

    fn pt(&mut self) -> Result<Point, Error> {
        Ok(Point::new(self.i32()?, self.i32()?))
    }

    fn rect(&mut self) -> Result<Rectangle, Error> {
        Ok(Rectangle::from_pts(self.pt()?, self.pt()?))
    }

    fn coord(&mut self, prev: i32) -> Result<i32, Error> {
        let b0 = self.u8()?;
        if b0 & 0x80 == 0 {
            Ok(prev.wrapping_add(i32::from(b0) - 64))
        } else {
            let b1 = self.u8()?;
            let b2 = self.u8()?;
            let raw = u32::from(b0 & 0x7f) | (u32::from(b1) << 7) | (u32::from(b2) << 15);
            // Sign-extend 23-bit integer.
            let signed = if raw & (1 << 22) != 0 {
                (raw | 0xff80_0000) as i32
            } else {
                raw as i32
            };
            Ok(signed)
        }
    }
}

/// Decodes a batch of `#i` messages from a `/dev/draw/<n>/data` write buffer.
///
/// Because `y` (uncompressed pixel load) length depends on the target image's
/// channel descriptor, `chan_of_id` resolves an image ID to its [`Chan`]; if
/// `None` is returned (e.g. standalone decode tests), `y`/`Y` consumes the
/// remaining buffer bytes.
pub fn decode_batch<F>(buf: &[u8], mut chan_of_id: F) -> Result<Vec<DrawMsg>, Error>
where
    F: FnMut(u32) -> Option<Chan>,
{
    let mut cur = Cursor::new(buf);
    let mut msgs = Vec::new();
    while cur.remaining() > 0 {
        let op = cur.u8()?;
        let msg = match op {
            b'A' => DrawMsg::AllocScreen {
                id: cur.u32()?,
                image_id: cur.u32()?,
                fill_id: cur.u32()?,
                public: cur.u8()? != 0,
            },
            b'b' => DrawMsg::AllocImage {
                id: cur.u32()?,
                screen_id: cur.u32()?,
                refresh: Refresh::from_u8(cur.u8()?).ok_or(Error::BadWireMessage)?,
                chan: Chan(cur.u32()?),
                repl: cur.u8()? != 0,
                r: cur.rect()?,
                clipr: cur.rect()?,
                color: cur.u32()?,
            },
            b'c' => DrawMsg::SetClip {
                id: cur.u32()?,
                repl: cur.u8()? != 0,
                clipr: cur.rect()?,
            },
            b'd' => DrawMsg::Draw {
                dst_id: cur.u32()?,
                src_id: cur.u32()?,
                mask_id: cur.u32()?,
                dstr: cur.rect()?,
                srcp: cur.pt()?,
                maskp: cur.pt()?,
            },
            b'D' => DrawMsg::Debug { on: cur.u8()? != 0 },
            b'e' | b'E' => DrawMsg::Ellipse {
                filled: op == b'E',
                dst_id: cur.u32()?,
                src_id: cur.u32()?,
                center: cur.pt()?,
                a: cur.i32()?,
                b: cur.i32()?,
                thick: cur.i32()?,
                sp: cur.pt()?,
                alpha: cur.i32()?,
                phi: cur.i32()?,
            },
            b'f' => DrawMsg::FreeImage { id: cur.u32()? },
            b'F' => DrawMsg::FreeScreen { id: cur.u32()? },
            b'i' => DrawMsg::InitFont {
                id: cur.u32()?,
                n: cur.u32()?,
                ascent: cur.u8()?,
            },
            b'l' => DrawMsg::LoadGlyph {
                cache_id: cur.u32()?,
                src_id: cur.u32()?,
                index: cur.u16()?,
                r: cur.rect()?,
                sp: cur.pt()?,
                left: cur.u8()? as i8,
                width: cur.u8()?,
            },
            b'L' => DrawMsg::Line {
                dst_id: cur.u32()?,
                p0: cur.pt()?,
                p1: cur.pt()?,
                end0: cur.i32()?,
                end1: cur.i32()?,
                radius: cur.i32()?,
                src_id: cur.u32()?,
                sp: cur.pt()?,
            },
            b'N' => {
                let id = cur.u32()?;
                let attach = cur.u8()? != 0;
                let j = usize::from(cur.u8()?);
                let name = core::str::from_utf8(cur.take(j)?).map_err(|_| Error::BadWireMessage)?;
                DrawMsg::NameImage {
                    id,
                    attach,
                    name: String::from(name),
                }
            }
            b'n' => {
                let id = cur.u32()?;
                let j = usize::from(cur.u8()?);
                let name = core::str::from_utf8(cur.take(j)?).map_err(|_| Error::BadWireMessage)?;
                DrawMsg::AttachNamed {
                    id,
                    name: String::from(name),
                }
            }
            b'o' => DrawMsg::Origin {
                id: cur.u32()?,
                log: cur.pt()?,
                scr: cur.pt()?,
            },
            b'O' => DrawMsg::SetOp {
                op: DrawOp::from_u8(cur.u8()?).ok_or(Error::BadWireMessage)?,
            },
            b'p' => {
                let dst_id = cur.u32()?;
                let n = usize::from(cur.u16()?) + 1;
                let end0 = cur.i32()?;
                let end1 = cur.i32()?;
                let radius = cur.i32()?;
                let src_id = cur.u32()?;
                let sp = cur.pt()?;
                let mut pts = Vec::with_capacity(n);
                let mut prev = Point::ZERO;
                for _ in 0..n {
                    let x = cur.coord(prev.x)?;
                    let y = cur.coord(prev.y)?;
                    prev = Point::new(x, y);
                    pts.push(prev);
                }
                DrawMsg::Poly {
                    dst_id,
                    end0,
                    end1,
                    radius,
                    src_id,
                    sp,
                    pts,
                }
            }
            b'P' => {
                let dst_id = cur.u32()?;
                let n = usize::from(cur.u16()?) + 1;
                let wind = cur.i32()?;
                let _ign0 = cur.i32()?;
                let _ign1 = cur.i32()?;
                let src_id = cur.u32()?;
                let sp = cur.pt()?;
                let mut pts = Vec::with_capacity(n);
                let mut prev = Point::ZERO;
                for _ in 0..n {
                    let x = cur.coord(prev.x)?;
                    let y = cur.coord(prev.y)?;
                    prev = Point::new(x, y);
                    pts.push(prev);
                }
                DrawMsg::FillPoly {
                    dst_id,
                    wind,
                    src_id,
                    sp,
                    pts,
                }
            }
            b'r' => DrawMsg::ReadPixels {
                id: cur.u32()?,
                r: cur.rect()?,
            },
            b's' | b'x' => {
                let dst_id = cur.u32()?;
                let src_id = cur.u32()?;
                let font_id = cur.u32()?;
                let dp = cur.pt()?;
                let clipr = cur.rect()?;
                let sp = cur.pt()?;
                let n = usize::from(cur.u16()?);
                let bg = if op == b'x' {
                    Some((cur.u32()?, cur.pt()?))
                } else {
                    None
                };
                let mut indices = Vec::with_capacity(n);
                for _ in 0..n {
                    indices.push(cur.u16()?);
                }
                DrawMsg::String {
                    dst_id,
                    src_id,
                    font_id,
                    dp,
                    clipr,
                    sp,
                    bg,
                    indices,
                }
            }
            b'S' => DrawMsg::AttachScreen {
                id: cur.u32()?,
                chan: Chan(cur.u32()?),
            },
            b't' => {
                let top = cur.u8()? != 0;
                let n = usize::from(cur.u16()?);
                let mut ids = Vec::with_capacity(n);
                for _ in 0..n {
                    ids.push(cur.u32()?);
                }
                DrawMsg::OrderLayers { top, ids }
            }
            b'v' => DrawMsg::Flush,
            b'y' | b'Y' => {
                let id = cur.u32()?;
                let r = cur.rect()?;
                let compressed = op == b'Y';
                let payload = if !compressed
                    && let Some(chan) = chan_of_id(id)
                    && let (Ok(w), Ok(h)) = (usize::try_from(r.dx()), usize::try_from(r.dy()))
                {
                    let need = chan.bytes_per_line(w).checked_mul(h).ok_or(Error::TooLarge)?;
                    cur.take(need)?.to_vec()
                } else {
                    let rem = cur.remaining();
                    cur.take(rem)?.to_vec()
                };
                DrawMsg::LoadPixels {
                    id,
                    r,
                    compressed,
                    data: payload,
                }
            }
            _ => return Err(Error::BadWireMessage),
        };
        msgs.push(msg);
    }
    Ok(msgs)
}

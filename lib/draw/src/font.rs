//! TrueType-backed `Font` with lazy Plan 9 subfont rasterization and `#i` font
//! cache upload.

use alloc::collections::BTreeMap;
use alloc::vec;
use alloc::vec::Vec;

use memdraw::{Chan, DrawMsg, Point, Rectangle};
use r::{Access, OpenFlags, OpenMode};
use ttf::{FontFace, Subfont, scaled_metrics};

use crate::display::Display;

pub const DEFAULT_SANS_PATH: &str = "/lib/font/ttf/LiberationSans-Regular.ttf";
pub const DEFAULT_MONO_PATH: &str = "/lib/font/ttf/LiberationMono-Regular.ttf";

const BLOCK_SIZE: u32 = 128;

#[derive(Debug)]
struct CachedBlock {
    subfont: Subfont,
    /// Uploaded `#i` font cache image ID (`None` until first draw on a `Display`).
    font_id: Option<u32>,
}

/// Scalable vector font backed by `lib/ttf`, lazily generating and uploading
/// 128-codepoint Plan 9 subfont blocks on demand.
#[derive(Debug)]
pub struct Font {
    ttf_bytes: Vec<u8>,
    pub px_height: i32,
    pub height: i32,
    pub ascent: i32,
    blocks: BTreeMap<u32, CachedBlock>,
}

impl Font {
    /// Constructs a `Font` from owned `.ttf` bytes at `px_height` pixels per em.
    pub fn from_bytes(ttf_bytes: Vec<u8>, px_height: i32) -> Result<Self, &'static str> {
        let px_height = px_height.clamp(6, 128);
        let (height, ascent) = {
            let face = FontFace::parse(&ttf_bytes).map_err(|_| "bad ttf font")?;
            let sm = scaled_metrics(&face, px_height);
            (sm.height.max(px_height), sm.ascent.max(1))
        };
        let mut f = Self {
            ttf_bytes,
            px_height,
            height,
            ascent,
            blocks: BTreeMap::new(),
        };
        // Pre-warm printable ASCII block (0x00..0x80) so measurements are instant.
        f.ensure_block(0);
        Ok(f)
    }

    /// Loads a TrueType font file from `path`, scaling `pt_size` by `dpi`.
    pub fn load_file(path: &str, pt_size: i32, dpi: u32) -> Result<Self, &'static str> {
        let bytes = read_whole_file(path)?;
        let px = ((pt_size.max(6) * dpi.cast_signed()) + 36) / 72;
        Self::from_bytes(bytes, px)
    }

    pub fn load_sans(display: &Display, pt_size: i32) -> Result<Self, &'static str> {
        Self::load_file(DEFAULT_SANS_PATH, pt_size, display.dpi.dpi)
    }

    pub fn load_mono(display: &Display, pt_size: i32) -> Result<Self, &'static str> {
        Self::load_file(DEFAULT_MONO_PATH, pt_size, display.dpi.dpi)
    }

    fn ensure_block(&mut self, block_idx: u32) -> &mut CachedBlock {
        self.blocks.entry(block_idx).or_insert_with(|| {
            let face = FontFace::parse(&self.ttf_bytes).expect("validated ttf");
            let subfont = Subfont::build_range(&face, self.px_height, block_idx * BLOCK_SIZE, BLOCK_SIZE as usize);
            CachedBlock { subfont, font_id: None }
        })
    }

    fn ensure_uploaded(&mut self, display: &mut Display, block_idx: u32) -> u32 {
        let needs_upload = self.ensure_block(block_idx).font_id.is_none();
        if !needs_upload {
            return self.blocks[&block_idx].font_id.expect("cached");
        }
        let sf = self.blocks[&block_idx].subfont.clone();
        let strip_r = sf.bits.r;
        let src_id = display.alloc_image(strip_r, Chan::GREY8, false, 0);
        let mut raw = vec![0u8; sf.bits.width * sf.bits.height];
        let _ = sf.bits.unload(strip_r, &mut raw);
        display.load_pixels(src_id, strip_r, &raw);

        let font_id = display.alloc_image(strip_r, Chan::GREY8, false, 0);
        display.push_msg(&DrawMsg::InitFont {
            id: font_id,
            #[allow(clippy::cast_possible_truncation)]
            n: sf.n as u32,
            #[allow(clippy::cast_possible_truncation)]
            ascent: sf.ascent.min(255) as u8,
        });
        for i in 0..sf.n {
            let fc = sf.info[i];
            let next_x = sf.info[i + 1].x;
            let gr = Rectangle::new(
                i32::from(fc.x),
                i32::from(fc.top),
                i32::from(next_x),
                i32::from(fc.bottom),
            );
            #[allow(clippy::cast_possible_truncation)]
            display.push_msg(&DrawMsg::LoadGlyph {
                cache_id: font_id,
                src_id,
                index: i as u16,
                r: gr,
                sp: gr.min,
                left: fc.left,
                width: fc.width,
            });
        }
        display.free_image(src_id);
        self.blocks.get_mut(&block_idx).expect("exists").font_id = Some(font_id);
        font_id
    }

    /// Horizontal advance of a single character in pixels.
    pub fn char_width(&mut self, ch: char) -> i32 {
        if ch == '\t' {
            return self.char_width(' ') * 4;
        }
        let cp = u32::from(ch);
        let blk = cp / BLOCK_SIZE;
        let idx = (cp % BLOCK_SIZE) as usize;
        let cb = self.ensure_block(blk);
        i32::from(cb.subfont.info.get(idx).map_or(0, |fc| fc.width))
    }

    /// Horizontal width of UTF-8 string `s` in pixels.
    pub fn string_width(&mut self, s: &str) -> i32 {
        let mut w = 0i32;
        for ch in s.chars() {
            w += self.char_width(ch);
        }
        w
    }

    /// Draws UTF-8 string `s` at top-left `pt` onto `dst` in `color`, clipped to
    /// `clipr`, returning the final pen position `(end_x, pt.y)`.
    pub fn draw_string(
        &mut self,
        display: &mut Display,
        dst: u32,
        pt: Point,
        color: u32,
        clipr: Rectangle,
        s: &str,
    ) -> Point {
        if s.is_empty() || clipr.is_empty() {
            return pt;
        }
        let src_id = display.color(color);
        let mut pen_x = pt.x;
        let baseline_y = pt.y + self.ascent;
        let mut cur_blk: Option<u32> = None;
        let mut run_start_x = pen_x;
        let mut run_indices: Vec<u16> = Vec::new();

        let flush_run = |font: &mut Font, display: &mut Display, blk: u32, rx: i32, indices: &mut Vec<u16>| {
            if indices.is_empty() {
                return;
            }
            let font_id = font.ensure_uploaded(display, blk);
            display.push_msg(&DrawMsg::String {
                dst_id: dst,
                src_id,
                font_id,
                dp: Point::new(rx, baseline_y),
                clipr,
                sp: Point::ZERO,
                bg: None,
                indices: core::mem::take(indices),
            });
        };

        for ch in s.chars() {
            if ch == '\t' {
                if let Some(b) = cur_blk.take() {
                    flush_run(self, display, b, run_start_x, &mut run_indices);
                }
                pen_x += self.char_width(' ') * 4;
                continue;
            }
            let cp = u32::from(ch);
            let blk = cp / BLOCK_SIZE;
            #[allow(clippy::cast_possible_truncation)]
            let idx = (cp % BLOCK_SIZE) as u16;
            if cur_blk != Some(blk) {
                if let Some(b) = cur_blk {
                    flush_run(self, display, b, run_start_x, &mut run_indices);
                }
                cur_blk = Some(blk);
                run_start_x = pen_x;
            }
            let adv = self.char_width(ch);
            run_indices.push(idx);
            pen_x += adv;
        }
        if let Some(b) = cur_blk {
            flush_run(self, display, b, run_start_x, &mut run_indices);
        }
        Point::new(pen_x, pt.y)
    }
}

fn read_whole_file(path: &str) -> Result<Vec<u8>, &'static str> {
    let c = r::cstr(path.as_bytes()).map_err(|_| "bad font path")?;
    let fd = r::open(
        &c,
        OpenMode {
            access: Access::Read,
            flags: OpenFlags::empty(),
        },
    )
    .map_err(|_| "cannot open font file")?;
    let mut out = Vec::new();
    let mut chunk = [0u8; 8192];
    loop {
        match r::read(fd, &mut chunk) {
            Ok(0) => break,
            Ok(n) => out.extend_from_slice(&chunk[..n]),
            Err(_) => {
                let _ = r::close(fd);
                return Err("read font file failed");
            }
        }
    }
    let _ = r::close(fd);
    Ok(out)
}

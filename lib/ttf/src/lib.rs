//! Pure-Rust `no_std` + `alloc` TrueType parser and analytic antialiased
//! Plan 9 subfont rasterizer (`#![forbid(unsafe_code)]`).

#![cfg_attr(not(test), no_std)]
#![forbid(unsafe_code)]
#![allow(
    clippy::cast_possible_truncation,
    clippy::cast_possible_wrap,
    clippy::cast_sign_loss,
    clippy::similar_names
)]

extern crate alloc;

pub mod raster;
pub mod sfnt;
pub mod subfont;

pub use raster::{RasterGlyph, ScaledMetrics, rasterize_char, rasterize_glyph, scaled_metrics};
pub use sfnt::{Error, FontFace, FontMetrics, GlyphOutline, HMetrics, OutlinePoint};
pub use subfont::{FontChar, Subfont};

#[cfg(test)]
mod tests {
    use super::*;
    use memdraw::{Chan, DrawOp, MemImage, Point, Rectangle, encode_png, memdraw};

    const SANS_TTF: &[u8] = include_bytes!("../../../root/lib/font/ttf/LiberationSans-Regular.ttf");
    const MONO_TTF: &[u8] = include_bytes!("../../../root/lib/font/ttf/LiberationMono-Regular.ttf");

    #[test]
    fn parse_bundled_liberation_fonts() {
        let sans = FontFace::parse(SANS_TTF).expect("parse LiberationSans");
        let mono = FontFace::parse(MONO_TTF).expect("parse LiberationMono");
        assert!(sans.metrics().units_per_em >= 1000);
        assert!(sans.metrics().ascent > 0);
        assert!(sans.metrics().descent < 0);
        assert_ne!(sans.glyph_id('A'), 0);
        assert_ne!(sans.glyph_id('é'), 0);
        assert_ne!(mono.glyph_id('M'), 0);
        // Monospace glyphs must share identical advance width.
        assert_eq!(
            mono.hmetrics(mono.glyph_id('i')).advance_width,
            mono.hmetrics(mono.glyph_id('W')).advance_width
        );
    }

    #[test]
    fn rasterize_simple_and_compound_glyphs_1x_and_2x() {
        let sans = FontFace::parse(SANS_TTF).unwrap();
        let g1 = rasterize_char(&sans, 'A', 14);
        let g2 = rasterize_char(&sans, 'A', 28);
        assert!(g1.width > 4 && g1.height > 6);
        assert!(g2.width >= g1.width * 2 - 2);
        assert!(g1.bitmap.iter().any(|&v| v > 200));
        // Antialiased edge pixels should include intermediate coverage values.
        assert!(g1.bitmap.iter().any(|&v| v > 10 && v < 245));

        // Compound glyph (`é` = `e` + acute accent).
        let accented = rasterize_char(&sans, 'é', 16);
        assert!(accented.width > 4 && accented.height > 8);
        assert!(accented.bitmap.iter().any(|&v| v > 200));
    }

    #[test]
    fn build_ascii_subfont_and_render_banner() {
        let sans = FontFace::parse(SANS_TTF).unwrap();
        let sf = Subfont::build_range(&sans, 16, 0x20, 96);
        assert_eq!(sf.n, 96);
        assert_eq!(sf.info.len(), 97);
        assert!(sf.bits.width > 200);

        let mut canvas = MemImage::new(Rectangle::new(0, 0, 240, 32), Chan::RGBA32, false, 0xffff_eaff).unwrap();
        let ink = MemImage::solid(0x0000_00ff);
        let mut x = 8i32;
        for ch in "Plan R: rio & acme".chars() {
            if let Some((_, fc, r)) = sf.glyph_char(ch) {
                if !r.is_empty() {
                    let dr = Rectangle::new(
                        x + i32::from(fc.left),
                        6 + i32::from(fc.top),
                        x + i32::from(fc.left) + r.dx(),
                        6 + i32::from(fc.bottom),
                    );
                    memdraw(
                        &mut canvas,
                        dr,
                        &ink,
                        Point::ZERO,
                        Some(&sf.bits),
                        r.min,
                        DrawOp::SoverD,
                    );
                }
                x += i32::from(fc.width);
            }
        }
        assert!(x > 100);
        // Verify we inked real text pixels on the pale-yellow acme background.
        let inked = canvas.pixels.iter().filter(|p| p.r < 128).count();
        assert!(inked > 200, "expected >200 inked pixels, got {inked}");
        let png = encode_png(&canvas);
        assert!(png.starts_with(b"\x89PNG\r\n\x1a\n"));
    }
}

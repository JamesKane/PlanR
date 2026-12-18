//! Pure-Rust Plan R `memdraw`, `memlayer`, `#i` draw wire protocol codec
//! (ADR 0013), and PNG/PPM image codecs (`#![forbid(unsafe_code)]`).

#![cfg_attr(not(test), no_std)]
#![forbid(unsafe_code)]
#![allow(
    clippy::cast_possible_truncation,
    clippy::cast_possible_wrap,
    clippy::cast_sign_loss,
    clippy::similar_names,
    clippy::too_many_lines
)]

extern crate alloc;

pub mod draw;
pub mod engine;
pub mod geom;
pub mod image;
pub mod layer;
pub mod pixel;
pub mod png;
pub mod wire;

pub use draw::{
    END_ARROW, END_DISC, END_SQUARE, memborder, memdraw, memdraw_self, memellipse, memfill_ellipse, memfill_poly,
    memline, mempoly,
};
pub use engine::DrawServer;
pub use geom::{Point, Rectangle};
pub use image::{Error, MemImage, premul};
pub use layer::{LayerId, MemLayer, MemScreen, Refresh};
pub use pixel::{Chan, DrawOp, Rgba, composite, mul255};
pub use png::{decode_png, decode_ppm, encode_png, encode_ppm};
pub use wire::{CtlInfo, DpiInfo, DrawMsg, decode_batch, encode_msg};

#[cfg(test)]
mod tests {
    use alloc::string::String;
    use alloc::vec;
    use alloc::vec::Vec;

    use super::*;

    #[test]
    fn chan_format_and_parse_roundtrip() {
        for (ch, s, depth) in [
            (Chan::RGBA32, "r8g8b8a8", 32),
            (Chan::XRGB32, "x8r8g8b8", 32),
            (Chan::ARGB32, "a8r8g8b8", 32),
            (Chan::RGB24, "r8g8b8", 24),
            (Chan::GREY8, "k8", 8),
            (Chan::GREY1, "k1", 1),
            (Chan::CMAP8, "m8", 8),
        ] {
            assert_eq!(ch.to_plan9_str(), s);
            assert_eq!(Chan::parse(s), Some(ch));
            assert_eq!(ch.depth(), depth);
        }
    }

    #[test]
    fn porter_duff_sover_and_mask_blending() {
        let mut dst = MemImage::new(Rectangle::new(0, 0, 8, 8), Chan::RGBA32, false, 0x0000_ffff).unwrap();
        // 50% red over opaque blue -> ~(128, 0, 128, 255).
        let src = MemImage::solid(0xff00_0080);
        memdraw(
            &mut dst,
            Rectangle::new(2, 2, 6, 6),
            &src,
            Point::ZERO,
            None,
            Point::ZERO,
            DrawOp::SoverD,
        );
        let p = dst.get_pixel(3, 3);
        assert_eq!(p.a, 255);
        assert!((i32::from(p.r) - 128).abs() <= 1, "r={}", p.r);
        assert_eq!(p.g, 0);
        assert!((i32::from(p.b) - 127).abs() <= 1, "b={}", p.b);
        // Outside rect untouched.
        assert_eq!(dst.get_pixel(0, 0), Rgba::new(0, 0, 255, 255));

        // GREY8 mask antialiased draw (text hot path).
        let mask = MemImage::from_grey8(Rectangle::new(0, 0, 2, 2), &[0, 128, 255, 64]).unwrap();
        let white = MemImage::solid(0xffff_ffff);
        let mut bg = MemImage::new(Rectangle::new(0, 0, 2, 2), Chan::XRGB32, false, 0x0000_00ff).unwrap();
        let bg_r = bg.r;
        memdraw(
            &mut bg,
            bg_r,
            &white,
            Point::ZERO,
            Some(&mask),
            Point::ZERO,
            DrawOp::SoverD,
        );
        assert_eq!(bg.get_pixel(0, 0), Rgba::BLACK);
        assert_eq!(bg.get_pixel(1, 0), Rgba::new(128, 128, 128, 255));
        assert_eq!(bg.get_pixel(0, 1), Rgba::WHITE);
        assert_eq!(bg.get_pixel(1, 1), Rgba::new(64, 64, 64, 255));
    }

    #[test]
    fn memlayer_occlusion_and_z_order() {
        let fb = MemImage::new(Rectangle::new(0, 0, 64, 64), Chan::XRGB32, false, 0x2020_20ff).unwrap();
        let bg = MemImage::solid(0x2020_20ff);
        let mut scr = MemScreen::new(fb, bg);

        // Layer 1 (red) at [10..40, 10..40], Layer 2 (green) overlapping at [20..50, 20..50].
        scr.alloc_layer(
            1,
            Rectangle::new(10, 10, 40, 40),
            Chan::XRGB32,
            Refresh::Backup,
            0xff00_00ff,
        )
        .unwrap();
        scr.alloc_layer(
            2,
            Rectangle::new(20, 20, 50, 50),
            Chan::XRGB32,
            Refresh::Backup,
            0x00ff_00ff,
        )
        .unwrap();
        assert_eq!(scr.image.get_pixel(15, 15), Rgba::new(255, 0, 0, 255));
        assert_eq!(scr.image.get_pixel(25, 25), Rgba::new(0, 255, 0, 255));

        // Drawing blue into occluded layer 1 must NOT bleed over layer 2,
        // but MUST update layer 1's visible region and backing store.
        let blue = MemImage::solid(0x0000_ffff);
        scr.draw_on_layer(
            1,
            Rectangle::new(10, 10, 40, 40),
            &blue,
            Point::ZERO,
            None,
            Point::ZERO,
            DrawOp::S,
        )
        .unwrap();
        assert_eq!(scr.image.get_pixel(15, 15), Rgba::new(0, 0, 255, 255));
        assert_eq!(scr.image.get_pixel(25, 25), Rgba::new(0, 255, 0, 255));

        // Raising layer 1 reveals its updated blue backing store at (25, 25).
        scr.to_front(&[1]);
        assert_eq!(scr.image.get_pixel(25, 25), Rgba::new(0, 0, 255, 255));

        // Freeing layer 1 restores green underneath.
        assert!(scr.free_layer(1));
        assert_eq!(scr.image.get_pixel(15, 15), Rgba::new(0x20, 0x20, 0x20, 255));
        assert_eq!(scr.image.get_pixel(25, 25), Rgba::new(0, 255, 0, 255));
    }

    #[test]
    fn wire_codec_roundtrip() {
        let msgs = vec![
            DrawMsg::AllocScreen {
                id: 1,
                image_id: 0,
                fill_id: 2,
                public: true,
            },
            DrawMsg::AllocImage {
                id: 3,
                screen_id: 1,
                refresh: Refresh::Backup,
                chan: Chan::RGBA32,
                repl: false,
                r: Rectangle::new(10, 20, 110, 120),
                clipr: Rectangle::new(10, 20, 110, 120),
                color: 0xffff_eaff,
            },
            DrawMsg::SetOp { op: DrawOp::SoverD },
            DrawMsg::Draw {
                dst_id: 3,
                src_id: 4,
                mask_id: 5,
                dstr: Rectangle::new(12, 22, 50, 60),
                srcp: Point::new(0, 0),
                maskp: Point::new(1, 2),
            },
            DrawMsg::Poly {
                dst_id: 3,
                end0: END_SQUARE,
                end1: END_DISC,
                radius: 1,
                src_id: 4,
                sp: Point::ZERO,
                pts: vec![Point::new(5, 5), Point::new(50, 10), Point::new(500, -200)],
            },
            DrawMsg::String {
                dst_id: 3,
                src_id: 4,
                font_id: 7,
                dp: Point::new(15, 30),
                clipr: Rectangle::new(10, 20, 110, 120),
                sp: Point::ZERO,
                bg: None,
                indices: vec![65, 66, 67],
            },
            DrawMsg::NameImage {
                id: 3,
                attach: true,
                name: String::from("rio.win.1"),
            },
            DrawMsg::OrderLayers {
                top: true,
                ids: vec![3],
            },
            DrawMsg::Flush,
        ];
        let mut buf = Vec::new();
        for m in &msgs {
            encode_msg(m, &mut buf);
        }
        let decoded = decode_batch(&buf, |_| Some(Chan::RGBA32)).unwrap();
        assert_eq!(decoded, msgs);
    }

    #[test]
    fn ctl_and_dpi_roundtrip() {
        let ctl = CtlInfo {
            client_id: 1,
            image_id: 0,
            chan: Chan::XRGB32,
            repl: false,
            r: Rectangle::new(0, 0, 1024, 768),
            clipr: Rectangle::new(0, 0, 1024, 768),
        };
        let s = ctl.format();
        assert_eq!(s.len(), 144);
        assert_eq!(CtlInfo::parse(&s), Some(ctl));

        let dpi = DpiInfo::from_dpi(192);
        assert_eq!(dpi.scale_px(12), 24);
        assert_eq!(DpiInfo::parse(&dpi.format()), Some(dpi));
    }

    #[test]
    fn png_and_ppm_roundtrip() {
        let mut img = MemImage::new(Rectangle::new(0, 0, 16, 12), Chan::RGBA32, false, 0x1122_33ff).unwrap();
        let yellow = MemImage::solid(0xffff_eaff);
        memfill_ellipse(&mut img, Point::new(8, 6), 5, 4, &yellow, Point::ZERO, DrawOp::S);
        let png = encode_png(&img);
        let decoded = decode_png(&png).unwrap();
        assert_eq!(decoded.width, img.width);
        assert_eq!(decoded.height, img.height);
        assert_eq!(decoded.pixels, img.pixels);

        let ppm = encode_ppm(&img);
        let decoded_ppm = decode_ppm(&ppm).unwrap();
        assert_eq!(decoded_ppm.pixels, img.pixels);
    }

    #[test]
    fn plan9_rle_decompression() {
        // Literal "ABCD" (0x83, A, B, C, D) + repeat offset 4 len 4 (c = ((4-3)<<2)|0 = 4, low = 3)
        let comp = [0x83u8, b'A', b'B', b'C', b'D', 0x04, 0x03];
        let raw = image::decompress_plan9_rle(&comp, 8).unwrap();
        assert_eq!(raw, b"ABCDABCD");
    }

    #[test]
    fn draw_server_multi_client_named_layer_and_font() {
        let mut srv = DrawServer::new(128, 128, DpiInfo::default());
        let (rio, _) = srv.new_client();
        let (acme, _) = srv.new_client();

        // rio allocates desktop fill, public screen 1, and window layer 2 named "rio.win.1".
        let mut batch = Vec::new();
        encode_msg(
            &DrawMsg::AllocImage {
                id: 1,
                screen_id: 0,
                refresh: Refresh::Backup,
                chan: Chan::RGBA32,
                repl: true,
                r: Rectangle::new(0, 0, 1, 1),
                clipr: Rectangle::new(0, 0, 1, 1),
                color: 0x7777_77ff,
            },
            &mut batch,
        );
        encode_msg(
            &DrawMsg::AllocScreen {
                id: 1,
                image_id: 0,
                fill_id: 1,
                public: true,
            },
            &mut batch,
        );
        encode_msg(
            &DrawMsg::AllocImage {
                id: 2,
                screen_id: 1,
                refresh: Refresh::Backup,
                chan: Chan::XRGB32,
                repl: false,
                r: Rectangle::new(10, 10, 90, 90),
                clipr: Rectangle::new(10, 10, 90, 90),
                color: 0xffff_eaff,
            },
            &mut batch,
        );
        encode_msg(
            &DrawMsg::NameImage {
                id: 2,
                attach: true,
                name: String::from("rio.win.1"),
            },
            &mut batch,
        );
        encode_msg(&DrawMsg::Flush, &mut batch);
        let dirty = srv.exec_data(rio, &batch).unwrap();
        assert!(dirty.is_some());
        assert_eq!(srv.screen.get_pixel(5, 5), Rgba::new(0x77, 0x77, 0x77, 255));
        assert_eq!(srv.screen.get_pixel(20, 20), Rgba::new(0xff, 0xff, 0xea, 255));

        // acme attaches to "rio.win.1" as local id 10, loads a 4x4 solid glyph, and draws it.
        let mut abatch = Vec::new();
        encode_msg(
            &DrawMsg::AttachNamed {
                id: 10,
                name: String::from("rio.win.1"),
            },
            &mut abatch,
        );
        encode_msg(
            &DrawMsg::AllocImage {
                id: 11,
                screen_id: 0,
                refresh: Refresh::Backup,
                chan: Chan::RGBA32,
                repl: true,
                r: Rectangle::new(0, 0, 1, 1),
                clipr: Rectangle::new(0, 0, 1, 1),
                color: 0x0000_00ff,
            },
            &mut abatch,
        );
        encode_msg(
            &DrawMsg::AllocImage {
                id: 12,
                screen_id: 0,
                refresh: Refresh::Backup,
                chan: Chan::GREY8,
                repl: false,
                r: Rectangle::new(0, 0, 4, 4),
                clipr: Rectangle::new(0, 0, 4, 4),
                color: 0xffff_ffff,
            },
            &mut abatch,
        );
        encode_msg(
            &DrawMsg::InitFont {
                id: 12,
                n: 2,
                ascent: 4,
            },
            &mut abatch,
        );
        encode_msg(
            &DrawMsg::LoadGlyph {
                cache_id: 12,
                src_id: 12,
                index: 1,
                r: Rectangle::new(0, 0, 4, 4),
                sp: Point::ZERO,
                left: 0,
                width: 5,
            },
            &mut abatch,
        );
        encode_msg(
            &DrawMsg::String {
                dst_id: 10,
                src_id: 11,
                font_id: 12,
                dp: Point::new(20, 24),
                clipr: Rectangle::new(10, 10, 90, 90),
                sp: Point::ZERO,
                bg: None,
                indices: vec![1],
            },
            &mut abatch,
        );
        encode_msg(&DrawMsg::Flush, &mut abatch);
        assert!(srv.exec_data(acme, &abatch).unwrap().is_some());
        assert_eq!(srv.screen.get_pixel(21, 21), Rgba::BLACK);

        // Close rio -> screen restored to background.
        let _ = srv.close_client(acme);
        let _ = srv.close_client(rio);
    }
}

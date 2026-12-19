//! Plan R user-space graphics & UI library (`libdraw` + `libframe` + `menuhit`).

#![cfg_attr(not(test), no_std)]
#![forbid(unsafe_code)]
#![allow(clippy::cast_possible_truncation, clippy::cast_possible_wrap, clippy::cast_sign_loss)]

extern crate alloc;

pub mod display;
pub mod event;
pub mod font;
pub mod frame;
pub mod menu;

pub use display::{
    COL_ACME_BODY, COL_ACME_BORDER, COL_ACME_DIRTY, COL_ACME_SEL, COL_ACME_TAG, COL_ACME_TAG_BORDER, COL_ACME_TAG_SEL,
    COL_BLACK, COL_GREY_BG, COL_MENU_BG, COL_MENU_BORDER, COL_MENU_SEL, COL_RIO_ACTIVE, COL_RIO_INACTIVE, COL_RIO_SEL,
    COL_SAM_BODY, COL_SAM_CMD, COL_SCROLL_BG, COL_SCROLL_FG, COL_STAT_BLUE, COL_STAT_GREEN, COL_STAT_ORANGE, COL_WHITE,
    Display,
};
pub use event::{
    KALTTAB, KBS, KDEL, KDOWN, KEND, KEOF, KESC, KHOME, KINS, KLEFT, KMUTE, KNAK, KNEXTTRACK, KPGDOWN, KPGUP,
    KPLAYPAUSE, KPREVTRACK, KRIGHT, KSOH, KSTOPMEDIA, KUP, KVOLDOWN, KVOLUP, KWORD, KeyboardCtl, Mouse, MouseCtl,
    is_media_key, parse_kbd_msg, parse_mouse_msg, read_snarf, set_cursor, warp_mouse, write_snarf,
};
pub use font::{DEFAULT_MONO_PATH, DEFAULT_SANS_PATH, Font};
pub use frame::{Frame, FrameColors, VisualLine};
pub use memdraw::{Chan, DpiInfo, DrawOp, Point, Rectangle};
pub use menu::{Menu, menuhit};

#[cfg(test)]
mod tests {
    use super::*;

    const MONO_TTF: &[u8] = include_bytes!("../../../root/lib/font/ttf/LiberationMono-Regular.ttf");

    #[test]
    fn parse_mouse_and_kbd_messages() {
        let m = parse_mouse_msg(b"m        120         240           5       99123 ").unwrap();
        assert_eq!(m.xy, Point::new(120, 240));
        assert_eq!(m.buttons, 5);
        assert_eq!(m.msec, 99123);
        assert!(!m.resized);

        let r = parse_mouse_msg(b"r          0           0           0           0 ").unwrap();
        assert!(r.resized);

        assert_eq!(parse_kbd_msg(b"ca\0"), Some('a'));
        assert_eq!(parse_kbd_msg("c\u{F00E}\0".as_bytes()), Some(KUP));
        assert_eq!(parse_kbd_msg(b"kshift\0"), None);
    }

    #[test]
    fn frame_insert_delete_wrap_and_hit_test() {
        let mut font = Font::from_bytes(MONO_TTF.to_vec(), 14).unwrap();
        let mut fr = Frame::new(Rectangle::new(0, 0, 120, 100), FrameColors::default());
        fr.insert(0, "hello world\nsecond line here");
        let lines = fr.layout(&mut font);
        assert!(lines.len() >= 2);
        assert!(lines[0].has_newline);

        // Hit-testing roundtrip: pt_of_char -> char_of_pt.
        let p = fr.pt_of_char(6, &mut font);
        assert_eq!(fr.char_of_pt(Point::new(p.x + 1, p.y + 1), &mut font), 6);

        // Delete & selection replacement.
        fr.p0 = 6;
        fr.p1 = 11;
        assert_eq!(fr.selected_text(), "world");
        fr.replace_selection("planr");
        assert!(fr.text().starts_with("hello planr\n"));
        assert_eq!((fr.p0, fr.p1), (11, 11));
    }
}

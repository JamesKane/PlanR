//! Classic Plan 9 popup menu (`menuhit`).

use memdraw::{Chan, Point, Rectangle};

use crate::display::{COL_BLACK, COL_MENU_BG, COL_MENU_BORDER, COL_MENU_SEL, COL_WHITE, Display};
use crate::event::{Mouse, MouseCtl};
use crate::font::Font;

/// A Plan 9 popup menu tracking its last selected index.
#[derive(Debug)]
pub struct Menu<'a> {
    pub items: &'a [&'a str],
    pub last_hit: usize,
}

impl<'a> Menu<'a> {
    #[must_use]
    pub const fn new(items: &'a [&'a str]) -> Self {
        Self { items, last_hit: 0 }
    }
}

/// Displays `menu` anchored at `initial.xy` while mouse `button` (`1`, `2`, or `4`)
/// is held, highlighting the hovered entry and returning `Some(index)` if the
/// button is released inside an item.
#[allow(clippy::too_many_arguments)]
pub fn menuhit(
    button: u32,
    initial: Mouse,
    mctl: &MouseCtl,
    display: &mut Display,
    dst: u32,
    bounds: Rectangle,
    font: &mut Font,
    menu: &mut Menu<'_>,
) -> Option<usize> {
    if menu.items.is_empty() {
        return None;
    }
    let pad_x = display.scale(10);
    let item_h = font.height + display.scale(4);
    let border = display.scale(2);

    let mut max_w = display.scale(64);
    for &label in menu.items {
        max_w = max_w.max(font.string_width(label) + pad_x * 2);
    }
    let total_h = item_h * (menu.items.len() as i32) + border * 2;
    let total_w = max_w + border * 2;

    let last = menu.last_hit.min(menu.items.len() - 1);
    let mut x0 = initial.xy.x - total_w / 2;
    let mut y0 = initial.xy.y - (last as i32) * item_h - item_h / 2 - border;
    x0 = x0.clamp(bounds.min.x, (bounds.max.x - total_w).max(bounds.min.x));
    y0 = y0.clamp(bounds.min.y, (bounds.max.y - total_h).max(bounds.min.y));
    let menu_r = Rectangle::new(x0, y0, x0 + total_w, y0 + total_h).clip(bounds);

    // Save pixels underneath so releasing the menu restores the screen cleanly.
    let save_id = display.alloc_image(menu_r, Chan::XRGB32, false, 0);
    display.draw(save_id, menu_r, dst, menu_r.min, 0, Point::ZERO);

    let mut sel: Option<usize> = hit_item(menu_r, border, item_h, menu.items.len(), initial.xy);
    draw_menu(display, dst, menu_r, border, item_h, pad_x, font, menu.items, sel);
    let _ = display.flush();

    while let Some(m) = mctl.ch.recv() {
        let next_sel = hit_item(menu_r, border, item_h, menu.items.len(), m.xy);
        if next_sel != sel {
            sel = next_sel;
            draw_menu(display, dst, menu_r, border, item_h, pad_x, font, menu.items, sel);
            let _ = display.flush();
        }
        if m.buttons & button == 0 {
            break;
        }
    }

    // Restore pixels underneath and free backing image.
    display.draw(dst, menu_r, save_id, menu_r.min, 0, Point::ZERO);
    display.free_image(save_id);
    let _ = display.flush();

    if let Some(idx) = sel {
        menu.last_hit = idx;
    }
    sel
}

fn hit_item(r: Rectangle, border: i32, item_h: i32, count: usize, pt: Point) -> Option<usize> {
    let inner = r.inset(border);
    if !pt.in_rect(inner) || item_h <= 0 {
        return None;
    }
    let idx = ((pt.y - inner.min.y) / item_h) as usize;
    (idx < count).then_some(idx)
}

#[allow(clippy::too_many_arguments)]
fn draw_menu(
    display: &mut Display,
    dst: u32,
    r: Rectangle,
    border: i32,
    item_h: i32,
    pad_x: i32,
    font: &mut Font,
    items: &[&str],
    sel: Option<usize>,
) {
    display.fill_rect(dst, r, COL_MENU_BG);
    display.border(dst, r, border, COL_MENU_BORDER);
    let inner = r.inset(border);
    for (i, &label) in items.iter().enumerate() {
        let y = inner.min.y + (i as i32) * item_h;
        let ir = Rectangle::new(inner.min.x, y, inner.max.x, (y + item_h).min(inner.max.y));
        let fg = if sel == Some(i) {
            display.fill_rect(dst, ir, COL_MENU_SEL);
            COL_WHITE
        } else {
            COL_BLACK
        };
        let tw = font.string_width(label);
        let tx = ir.min.x + ((ir.dx() - tw) / 2).max(pad_x / 2);
        let ty = ir.min.y + ((item_h - font.height) / 2).max(0);
        font.draw_string(display, dst, Point::new(tx, ty), fg, ir, label);
    }
}

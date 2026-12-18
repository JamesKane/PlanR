//! `memlayer`: overlapping window layers on a `MemScreen` with occlusion
//! clipping, z-ordering, backing stores (`RefBackup`/`RefNone`/`RefMesg`),
//! and dirty-rectangle tracking.

use alloc::vec::Vec;

use crate::draw::{memdraw, memellipse, memfill_poly, memline, mempoly};
use crate::geom::{Point, Rectangle};
use crate::image::{Error, MemImage};
use crate::pixel::{Chan, DrawOp};

/// Refresh policy for a layer when uncovered (Plan 9 `Refbackup`/`Refnone`/`Refmesg`).
#[repr(u8)]
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub enum Refresh {
    #[default]
    Backup = 0,
    None = 1,
    Mesg = 2,
}

impl Refresh {
    #[must_use]
    pub const fn from_u8(v: u8) -> Option<Self> {
        Some(match v {
            0 => Refresh::Backup,
            1 => Refresh::None,
            2 => Refresh::Mesg,
            _ => return None,
        })
    }
}

/// Unique identifier for a layer inside a [`MemScreen`].
pub type LayerId = u32;

/// One window layer on a [`MemScreen`].
#[derive(Debug, Clone)]
pub struct MemLayer {
    pub id: LayerId,
    /// Bounding rectangle in screen coordinates.
    pub screenr: Rectangle,
    /// Translation offset from layer coordinates to screen coordinates (`screenr.min - img.r.min`).
    pub delta: Point,
    pub refresh: Refresh,
    /// Layer backing image (holds the complete unobstructed pixels of this window).
    pub image: MemImage,
    /// Pending damage rectangles for `Refresh::Mesg` clients.
    pub damage: Vec<Rectangle>,
}

/// A composited screen owning a backing framebuffer `image`, background `fill`,
/// and a z-ordered stack of [`MemLayer`]s (index 0 = bottommost, last = topmost).
#[derive(Debug, Clone)]
pub struct MemScreen {
    pub image: MemImage,
    pub fill: MemImage,
    pub layers: Vec<MemLayer>,
    /// Accumulated dirty rectangle on `self.image` since last `take_dirty()`.
    dirty: Rectangle,
}

impl MemScreen {
    #[must_use]
    pub fn new(image: MemImage, fill: MemImage) -> Self {
        let dirty = image.r;
        Self {
            image,
            fill,
            layers: Vec::new(),
            dirty,
        }
    }

    /// Marks `r` as needing display flush.
    pub fn mark_dirty(&mut self, r: Rectangle) {
        let clipped = r.clip(self.image.r);
        if !clipped.is_empty() {
            self.dirty = self.dirty.combine(clipped);
        }
    }

    /// Returns and clears the accumulated dirty rectangle.
    pub fn take_dirty(&mut self) -> Rectangle {
        let d = self.dirty;
        self.dirty = Rectangle::ZERO;
        d
    }

    /// Repaints the screen background `fill` over rectangle `r`.
    pub fn clear_background(&mut self, r: Rectangle) {
        let clipped = r.clip(self.image.r);
        if clipped.is_empty() {
            return;
        }
        memdraw(
            &mut self.image,
            clipped,
            &self.fill,
            clipped.min,
            None,
            Point::ZERO,
            DrawOp::S,
        );
        self.mark_dirty(clipped);
    }

    /// Allocates a new topmost layer with rectangle `r` (in layer/screen coords)
    /// filled with `color`.
    pub fn alloc_layer(
        &mut self,
        id: LayerId,
        r: Rectangle,
        chan: Chan,
        refresh: Refresh,
        color: u32,
    ) -> Result<&MemLayer, Error> {
        let r = r.canon();
        let img = MemImage::new(r, chan, false, color)?;
        let layer = MemLayer {
            id,
            screenr: r,
            delta: Point::ZERO,
            refresh,
            image: img,
            damage: Vec::new(),
        };
        self.layers.push(layer);
        self.expose_rect(r);
        Ok(self.layers.last().expect("just pushed"))
    }

    /// Removes layer `id` and repaints the uncovered screen region.
    pub fn free_layer(&mut self, id: LayerId) -> bool {
        let Some(idx) = self.layers.iter().position(|l| l.id == id) else {
            return false;
        };
        let old = self.layers.remove(idx);
        self.expose_rect(old.screenr);
        true
    }

    #[must_use]
    pub fn layer(&self, id: LayerId) -> Option<&MemLayer> {
        self.layers.iter().find(|l| l.id == id)
    }

    pub fn layer_mut(&mut self, id: LayerId) -> Option<&mut MemLayer> {
        self.layers.iter_mut().find(|l| l.id == id)
    }

    /// Raises `ids` to the top of the z-order (preserving their relative order,
    /// `ids[0]` topmost per Plan 9 `t` message).
    pub fn to_front(&mut self, ids: &[LayerId]) {
        let mut dirty = Rectangle::ZERO;
        // Iterate in reverse so ids[0] ends up at the very top (last in Vec).
        for &id in ids.iter().rev() {
            if let Some(pos) = self.layers.iter().position(|l| l.id == id) {
                let layer = self.layers.remove(pos);
                dirty = dirty.combine(layer.screenr);
                self.layers.push(layer);
            }
        }
        if !dirty.is_empty() {
            self.expose_rect(dirty);
        }
    }

    /// Sends `ids` to the bottom of the z-order.
    pub fn to_rear(&mut self, ids: &[LayerId]) {
        let mut dirty = Rectangle::ZERO;
        for &id in ids {
            if let Some(pos) = self.layers.iter().position(|l| l.id == id) {
                let layer = self.layers.remove(pos);
                dirty = dirty.combine(layer.screenr);
                self.layers.insert(0, layer);
            }
        }
        if !dirty.is_empty() {
            self.expose_rect(dirty);
        }
    }

    /// Moves a layer's screen origin (`scr`) and logical image origin (`log`),
    /// matching Plan 9's `o` (`memlorigin`) message.
    pub fn set_origin(&mut self, id: LayerId, log: Point, scr: Point) -> Result<(), Error> {
        let Some(pos) = self.layers.iter().position(|l| l.id == id) else {
            return Err(Error::NotFound);
        };
        let old_screenr = self.layers[pos].screenr;
        let dx = self.layers[pos].image.r.dx();
        let dy = self.layers[pos].image.r.dy();
        let new_r = Rectangle::new(log.x, log.y, log.x + dx, log.y + dy);
        let clip_delta = log - self.layers[pos].image.r.min;
        self.layers[pos].image.r = new_r;
        self.layers[pos].image.clipr = self.layers[pos].image.clipr.add_pt(clip_delta).clip(new_r);
        let new_screenr = Rectangle::new(scr.x, scr.y, scr.x + dx, scr.y + dy);
        self.layers[pos].screenr = new_screenr;
        self.layers[pos].delta = scr - log;

        self.expose_rect(old_screenr);
        self.expose_rect(new_screenr);
        Ok(())
    }

    /// Draws onto layer `id` and composites only the visible (unoccluded)
    /// portions onto `self.image`.
    #[allow(clippy::too_many_arguments)]
    pub fn draw_on_layer(
        &mut self,
        id: LayerId,
        r: Rectangle,
        src: &MemImage,
        sp: Point,
        mask: Option<&MemImage>,
        mp: Point,
        op: DrawOp,
    ) -> Result<(), Error> {
        let pos = self.layers.iter().position(|l| l.id == id).ok_or(Error::NotFound)?;
        memdraw(&mut self.layers[pos].image, r, src, sp, mask, mp, op);
        let screen_r = r.clip(self.layers[pos].image.clipr).add_pt(self.layers[pos].delta);
        self.flush_layer_rect(pos, screen_r);
        Ok(())
    }

    /// Draws a line onto layer `id` and flushes its visible bounding box.
    #[allow(clippy::too_many_arguments)]
    pub fn line_on_layer(
        &mut self,
        id: LayerId,
        p0: Point,
        p1: Point,
        end0: i32,
        end1: i32,
        radius: i32,
        src: &MemImage,
        sp: Point,
        op: DrawOp,
    ) -> Result<(), Error> {
        let pos = self.layers.iter().position(|l| l.id == id).ok_or(Error::NotFound)?;
        memline(&mut self.layers[pos].image, p0, p1, end0, end1, radius, src, sp, op);
        let pad = radius.max(0) + 1;
        let bbox = Rectangle::new(
            p0.x.min(p1.x) - pad,
            p0.y.min(p1.y) - pad,
            p0.x.max(p1.x) + pad + 1,
            p0.y.max(p1.y) + pad + 1,
        )
        .clip(self.layers[pos].image.clipr)
        .add_pt(self.layers[pos].delta);
        self.flush_layer_rect(pos, bbox);
        Ok(())
    }

    /// Draws an ellipse onto layer `id` and flushes its visible bounding box.
    #[allow(clippy::too_many_arguments)]
    pub fn ellipse_on_layer(
        &mut self,
        id: LayerId,
        c: Point,
        a: i32,
        b: i32,
        thick: i32,
        src: &MemImage,
        sp: Point,
        op: DrawOp,
    ) -> Result<(), Error> {
        let pos = self.layers.iter().position(|l| l.id == id).ok_or(Error::NotFound)?;
        memellipse(&mut self.layers[pos].image, c, a, b, thick, src, sp, op);
        let pad = thick.max(0) + 1;
        let bbox = Rectangle::new(
            c.x - a.abs() - pad,
            c.y - b.abs() - pad,
            c.x + a.abs() + pad + 1,
            c.y + b.abs() + pad + 1,
        )
        .clip(self.layers[pos].image.clipr)
        .add_pt(self.layers[pos].delta);
        self.flush_layer_rect(pos, bbox);
        Ok(())
    }

    /// Draws a polyline onto layer `id` and flushes its visible bounding box.
    #[allow(clippy::too_many_arguments)]
    pub fn poly_on_layer(
        &mut self,
        id: LayerId,
        pts: &[Point],
        end0: i32,
        end1: i32,
        radius: i32,
        src: &MemImage,
        sp: Point,
        op: DrawOp,
    ) -> Result<(), Error> {
        let pos = self.layers.iter().position(|l| l.id == id).ok_or(Error::NotFound)?;
        mempoly(&mut self.layers[pos].image, pts, end0, end1, radius, src, sp, op);
        let bbox = pts_bbox(pts, radius.max(0) + 1)
            .clip(self.layers[pos].image.clipr)
            .add_pt(self.layers[pos].delta);
        self.flush_layer_rect(pos, bbox);
        Ok(())
    }

    /// Draws a filled polygon onto layer `id` and flushes its visible bounding box.
    pub fn fill_poly_on_layer(
        &mut self,
        id: LayerId,
        pts: &[Point],
        wind: i32,
        src: &MemImage,
        sp: Point,
        op: DrawOp,
    ) -> Result<(), Error> {
        let pos = self.layers.iter().position(|l| l.id == id).ok_or(Error::NotFound)?;
        memfill_poly(&mut self.layers[pos].image, pts, wind, src, sp, op);
        let bbox = pts_bbox(pts, 1)
            .clip(self.layers[pos].image.clipr)
            .add_pt(self.layers[pos].delta);
        self.flush_layer_rect(pos, bbox);
        Ok(())
    }

    /// Loads pixel bytes into layer `id` and flushes the affected visible region.
    pub fn load_layer(&mut self, id: LayerId, r: Rectangle, data: &[u8], compressed: bool) -> Result<usize, Error> {
        let pos = self.layers.iter().position(|l| l.id == id).ok_or(Error::NotFound)?;
        let n = if compressed {
            self.layers[pos].image.load_compressed(r, data)?
        } else {
            self.layers[pos].image.load(r, data)?
        };
        let screen_r = r.add_pt(self.layers[pos].delta);
        self.flush_layer_rect(pos, screen_r);
        Ok(n)
    }

    /// Re-composites screen rectangle `r` from back to front (background +
    /// every intersecting layer in z-order).
    pub fn expose_rect(&mut self, r: Rectangle) {
        let clipped = r.clip(self.image.r);
        if clipped.is_empty() {
            return;
        }
        memdraw(
            &mut self.image,
            clipped,
            &self.fill,
            clipped.min,
            None,
            Point::ZERO,
            DrawOp::S,
        );
        for layer in &mut self.layers {
            let hit = clipped.clip(layer.screenr);
            if hit.is_empty() {
                continue;
            }
            if layer.refresh == Refresh::Mesg {
                layer.damage.push(hit.sub_pt(layer.delta));
            }
            let sp = hit.min - layer.delta;
            memdraw(
                &mut self.image,
                hit,
                &layer.image,
                sp,
                None,
                Point::ZERO,
                DrawOp::SoverD,
            );
        }
        self.mark_dirty(clipped);
    }

    /// Copies the unoccluded parts of `screen_r` from `self.layers[pos]` onto
    /// `self.image` using recursive occlusion rectangle subtraction against
    /// every layer above `pos`.
    pub fn flush_layer_rect(&mut self, pos: usize, screen_r: Rectangle) {
        let Some(layer) = self.layers.get(pos) else {
            return;
        };
        let initial = screen_r.clip(layer.screenr).clip(self.image.r);
        if initial.is_empty() {
            return;
        }
        let mut visible = alloc::vec![initial];
        for above in &self.layers[pos + 1..] {
            let mut next = Vec::with_capacity(visible.len());
            for piece in visible {
                subtract_rect(piece, above.screenr, &mut next);
            }
            visible = next;
            if visible.is_empty() {
                return;
            }
        }
        let delta = self.layers[pos].delta;
        for piece in visible {
            let sp = piece.min - delta;
            memdraw(
                &mut self.image,
                piece,
                &self.layers[pos].image,
                sp,
                None,
                Point::ZERO,
                DrawOp::SoverD,
            );
            self.mark_dirty(piece);
        }
    }
}

/// Subtracts `occ` from `r`, pushing up to 4 non-overlapping remaining rectangles
/// into `out`.
pub fn subtract_rect(r: Rectangle, occ: Rectangle, out: &mut Vec<Rectangle>) {
    let hit = r.clip(occ);
    if hit.is_empty() {
        out.push(r);
        return;
    }
    // Top strip.
    if r.min.y < hit.min.y {
        out.push(Rectangle::new(r.min.x, r.min.y, r.max.x, hit.min.y));
    }
    // Bottom strip.
    if hit.max.y < r.max.y {
        out.push(Rectangle::new(r.min.x, hit.max.y, r.max.x, r.max.y));
    }
    // Left middle strip.
    if r.min.x < hit.min.x {
        out.push(Rectangle::new(r.min.x, hit.min.y, hit.min.x, hit.max.y));
    }
    // Right middle strip.
    if hit.max.x < r.max.x {
        out.push(Rectangle::new(hit.max.x, hit.min.y, r.max.x, hit.max.y));
    }
}

fn pts_bbox(pts: &[Point], pad: i32) -> Rectangle {
    if pts.is_empty() {
        return Rectangle::ZERO;
    }
    let (mut x0, mut y0, mut x1, mut y1) = (i32::MAX, i32::MAX, i32::MIN, i32::MIN);
    for &p in pts {
        x0 = x0.min(p.x);
        y0 = y0.min(p.y);
        x1 = x1.max(p.x);
        y1 = y1.max(p.y);
    }
    Rectangle::new(x0 - pad, y0 - pad, x1 + pad + 1, y1 + pad + 1)
}

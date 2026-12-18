//! Complete Plan 9 / ADR 0013 `#i` (`devdraw`) state machine shared by the
//! Plan R kernel (`devdraw.rs`) and host `tools/rterm` (`devgui.rs`).

use alloc::collections::{BTreeMap, VecDeque};
use alloc::string::String;
use alloc::vec;
use alloc::vec::Vec;

use crate::draw::{memdraw, memdraw_self, memellipse, memfill_poly, memline, mempoly};
use crate::geom::{Point, Rectangle};
use crate::image::{Error, MemImage};
use crate::layer::{MemLayer, subtract_rect};
use crate::pixel::{Chan, DrawOp};
use crate::wire::{CtlInfo, DpiInfo, DrawMsg, decode_batch};

/// One cached glyph cell inside a `#i` font cache image (`i` + `l` commands).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct CachedGlyph {
    r: Rectangle,
    left: i8,
    width: u8,
}

#[derive(Debug, Clone)]
struct FontCache {
    ascent: u8,
    glyphs: Vec<Option<CachedGlyph>>,
}

/// Global handle to a layer or image that can be shared across clients via `N`/`n`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SharedRef {
    Screen0,
    Layer { screen_id: u32, layer_id: u32 },
    ClientImage { owner: u32, id: u32 },
}

#[derive(Debug, Clone)]
enum ClientImage {
    Owned(MemImage),
    Layer { screen_id: u32, layer_id: u32 },
    Alias(SharedRef),
}

#[derive(Debug, Clone)]
struct DrawScreen {
    owner: u32,
    public: bool,
    fill: MemImage,
    layers: Vec<MemLayer>,
}

#[derive(Debug, Clone)]
struct DrawClient {
    cur_img: u32,
    op: DrawOp,
    images: BTreeMap<u32, ClientImage>,
    fonts: BTreeMap<u32, FontCache>,
    reply: Vec<u8>,
    refresh: VecDeque<(u32, Rectangle)>,
}

impl DrawClient {
    fn new() -> Self {
        Self {
            cur_img: 0,
            op: DrawOp::SoverD,
            images: BTreeMap::new(),
            fonts: BTreeMap::new(),
            reply: Vec::new(),
            refresh: VecDeque::new(),
        }
    }
}

/// Multi-client `#i` draw server owning screen `0`, client images, layered
/// screens, font caches, and public named images (`rio` window multiplexing).
#[derive(Debug)]
pub struct DrawServer {
    pub screen: MemImage,
    pub dpi: DpiInfo,
    dirty: Rectangle,
    next_client: u32,
    next_layer: u32,
    clients: BTreeMap<u32, DrawClient>,
    screens: BTreeMap<u32, DrawScreen>,
    public_names: BTreeMap<String, (u32, SharedRef)>,
}

impl DrawServer {
    /// Creates a new draw server backed by a `width × height` `XRGB32` screen.
    #[must_use]
    pub fn new(width: i32, height: i32, dpi: DpiInfo) -> Self {
        let r = Rectangle::new(0, 0, width.max(1), height.max(1));
        let screen = MemImage::new(r, Chan::XRGB32, false, 0xcccc_ccff).expect("screen alloc");
        Self {
            screen,
            dpi,
            dirty: r,
            next_client: 1,
            next_layer: 1,
            clients: BTreeMap::new(),
            screens: BTreeMap::new(),
            public_names: BTreeMap::new(),
        }
    }

    /// Resizes screen `0` (e.g. host X11 `ConfigureNotify`).
    pub fn resize(&mut self, width: i32, height: i32) {
        let r = Rectangle::new(0, 0, width.max(1), height.max(1));
        if self.screen.r == r {
            return;
        }
        if let Ok(img) = MemImage::new(r, Chan::XRGB32, false, 0xcccc_ccff) {
            self.screen = img;
            self.dirty = r;
        }
    }

    /// Lists active client IDs (for `/dev/draw/` directory listing).
    #[must_use]
    pub fn client_ids(&self) -> Vec<u32> {
        self.clients.keys().copied().collect()
    }

    #[must_use]
    pub fn has_client(&self, id: u32) -> bool {
        self.clients.contains_key(&id)
    }

    /// Allocates a new client slot (`/dev/draw/new`) and returns `(client_id, CtlInfo)`.
    pub fn new_client(&mut self) -> (u32, CtlInfo) {
        let id = self.next_client;
        self.next_client = self.next_client.wrapping_add(1).max(1);
        self.clients.insert(id, DrawClient::new());
        let info = self.ctl_info(id).expect("new client exists");
        (id, info)
    }

    /// Tears down client `client_id`, freeing its images, layers, screens, and
    /// public names, returning any uncovered dirty rectangle to flush.
    pub fn close_client(&mut self, client_id: u32) -> Option<Rectangle> {
        let client = self.clients.remove(&client_id)?;
        // Remove public names registered by this client.
        self.public_names.retain(|_, (owner, _)| *owner != client_id);

        // Free layers created by this client.
        let mut exposed = Rectangle::ZERO;
        for img in client.images.values() {
            if let ClientImage::Layer { screen_id, layer_id } = *img {
                let r = self.remove_layer(screen_id, layer_id);
                exposed = exposed.combine(r);
            }
        }
        // Free non-public screens owned by this client (or public screens with no remaining layers).
        let dead_screens: Vec<u32> = self
            .screens
            .iter()
            .filter(|(_, s)| s.owner == client_id && (!s.public || s.layers.is_empty()))
            .map(|(&sid, _)| sid)
            .collect();
        for sid in dead_screens {
            self.screens.remove(&sid);
        }
        if !exposed.is_empty() {
            self.expose_all_screens(exposed);
            return self.take_dirty();
        }
        None
    }

    /// Sets the current image ID for `/dev/draw/<client_id>/ctl` reads.
    pub fn set_current_image(&mut self, client_id: u32, img_id: u32) -> Result<(), Error> {
        if self.resolve_image(client_id, img_id).is_none() {
            return Err(Error::NotFound);
        }
        let c = self.clients.get_mut(&client_id).ok_or(Error::NotFound)?;
        c.cur_img = img_id;
        Ok(())
    }

    /// Returns the 12-field [`CtlInfo`] for `client_id`'s current image.
    #[must_use]
    pub fn ctl_info(&self, client_id: u32) -> Option<CtlInfo> {
        let c = self.clients.get(&client_id)?;
        let img = self.resolve_image(client_id, c.cur_img)?;
        Some(CtlInfo {
            client_id,
            image_id: c.cur_img,
            chan: img.chan,
            repl: img.repl,
            r: img.r,
            clipr: img.clipr,
        })
    }

    /// Reads and drains any queued reply bytes (from `r` pixel readback).
    pub fn take_reply(&mut self, client_id: u32) -> Vec<u8> {
        self.clients
            .get_mut(&client_id)
            .map(|c| core::mem::take(&mut c.reply))
            .unwrap_or_default()
    }

    /// Pops one pending `RefMesg` refresh rectangle for `client_id`, if any.
    pub fn pop_refresh(&mut self, client_id: u32) -> Option<(u32, Rectangle)> {
        self.clients.get_mut(&client_id)?.refresh.pop_front()
    }

    /// Takes and clears the accumulated dirty rectangle on screen `0`.
    pub fn take_dirty(&mut self) -> Option<Rectangle> {
        let d = self.dirty.clip(self.screen.r);
        self.dirty = Rectangle::ZERO;
        (!d.is_empty()).then_some(d)
    }

    fn mark_dirty(&mut self, r: Rectangle) {
        let c = r.clip(self.screen.r);
        if !c.is_empty() {
            self.dirty = self.dirty.combine(c);
        }
    }

    /// Executes a batch of binary `#i` draw messages written to
    /// `/dev/draw/<client_id>/data`. Returns `Some(dirty_rect)` if a `v`
    /// flush command requested hardware presentation.
    pub fn exec_data(&mut self, client_id: u32, buf: &[u8]) -> Result<Option<Rectangle>, Error> {
        if !self.clients.contains_key(&client_id) {
            return Err(Error::NotFound);
        }
        let msgs = decode_batch(buf, |id| self.resolve_image(client_id, id).map(|i| i.chan))?;
        let mut flush_requested = false;
        for msg in msgs {
            if self.exec_one(client_id, msg)? {
                flush_requested = true;
            }
        }
        if flush_requested {
            Ok(self.take_dirty())
        } else {
            Ok(None)
        }
    }

    fn exec_one(&mut self, client_id: u32, msg: DrawMsg) -> Result<bool, Error> {
        match msg {
            DrawMsg::AllocScreen {
                id,
                image_id,
                fill_id,
                public,
            } => {
                if self.screens.contains_key(&id) || id == 0 {
                    return Err(Error::BadWireMessage);
                }
                let _ = self.resolve_image(client_id, image_id).ok_or(Error::NotFound)?;
                let fill = self.resolve_image(client_id, fill_id).ok_or(Error::NotFound)?.clone();
                self.screens.insert(
                    id,
                    DrawScreen {
                        owner: client_id,
                        public,
                        fill,
                        layers: Vec::new(),
                    },
                );
                // Repaint screen background immediately.
                let sr = self.screen.r;
                self.expose_screen(id, sr);
                Ok(false)
            }
            DrawMsg::AttachScreen { id, chan: _ } => {
                let scr = self.screens.get(&id).ok_or(Error::NotFound)?;
                if !scr.public && scr.owner != client_id {
                    return Err(Error::NotFound);
                }
                Ok(false)
            }
            DrawMsg::FreeScreen { id } => {
                self.screens.remove(&id);
                Ok(false)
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
                if id == 0 {
                    return Err(Error::BadWireMessage);
                }
                if screen_id != 0 {
                    let layer_id = self.next_layer;
                    self.next_layer = self.next_layer.wrapping_add(1).max(1);
                    let r = r.canon();
                    let mut img = MemImage::new(r, chan, false, color)?;
                    img.set_clip(false, clipr);
                    let scr = self.screens.get_mut(&screen_id).ok_or(Error::NotFound)?;
                    scr.layers.push(MemLayer {
                        id: layer_id,
                        screenr: r,
                        delta: Point::ZERO,
                        refresh,
                        image: img,
                        damage: Vec::new(),
                    });
                    self.clients
                        .get_mut(&client_id)
                        .ok_or(Error::NotFound)?
                        .images
                        .insert(id, ClientImage::Layer { screen_id, layer_id });
                    self.expose_screen(screen_id, r);
                } else {
                    let mut img = MemImage::new(r, chan, repl, color)?;
                    img.set_clip(repl, clipr);
                    self.clients
                        .get_mut(&client_id)
                        .ok_or(Error::NotFound)?
                        .images
                        .insert(id, ClientImage::Owned(img));
                }
                Ok(false)
            }
            DrawMsg::FreeImage { id } => {
                let removed = self
                    .clients
                    .get_mut(&client_id)
                    .ok_or(Error::NotFound)?
                    .images
                    .remove(&id);
                if let Some(c) = self.clients.get_mut(&client_id) {
                    c.fonts.remove(&id);
                }
                if let Some(ClientImage::Layer { screen_id, layer_id }) = removed {
                    let old_r = self.remove_layer(screen_id, layer_id);
                    self.expose_screen(screen_id, old_r);
                }
                Ok(false)
            }
            DrawMsg::SetClip { id, repl, clipr } => {
                let target = self.resolve_ref(client_id, id).ok_or(Error::NotFound)?;
                if let Some(img) = self.get_ref_mut(target) {
                    img.set_clip(repl, clipr);
                }
                Ok(false)
            }
            DrawMsg::SetOp { op } => {
                self.clients.get_mut(&client_id).ok_or(Error::NotFound)?.op = op;
                Ok(false)
            }
            DrawMsg::Draw {
                dst_id,
                src_id,
                mask_id,
                dstr,
                srcp,
                maskp,
            } => {
                let op = self.take_op(client_id);
                let dst_ref = self.resolve_ref(client_id, dst_id).ok_or(Error::NotFound)?;
                let src_ref = self.resolve_ref(client_id, src_id).ok_or(Error::NotFound)?;
                let mask_img = if mask_id == 0 {
                    None
                } else {
                    Some(self.resolve_image(client_id, mask_id).ok_or(Error::NotFound)?.clone())
                };
                if dst_ref == src_ref && mask_img.is_none() {
                    if let Some(dst) = self.get_ref_mut(dst_ref) {
                        memdraw_self(dst, dstr, srcp, op);
                    }
                } else {
                    let src_img = self.resolve_image(client_id, src_id).ok_or(Error::NotFound)?.clone();
                    if let Some(dst) = self.get_ref_mut(dst_ref) {
                        memdraw(dst, dstr, &src_img, srcp, mask_img.as_ref(), maskp, op);
                    }
                }
                self.flush_target(dst_ref, dstr);
                Ok(false)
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
                let op = self.take_op(client_id);
                let dst_ref = self.resolve_ref(client_id, dst_id).ok_or(Error::NotFound)?;
                let src_img = self.resolve_image(client_id, src_id).ok_or(Error::NotFound)?.clone();
                if let Some(dst) = self.get_ref_mut(dst_ref) {
                    memline(dst, p0, p1, end0, end1, radius, &src_img, sp, op);
                }
                let pad = radius.max(0) + 1;
                let bbox = Rectangle::new(
                    p0.x.min(p1.x) - pad,
                    p0.y.min(p1.y) - pad,
                    p0.x.max(p1.x) + pad + 1,
                    p0.y.max(p1.y) + pad + 1,
                );
                self.flush_target(dst_ref, bbox);
                Ok(false)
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
                ..
            } => {
                let op = self.take_op(client_id);
                let dst_ref = self.resolve_ref(client_id, dst_id).ok_or(Error::NotFound)?;
                let src_img = self.resolve_image(client_id, src_id).ok_or(Error::NotFound)?.clone();
                let eff_thick = if filled { -1 } else { thick.max(0) };
                if let Some(dst) = self.get_ref_mut(dst_ref) {
                    memellipse(dst, center, a, b, eff_thick, &src_img, sp, op);
                }
                let pad = thick.max(0) + 1;
                let bbox = Rectangle::new(
                    center.x - a.abs() - pad,
                    center.y - b.abs() - pad,
                    center.x + a.abs() + pad + 1,
                    center.y + b.abs() + pad + 1,
                );
                self.flush_target(dst_ref, bbox);
                Ok(false)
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
                let op = self.take_op(client_id);
                let dst_ref = self.resolve_ref(client_id, dst_id).ok_or(Error::NotFound)?;
                let src_img = self.resolve_image(client_id, src_id).ok_or(Error::NotFound)?.clone();
                if let Some(dst) = self.get_ref_mut(dst_ref) {
                    mempoly(dst, &pts, end0, end1, radius, &src_img, sp, op);
                }
                let bbox = pts_bbox(&pts, radius.max(0) + 1);
                self.flush_target(dst_ref, bbox);
                Ok(false)
            }
            DrawMsg::FillPoly {
                dst_id,
                wind,
                src_id,
                sp,
                pts,
            } => {
                let op = self.take_op(client_id);
                let dst_ref = self.resolve_ref(client_id, dst_id).ok_or(Error::NotFound)?;
                let src_img = self.resolve_image(client_id, src_id).ok_or(Error::NotFound)?.clone();
                if let Some(dst) = self.get_ref_mut(dst_ref) {
                    // Plan 9 wind==1 means odd/even-odd; ~0 (-1) means non-zero.
                    let w = i32::from(wind != 1);
                    memfill_poly(dst, &pts, w, &src_img, sp, op);
                }
                let bbox = pts_bbox(&pts, 1);
                self.flush_target(dst_ref, bbox);
                Ok(false)
            }
            DrawMsg::LoadPixels {
                id,
                r,
                compressed,
                data,
            } => {
                let dst_ref = self.resolve_ref(client_id, id).ok_or(Error::NotFound)?;
                if let Some(dst) = self.get_ref_mut(dst_ref) {
                    if compressed {
                        dst.load_compressed(r, &data)?;
                    } else {
                        dst.load(r, &data)?;
                    }
                }
                self.flush_target(dst_ref, r);
                Ok(false)
            }
            DrawMsg::ReadPixels { id, r } => {
                let img = self.resolve_image(client_id, id).ok_or(Error::NotFound)?;
                let r = r.canon();
                let w = usize::try_from(r.dx()).map_err(|_| Error::InvalidRect)?;
                let h = usize::try_from(r.dy()).map_err(|_| Error::InvalidRect)?;
                let need = img.chan.bytes_per_line(w).checked_mul(h).ok_or(Error::TooLarge)?;
                let mut out = vec![0u8; need];
                img.unload(r, &mut out)?;
                self.clients.get_mut(&client_id).ok_or(Error::NotFound)?.reply = out;
                Ok(false)
            }
            DrawMsg::InitFont { id, n, ascent } => {
                let _ = self.resolve_image(client_id, id).ok_or(Error::NotFound)?;
                let count = (n as usize).min(4096);
                self.clients.get_mut(&client_id).ok_or(Error::NotFound)?.fonts.insert(
                    id,
                    FontCache {
                        ascent,
                        glyphs: vec![None; count],
                    },
                );
                Ok(false)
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
                let src_img = self.resolve_image(client_id, src_id).ok_or(Error::NotFound)?.clone();
                let cache_ref = self.resolve_ref(client_id, cache_id).ok_or(Error::NotFound)?;
                if let Some(cache_img) = self.get_ref_mut(cache_ref) {
                    memdraw(cache_img, r, &src_img, sp, None, Point::ZERO, DrawOp::S);
                }
                let c = self.clients.get_mut(&client_id).ok_or(Error::NotFound)?;
                let fc = c.fonts.get_mut(&cache_id).ok_or(Error::NotFound)?;
                let idx = usize::from(index);
                if idx >= fc.glyphs.len() {
                    return Err(Error::BadWireMessage);
                }
                fc.glyphs[idx] = Some(CachedGlyph { r, left, width });
                Ok(false)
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
                let op = self.take_op(client_id);
                let dst_ref = self.resolve_ref(client_id, dst_id).ok_or(Error::NotFound)?;
                let src_img = self.resolve_image(client_id, src_id).ok_or(Error::NotFound)?.clone();
                let font_img = self.resolve_image(client_id, font_id).ok_or(Error::NotFound)?.clone();
                let fc = self
                    .clients
                    .get(&client_id)
                    .and_then(|c| c.fonts.get(&font_id))
                    .cloned()
                    .ok_or(Error::NotFound)?;
                let bg_img = match bg {
                    Some((bid, bp)) => Some((self.resolve_image(client_id, bid).ok_or(Error::NotFound)?.clone(), bp)),
                    None => None,
                };
                let font_h = font_img.r.dy();
                let mut pen = dp;
                let mut dirty_box = Rectangle::ZERO;

                if let Some(dst) = self.get_ref_mut(dst_ref) {
                    let old_clip = dst.clipr;
                    dst.clipr = old_clip.clip(clipr);
                    for idx in indices {
                        let Some(Some(g)) = fc.glyphs.get(usize::from(idx)) else {
                            continue;
                        };
                        if let Some((ref bimg, bp)) = bg_img {
                            let bgr = Rectangle::new(
                                pen.x,
                                pen.y - i32::from(fc.ascent),
                                pen.x + i32::from(g.width),
                                pen.y - i32::from(fc.ascent) + font_h,
                            );
                            memdraw(dst, bgr, bimg, bp + (bgr.min - dp), None, Point::ZERO, op);
                            dirty_box = dirty_box.combine(bgr);
                        }
                        if !g.r.is_empty() {
                            let dr = Rectangle::new(
                                pen.x + i32::from(g.left),
                                pen.y - i32::from(fc.ascent) + g.r.min.y,
                                pen.x + i32::from(g.left) + g.r.dx(),
                                pen.y - i32::from(fc.ascent) + g.r.max.y,
                            );
                            let src_p = sp + (dr.min - dp);
                            memdraw(dst, dr, &src_img, src_p, Some(&font_img), g.r.min, op);
                            dirty_box = dirty_box.combine(dr);
                        }
                        pen.x += i32::from(g.width);
                    }
                    dst.clipr = old_clip;
                }
                if !dirty_box.is_empty() {
                    self.flush_target(dst_ref, dirty_box.clip(clipr));
                }
                Ok(false)
            }
            DrawMsg::NameImage { id, attach, name } => {
                if attach {
                    let target = self.resolve_ref(client_id, id).ok_or(Error::NotFound)?;
                    self.public_names.insert(name, (client_id, target));
                } else {
                    self.public_names.remove(&name);
                }
                Ok(false)
            }
            DrawMsg::AttachNamed { id, name } => {
                let &(_, target) = self.public_names.get(&name).ok_or(Error::NotFound)?;
                let c = self.clients.get_mut(&client_id).ok_or(Error::NotFound)?;
                c.images.insert(id, ClientImage::Alias(target));
                c.cur_img = id;
                Ok(false)
            }
            DrawMsg::Origin { id, log, scr } => {
                let Some(SharedRef::Layer { screen_id, layer_id }) = self.resolve_ref(client_id, id) else {
                    return Err(Error::NotFound);
                };
                let (old_r, new_r) = {
                    let screen = self.screens.get_mut(&screen_id).ok_or(Error::NotFound)?;
                    let layer = screen
                        .layers
                        .iter_mut()
                        .find(|l| l.id == layer_id)
                        .ok_or(Error::NotFound)?;
                    let old_r = layer.screenr;
                    let dx = layer.image.r.dx();
                    let dy = layer.image.r.dy();
                    let new_img_r = Rectangle::new(log.x, log.y, log.x + dx, log.y + dy);
                    let clip_delta = log - layer.image.r.min;
                    layer.image.r = new_img_r;
                    layer.image.clipr = layer.image.clipr.add_pt(clip_delta).clip(new_img_r);
                    let new_screenr = Rectangle::new(scr.x, scr.y, scr.x + dx, scr.y + dy);
                    layer.screenr = new_screenr;
                    layer.delta = scr - log;
                    (old_r, new_screenr)
                };
                self.expose_screen(screen_id, old_r);
                self.expose_screen(screen_id, new_r);
                Ok(false)
            }
            DrawMsg::OrderLayers { top, ids } => {
                let mut touched: BTreeMap<u32, Rectangle> = BTreeMap::new();
                let resolved: Vec<(u32, u32)> = ids
                    .iter()
                    .filter_map(|&id| match self.resolve_ref(client_id, id) {
                        Some(SharedRef::Layer { screen_id, layer_id }) => Some((screen_id, layer_id)),
                        _ => None,
                    })
                    .collect();
                if top {
                    for &(sid, lid) in resolved.iter().rev() {
                        if let Some(scr) = self.screens.get_mut(&sid)
                            && let Some(pos) = scr.layers.iter().position(|l| l.id == lid)
                        {
                            let layer = scr.layers.remove(pos);
                            let entry = touched.entry(sid).or_insert(Rectangle::ZERO);
                            *entry = entry.combine(layer.screenr);
                            scr.layers.push(layer);
                        }
                    }
                } else {
                    for &(sid, lid) in &resolved {
                        if let Some(scr) = self.screens.get_mut(&sid)
                            && let Some(pos) = scr.layers.iter().position(|l| l.id == lid)
                        {
                            let layer = scr.layers.remove(pos);
                            let entry = touched.entry(sid).or_insert(Rectangle::ZERO);
                            *entry = entry.combine(layer.screenr);
                            scr.layers.insert(0, layer);
                        }
                    }
                }
                for (sid, r) in touched {
                    self.expose_screen(sid, r);
                }
                Ok(false)
            }
            DrawMsg::Debug { .. } => Ok(false),
            DrawMsg::Flush => Ok(true),
        }
    }

    fn take_op(&mut self, client_id: u32) -> DrawOp {
        if let Some(c) = self.clients.get_mut(&client_id) {
            let op = c.op;
            c.op = DrawOp::SoverD;
            op
        } else {
            DrawOp::SoverD
        }
    }

    fn resolve_ref(&self, client_id: u32, img_id: u32) -> Option<SharedRef> {
        if img_id == 0 {
            return Some(SharedRef::Screen0);
        }
        let c = self.clients.get(&client_id)?;
        match c.images.get(&img_id)? {
            ClientImage::Owned(_) => Some(SharedRef::ClientImage {
                owner: client_id,
                id: img_id,
            }),
            ClientImage::Layer { screen_id, layer_id } => Some(SharedRef::Layer {
                screen_id: *screen_id,
                layer_id: *layer_id,
            }),
            ClientImage::Alias(target) => Some(*target),
        }
    }

    fn resolve_image(&self, client_id: u32, img_id: u32) -> Option<&MemImage> {
        let target = self.resolve_ref(client_id, img_id)?;
        match target {
            SharedRef::Screen0 => Some(&self.screen),
            SharedRef::Layer { screen_id, layer_id } => self
                .screens
                .get(&screen_id)?
                .layers
                .iter()
                .find(|l| l.id == layer_id)
                .map(|l| &l.image),
            SharedRef::ClientImage { owner, id } => match self.clients.get(&owner)?.images.get(&id)? {
                ClientImage::Owned(img) => Some(img),
                _ => None,
            },
        }
    }

    fn get_ref_mut(&mut self, target: SharedRef) -> Option<&mut MemImage> {
        match target {
            SharedRef::Screen0 => Some(&mut self.screen),
            SharedRef::Layer { screen_id, layer_id } => self
                .screens
                .get_mut(&screen_id)?
                .layers
                .iter_mut()
                .find(|l| l.id == layer_id)
                .map(|l| &mut l.image),
            SharedRef::ClientImage { owner, id } => match self.clients.get_mut(&owner)?.images.get_mut(&id)? {
                ClientImage::Owned(img) => Some(img),
                _ => None,
            },
        }
    }

    fn flush_target(&mut self, target: SharedRef, r: Rectangle) {
        match target {
            SharedRef::Screen0 => self.mark_dirty(r),
            SharedRef::Layer { screen_id, layer_id } => {
                self.flush_layer(screen_id, layer_id, r);
            }
            SharedRef::ClientImage { .. } => {}
        }
    }

    fn flush_layer(&mut self, screen_id: u32, layer_id: u32, local_r: Rectangle) {
        let Some(scr) = self.screens.get(&screen_id) else {
            return;
        };
        let Some(pos) = scr.layers.iter().position(|l| l.id == layer_id) else {
            return;
        };
        let layer = &scr.layers[pos];
        let screen_r = local_r
            .clip(layer.image.clipr)
            .add_pt(layer.delta)
            .clip(layer.screenr)
            .clip(self.screen.r);
        if screen_r.is_empty() {
            return;
        }
        let mut visible = vec![screen_r];
        for above in &scr.layers[pos + 1..] {
            let mut next = Vec::with_capacity(visible.len());
            for piece in visible {
                subtract_rect(piece, above.screenr, &mut next);
            }
            visible = next;
            if visible.is_empty() {
                return;
            }
        }
        let delta = layer.delta;
        let mut dirty = Rectangle::ZERO;
        for piece in visible {
            let sp = piece.min - delta;
            memdraw(
                &mut self.screen,
                piece,
                &scr.layers[pos].image,
                sp,
                None,
                Point::ZERO,
                DrawOp::SoverD,
            );
            dirty = dirty.combine(piece);
        }
        self.mark_dirty(dirty);
    }

    fn remove_layer(&mut self, screen_id: u32, layer_id: u32) -> Rectangle {
        if let Some(scr) = self.screens.get_mut(&screen_id)
            && let Some(pos) = scr.layers.iter().position(|l| l.id == layer_id)
        {
            return scr.layers.remove(pos).screenr;
        }
        Rectangle::ZERO
    }

    fn expose_screen(&mut self, screen_id: u32, r: Rectangle) {
        let clipped = r.clip(self.screen.r);
        if clipped.is_empty() {
            return;
        }
        let Some(scr) = self.screens.get(&screen_id) else {
            return;
        };
        memdraw(
            &mut self.screen,
            clipped,
            &scr.fill,
            clipped.min,
            None,
            Point::ZERO,
            DrawOp::S,
        );
        for layer in &scr.layers {
            let hit = clipped.clip(layer.screenr);
            if hit.is_empty() {
                continue;
            }
            let sp = hit.min - layer.delta;
            memdraw(
                &mut self.screen,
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

    fn expose_all_screens(&mut self, r: Rectangle) {
        let ids: Vec<u32> = self.screens.keys().copied().collect();
        for sid in ids {
            self.expose_screen(sid, r);
        }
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

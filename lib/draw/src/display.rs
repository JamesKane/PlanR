//! Client-side `#i` `Display` connection, batched command writer, color cache,
//! and classic Plan 9 palette constants.

use alloc::collections::BTreeMap;
use alloc::format;
use alloc::string::String;
use alloc::vec::Vec;

use memdraw::{Chan, CtlInfo, DpiInfo, DrawMsg, DrawOp, END_SQUARE, Point, Rectangle, Refresh, encode_msg};
use r::{Access, Fd, OpenFlags, OpenMode};

// Classic Plan 9 / rio / acme / sam color palette (`0xRRGGBBAA`).
pub const COL_WHITE: u32 = 0xffff_ffff;
pub const COL_BLACK: u32 = 0x0000_00ff;
pub const COL_GREY_BG: u32 = 0x7777_77ff;
pub const COL_RIO_ACTIVE: u32 = 0x55aa_aaff;
pub const COL_RIO_INACTIVE: u32 = 0x9eee_eeff;
pub const COL_RIO_SEL: u32 = 0xcccc_ccff;
pub const COL_ACME_BODY: u32 = 0xffff_eaff;
pub const COL_ACME_TAG: u32 = 0xeaff_ffff;
pub const COL_ACME_BORDER: u32 = 0x9999_4cff;
pub const COL_ACME_TAG_BORDER: u32 = 0x8888_ccff;
pub const COL_ACME_SEL: u32 = 0xeeee_9eff;
pub const COL_ACME_TAG_SEL: u32 = 0x9eee_eeff;
pub const COL_ACME_DIRTY: u32 = 0x0000_99ff;
pub const COL_SCROLL_BG: u32 = 0x9999_4cff;
pub const COL_SCROLL_FG: u32 = 0xffff_eaff;
pub const COL_SAM_CMD: u32 = 0xffff_eaff;
pub const COL_SAM_BODY: u32 = 0xeaff_ffff;
pub const COL_MENU_BG: u32 = 0xeaff_eaff;
pub const COL_MENU_SEL: u32 = 0x4488_44ff;
pub const COL_MENU_BORDER: u32 = 0x55aa_aaff;
pub const COL_STAT_BLUE: u32 = 0x3366_ccff;
pub const COL_STAT_GREEN: u32 = 0x3399_66ff;
pub const COL_STAT_ORANGE: u32 = 0xcc66_33ff;

const FLUSH_THRESHOLD: usize = 48 * 1024;

/// Client connection to `/dev/draw` (kernel `#i` or remote `/mnt/term/dev/draw`).
#[derive(Debug)]
pub struct Display {
    ctl_fd: Fd,
    data_fd: Fd,
    pub client_id: u32,
    /// Active target image ID (`0` for top-level screen, or attached `rio` window ID).
    pub window_id: u32,
    /// Bounding rectangle of `window_id` (in its own coordinates).
    pub rect: Rectangle,
    pub chan: Chan,
    pub dpi: DpiInfo,
    next_id: u32,
    next_screen_id: u32,
    buf: Vec<u8>,
    colors: BTreeMap<u32, u32>,
}

impl Display {
    /// Connects to `/dev/draw/new` on the raw screen (`window_id = 0`).
    pub fn open_screen() -> Result<Self, &'static str> {
        let dpi = read_dpi().unwrap_or_default();
        let ctl_fd = open_fd("/dev/draw/new", Access::ReadWrite)?;
        let ctl = read_ctl(ctl_fd)?;
        let data_path = format!("/dev/draw/{}/data", ctl.client_id);
        let data_fd = open_fd(&data_path, Access::ReadWrite)?;
        Ok(Self {
            ctl_fd,
            data_fd,
            client_id: ctl.client_id,
            window_id: 0,
            rect: ctl.r,
            chan: ctl.chan,
            dpi,
            next_id: 1,
            next_screen_id: 1,
            buf: Vec::with_capacity(4096),
            colors: BTreeMap::new(),
        })
    }

    /// Connects to `/dev/draw/new` and, if `/dev/winname` exists (running inside
    /// `rio`), attaches to the window's public image layer! Otherwise draws on
    /// screen `0`.
    pub fn open_window() -> Result<Self, &'static str> {
        let mut d = Self::open_screen()?;
        if let Some(name) = read_winname() {
            d.attach_window_by_name(&name)?;
        }
        Ok(d)
    }

    /// Re-attaches to `/dev/winname` after a `rio` window resize event (`r`).
    pub fn refresh_window(&mut self) -> Result<Rectangle, &'static str> {
        if let Some(name) = read_winname() {
            if self.window_id != 0 {
                let old = self.window_id;
                self.free_image(old);
            }
            self.attach_window_by_name(&name)?;
        } else {
            let ctl = self.query_ctl(0)?;
            self.rect = ctl.r;
        }
        Ok(self.rect)
    }

    fn attach_window_by_name(&mut self, name: &str) -> Result<(), &'static str> {
        let id = self.alloc_id();
        self.push_msg(&DrawMsg::AttachNamed {
            id,
            name: String::from(name),
        });
        self.flush_no_v()?;
        let ctl = self.query_ctl(id)?;
        self.window_id = id;
        self.rect = ctl.r;
        self.chan = ctl.chan;
        Ok(())
    }

    fn query_ctl(&self, img_id: u32) -> Result<CtlInfo, &'static str> {
        let _ = r::write(self.ctl_fd, &img_id.to_le_bytes()).map_err(|_| "write draw ctl failed")?;
        read_ctl(self.ctl_fd)
    }

    #[must_use]
    pub fn alloc_id(&mut self) -> u32 {
        let id = self.next_id;
        self.next_id += 1;
        id
    }

    #[must_use]
    pub fn alloc_screen_id(&mut self) -> u32 {
        let id = self.next_screen_id;
        self.next_screen_id += 1;
        id
    }

    /// Scales a logical 96-DPI pixel count to physical device pixels.
    #[must_use]
    pub const fn scale(&self, logical_px: i32) -> i32 {
        self.dpi.scale_px(logical_px)
    }

    pub fn push_msg(&mut self, msg: &DrawMsg) {
        encode_msg(msg, &mut self.buf);
        if self.buf.len() >= FLUSH_THRESHOLD {
            let _ = self.flush_no_v();
        }
    }

    /// Writes pending draw commands to `/dev/draw/<n>/data` without `v`.
    pub fn flush_no_v(&mut self) -> Result<(), &'static str> {
        if self.buf.is_empty() {
            return Ok(());
        }
        r::write(self.data_fd, &self.buf).map_err(|_| "write draw data failed")?;
        self.buf.clear();
        Ok(())
    }

    /// Appends `v` (flush to hardware display) and writes the batch to `#i`.
    pub fn flush(&mut self) -> Result<(), &'static str> {
        encode_msg(&DrawMsg::Flush, &mut self.buf);
        self.flush_no_v()
    }

    /// Returns a cached 1×1 replicated solid color image ID.
    pub fn color(&mut self, rgba: u32) -> u32 {
        if let Some(&id) = self.colors.get(&rgba) {
            return id;
        }
        let id = self.alloc_id();
        self.push_msg(&DrawMsg::AllocImage {
            id,
            screen_id: 0,
            refresh: Refresh::Backup,
            chan: Chan::RGBA32,
            repl: true,
            r: Rectangle::new(0, 0, 1, 1),
            clipr: Rectangle::new(-0x3fff_ffff, -0x3fff_ffff, 0x3fff_ffff, 0x3fff_ffff),
            color: rgba,
        });
        self.colors.insert(rgba, id);
        id
    }

    pub fn alloc_image(&mut self, r: Rectangle, chan: Chan, repl: bool, color: u32) -> u32 {
        let id = self.alloc_id();
        let clipr = if repl {
            Rectangle::new(-0x3fff_ffff, -0x3fff_ffff, 0x3fff_ffff, 0x3fff_ffff)
        } else {
            r
        };
        self.push_msg(&DrawMsg::AllocImage {
            id,
            screen_id: 0,
            refresh: Refresh::Backup,
            chan,
            repl,
            r,
            clipr,
            color,
        });
        id
    }

    pub fn alloc_screen(&mut self, image_id: u32, fill_color: u32, public: bool) -> u32 {
        let fill_id = self.color(fill_color);
        let sid = self.alloc_screen_id();
        self.push_msg(&DrawMsg::AllocScreen {
            id: sid,
            image_id,
            fill_id,
            public,
        });
        sid
    }

    pub fn alloc_layer(&mut self, screen_id: u32, r: Rectangle, color: u32) -> u32 {
        let id = self.alloc_id();
        self.push_msg(&DrawMsg::AllocImage {
            id,
            screen_id,
            refresh: Refresh::Backup,
            chan: Chan::XRGB32,
            repl: false,
            r,
            clipr: r,
            color,
        });
        id
    }

    pub fn free_image(&mut self, id: u32) {
        self.push_msg(&DrawMsg::FreeImage { id });
    }

    pub fn free_screen(&mut self, id: u32) {
        self.push_msg(&DrawMsg::FreeScreen { id });
    }

    pub fn name_image(&mut self, id: u32, attach: bool, name: &str) {
        self.push_msg(&DrawMsg::NameImage {
            id,
            attach,
            name: String::from(name),
        });
    }

    pub fn set_clip(&mut self, id: u32, repl: bool, clipr: Rectangle) {
        self.push_msg(&DrawMsg::SetClip { id, repl, clipr });
    }

    pub fn set_origin(&mut self, id: u32, log: Point, scr: Point) {
        self.push_msg(&DrawMsg::Origin { id, log, scr });
    }

    pub fn top_layers(&mut self, ids: &[u32]) {
        self.push_msg(&DrawMsg::OrderLayers {
            top: true,
            ids: ids.to_vec(),
        });
    }

    pub fn bottom_layers(&mut self, ids: &[u32]) {
        self.push_msg(&DrawMsg::OrderLayers {
            top: false,
            ids: ids.to_vec(),
        });
    }

    pub fn set_op(&mut self, op: DrawOp) {
        self.push_msg(&DrawMsg::SetOp { op });
    }

    #[allow(clippy::too_many_arguments)]
    pub fn draw(&mut self, dst: u32, r: Rectangle, src: u32, sp: Point, mask: u32, mp: Point) {
        if r.is_empty() {
            return;
        }
        self.push_msg(&DrawMsg::Draw {
            dst_id: dst,
            src_id: src,
            mask_id: mask,
            dstr: r,
            srcp: sp,
            maskp: mp,
        });
    }

    pub fn fill_rect(&mut self, dst: u32, r: Rectangle, rgba: u32) {
        if r.is_empty() {
            return;
        }
        let cid = self.color(rgba);
        self.draw(dst, r, cid, Point::ZERO, 0, Point::ZERO);
    }

    pub fn border(&mut self, dst: u32, r: Rectangle, thick: i32, rgba: u32) {
        if thick <= 0 || r.is_empty() {
            return;
        }
        let cid = self.color(rgba);
        let t = thick;
        let top = Rectangle::new(r.min.x, r.min.y, r.max.x, (r.min.y + t).min(r.max.y));
        let bot = Rectangle::new(r.min.x, (r.max.y - t).max(r.min.y), r.max.x, r.max.y);
        let left = Rectangle::new(r.min.x, top.max.y, (r.min.x + t).min(r.max.x), bot.min.y);
        let right = Rectangle::new((r.max.x - t).max(r.min.x), top.max.y, r.max.x, bot.min.y);
        for part in [top, bot, left, right] {
            if !part.is_empty() {
                self.draw(dst, part, cid, Point::ZERO, 0, Point::ZERO);
            }
        }
    }

    pub fn line(&mut self, dst: u32, p0: Point, p1: Point, radius: i32, rgba: u32) {
        let cid = self.color(rgba);
        self.push_msg(&DrawMsg::Line {
            dst_id: dst,
            p0,
            p1,
            end0: END_SQUARE,
            end1: END_SQUARE,
            radius,
            src_id: cid,
            sp: Point::ZERO,
        });
    }

    pub fn fill_ellipse(&mut self, dst: u32, center: Point, a: i32, b: i32, rgba: u32) {
        let cid = self.color(rgba);
        self.push_msg(&DrawMsg::Ellipse {
            filled: true,
            dst_id: dst,
            src_id: cid,
            center,
            a,
            b,
            thick: 0,
            sp: Point::ZERO,
            alpha: 0,
            phi: 0,
        });
    }

    pub fn load_pixels(&mut self, id: u32, r: Rectangle, data: &[u8]) {
        // Send in single write so large subfont strips flush cleanly.
        let _ = self.flush_no_v();
        let mut msg = Vec::with_capacity(21 + data.len());
        encode_msg(
            &DrawMsg::LoadPixels {
                id,
                r,
                compressed: false,
                data: data.to_vec(),
            },
            &mut msg,
        );
        let _ = r::write(self.data_fd, &msg);
    }

    pub fn read_pixels(&mut self, id: u32, r: Rectangle, out: &mut [u8]) -> Result<usize, &'static str> {
        self.push_msg(&DrawMsg::ReadPixels { id, r });
        self.flush_no_v()?;
        r::read(self.data_fd, out).map_err(|_| "read draw pixels failed")
    }
}

impl Drop for Display {
    fn drop(&mut self) {
        let _ = self.flush_no_v();
        let _ = r::close(self.data_fd);
        let _ = r::close(self.ctl_fd);
    }
}

fn open_fd(path: &str, access: Access) -> Result<Fd, &'static str> {
    let c = r::cstr(path.as_bytes()).map_err(|_| "bad path")?;
    r::open(
        &c,
        OpenMode {
            access,
            flags: OpenFlags::empty(),
        },
    )
    .map_err(|_| "open failed")
}

fn read_ctl(fd: Fd) -> Result<CtlInfo, &'static str> {
    let mut buf = [0u8; 160];
    let n = r::read(fd, &mut buf).map_err(|_| "read ctl failed")?;
    let s = core::str::from_utf8(&buf[..n]).map_err(|_| "ctl utf8")?;
    CtlInfo::parse(s).ok_or("ctl parse failed")
}

fn read_dpi() -> Option<DpiInfo> {
    let fd = open_fd("/dev/draw/dpi", Access::Read).ok()?;
    let mut buf = [0u8; 64];
    let n = r::read(fd, &mut buf).ok()?;
    let _ = r::close(fd);
    DpiInfo::parse(core::str::from_utf8(&buf[..n]).ok()?)
}

fn read_winname() -> Option<String> {
    let fd = open_fd("/dev/winname", Access::Read).ok()?;
    let mut buf = [0u8; 128];
    let n = r::read(fd, &mut buf).ok()?;
    let _ = r::close(fd);
    let s = core::str::from_utf8(&buf[..n]).ok()?.trim();
    (!s.is_empty()).then(|| String::from(s))
}

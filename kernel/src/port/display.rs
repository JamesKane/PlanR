//! Unified kernel display backend registry: UEFI GOP linear framebuffer
//! fallback and `virtio-gpu` (or future native display engines) primary scanout.

use alloc::string::String;
use alloc::sync::Arc;
use core::sync::atomic::{AtomicBool, Ordering};

use bootinfo::{Framebuffer, PixelFormat};
use memdraw::{DpiInfo, MemImage, Rectangle};

use crate::port::console;
use crate::port::lock::SpinLock;

/// Active display geometry and DPI metadata.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct DisplayMode {
    pub(crate) width: u32,
    pub(crate) height: u32,
    pub(crate) dpi: DpiInfo,
    pub(crate) name: &'static str,
}

/// Hardware display scanout driver interface.
pub(crate) trait DisplayBackend: Send + Sync {
    fn mode(&self) -> DisplayMode;
    /// Copies rectangle `rect` from canonical screen image `src` into hardware
    /// scanout backing memory.
    fn blit_rect(&self, src: &MemImage, rect: Rectangle);
    /// Pushes dirty rectangle `rect` to the physical/virtual display output.
    fn flush_rect(&self, rect: Rectangle);
    /// Uploads a 64×64 premultiplied BGRA hardware cursor image. Returns `true`
    /// if the backend supports hardware cursors.
    fn set_cursor(&self, _bgra: &[u32; 64 * 64], _hot_x: i32, _hot_y: i32) -> bool {
        false
    }
    /// Moves the hardware cursor to `(x, y)`. Returns `true` if handled.
    fn move_cursor(&self, _x: i32, _y: i32) -> bool {
        false
    }
}

struct Registry {
    gop: Option<Arc<dyn DisplayBackend>>,
    primary: Option<(String, Arc<dyn DisplayBackend>)>,
    dpi_override: Option<DpiInfo>,
}

static DISPLAY: SpinLock<Registry> = SpinLock::new(Registry {
    gop: None,
    primary: None,
    dpi_override: None,
});

static GRAPHICS_ACTIVE: AtomicBool = AtomicBool::new(false);

/// Linear UEFI GOP framebuffer backend (no readback from WC memory).
struct GopBackend {
    va: usize,
    width: u32,
    height: u32,
    stride: usize,
    format: PixelFormat,
    dpi: DpiInfo,
}

// SAFETY: `va` is a permanent kernel WC mapping of the firmware framebuffer,
// synchronized by `devdraw`'s draw lock and `console::suspend_screen`.
unsafe impl Send for GopBackend {}
// SAFETY: pixel writes are confined to the mapped framebuffer and serialized by callers.
unsafe impl Sync for GopBackend {}

impl DisplayBackend for GopBackend {
    fn mode(&self) -> DisplayMode {
        DisplayMode {
            width: self.width,
            height: self.height,
            dpi: self.dpi,
            name: "gop",
        }
    }

    fn blit_rect(&self, src: &MemImage, rect: Rectangle) {
        let bounds = Rectangle::new(0, 0, self.width.cast_signed(), self.height.cast_signed());
        let clip = rect.clip(bounds).clip(src.r);
        if clip.is_empty() {
            return;
        }
        let x0 = (clip.min.x - src.r.min.x).cast_unsigned() as usize;
        let w = (clip.max.x - clip.min.x).cast_unsigned() as usize;
        let base = self.va as *mut u32;
        for y in clip.min.y..clip.max.y {
            let sy = (y - src.r.min.y).cast_unsigned() as usize;
            let dy = y.cast_unsigned() as usize;
            let src_row = &src.pixels[sy * src.width + x0..sy * src.width + x0 + w];
            let dst_off = dy * self.stride + clip.min.x.cast_unsigned() as usize;
            for (i, px) in src_row.iter().enumerate() {
                let word = match self.format {
                    PixelFormat::Rgbx => px.to_rgba_le_u32(),
                    PixelFormat::Bgrx => px.to_bgra_u32(),
                };
                // SAFETY: `clip` is clamped within `[0..width) × [0..height)` and `stride >= width`.
                unsafe {
                    base.add(dst_off + i).write_volatile(word);
                }
            }
        }
    }

    fn flush_rect(&self, _rect: Rectangle) {
        core::sync::atomic::fence(Ordering::Release);
    }
}

/// Registers the UEFI GOP framebuffer mapped by `console::attach_screen`.
pub(crate) fn register_gop(fb: Framebuffer, va: u64) {
    let dpi = if fb.width >= 2560 {
        DpiInfo::from_dpi(192)
    } else {
        DpiInfo::default()
    };
    let backend = Arc::new(GopBackend {
        va: usize::try_from(va).unwrap_or(0),
        width: fb.width,
        height: fb.height,
        stride: usize::try_from(fb.stride).unwrap_or(0),
        format: fb.format,
        dpi,
    });
    DISPLAY.lock().gop = Some(backend);
}

/// Registers a primary display backend (such as `virtio-gpu`), taking priority
/// over the GOP fallback.
pub(crate) fn register_primary(unit: &str, backend: Arc<dyn DisplayBackend>) {
    let mode = backend.mode();
    DISPLAY.lock().primary = Some((String::from(unit), backend));
    crate::println!(
        "display: active backend {} ({unit}): {}x{} @ {} dpi",
        mode.name,
        mode.width,
        mode.height,
        mode.dpi.dpi
    );
}

/// Unregisters a primary display backend on `#$` detach.
pub(crate) fn unregister_primary(unit: &str) {
    let mut reg = DISPLAY.lock();
    if let Some((ref name, _)) = reg.primary
        && name == unit
    {
        reg.primary = None;
    }
}

/// Returns the highest-priority active display backend (`virtio-gpu` > GOP).
pub(crate) fn active() -> Option<Arc<dyn DisplayBackend>> {
    let reg = DISPLAY.lock();
    if let Some((_, ref b)) = reg.primary {
        return Some(Arc::clone(b));
    }
    reg.gop.as_ref().map(Arc::clone)
}

/// Returns the active display mode (with any user DPI override applied).
pub(crate) fn active_mode() -> Option<DisplayMode> {
    let reg = DISPLAY.lock();
    let mut mode = if let Some((_, ref b)) = reg.primary {
        b.mode()
    } else {
        reg.gop.as_ref()?.mode()
    };
    if let Some(dpi) = reg.dpi_override {
        mode.dpi = dpi;
    }
    Some(mode)
}

/// Updates the user-configured DPI / scale factor (`/dev/draw/dpi`).
#[allow(dead_code)]
pub(crate) fn set_dpi(dpi: DpiInfo) {
    DISPLAY.lock().dpi_override = Some(dpi);
}

/// Transitions ownership of the display from early `fbtext` console to `#i`
/// graphics mode. Safe to call repeatedly.
pub(crate) fn enter_graphics_mode() {
    if !GRAPHICS_ACTIVE.swap(true, Ordering::AcqRel) {
        console::suspend_screen();
    }
}

/// Returns display ownership to `fbtext` once the last `#i` client disconnects.
pub(crate) fn leave_graphics_mode() {
    if GRAPHICS_ACTIVE.swap(false, Ordering::AcqRel) {
        console::resume_screen();
    }
}

/// True if `#i` graphics mode has taken over the display.
#[allow(dead_code)]
pub(crate) fn is_graphics_active() -> bool {
    GRAPHICS_ACTIVE.load(Ordering::Acquire)
}

pub(crate) mod ktests {
    use super::active;
    use crate::port::ktest::{Fail, TestResult};
    use memdraw::{Chan, MemImage, Rectangle};

    pub(crate) fn display_backend_active() -> TestResult {
        let Some(backend) = active() else {
            return Err(Fail::Skipped("no display backend"));
        };
        let mode = backend.mode();
        if mode.width == 0 || mode.height == 0 {
            return Err("display mode has zero dimensions".into());
        }
        // Only flush on non-GOP (virtio-gpu) here so fbtext ktest pixels stay intact.
        if mode.name != "gop" {
            let img = MemImage::new(Rectangle::new(0, 0, 16, 16), Chan::XRGB32, false, 0x3366_99ff)
                .map_err(|_| "alloc test img failed")?;
            let r = Rectangle::new(0, 0, 16, 16);
            backend.blit_rect(&img, r);
            backend.flush_rect(r);
            let mut cur = [0u32; 64 * 64];
            cur[0] = 0xffff_ffff;
            let _ = backend.set_cursor(&cur, 0, 0);
            let _ = backend.move_cursor(32, 32);
        }
        Ok(())
    }
}

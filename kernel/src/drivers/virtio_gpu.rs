//! Virtio 1.x GPU 2D display & hardware cursor driver (`#![forbid(unsafe_code)]`).
//!
//! Uses P4's `VirtioPci` transport (`VirtIO` 1.2 §5.7):
//! - `controlq` (vq 0): `GET_DISPLAY_INFO`, `RESOURCE_CREATE_2D`,
//!   `RESOURCE_ATTACH_BACKING` (64 KiB scatter-gather chunks), `SET_SCANOUT`,
//!   `TRANSFER_TO_HOST_2D`, `RESOURCE_FLUSH`.
//! - `cursorq` (vq 1): 64×64 `B8G8R8A8_UNORM` hardware cursor via
//!   `UPDATE_CURSOR` / `MOVE_CURSOR`.

#![forbid(unsafe_code)]

use alloc::boxed::Box;
use alloc::string::String;
use alloc::sync::Arc;
use alloc::vec::Vec;

use devtree::{DriverSpec, MatchEntry, Naming, PciMatch, Rank};
use memdraw::{DpiInfo, MemImage, Rectangle};

use crate::drivers::virtio_pci::{VRING_DESC_F_WRITE, VirtioPci, Virtqueue};
use crate::port::devmgr::{self, AttachCx, DriverBinding, StopCx};
use crate::port::display::{self, DisplayBackend, DisplayMode};
use crate::port::dma::DmaBuf;
use crate::port::error::Result;
use crate::port::lock::SpinLock;
use crate::port::pci;

// VirtIO GPU 2D command types (VirtIO 1.2 §5.7.6.7).
const VIRTIO_GPU_CMD_GET_DISPLAY_INFO: u32 = 0x0100;
const VIRTIO_GPU_CMD_RESOURCE_CREATE_2D: u32 = 0x0101;
const VIRTIO_GPU_CMD_SET_SCANOUT: u32 = 0x0103;
const VIRTIO_GPU_CMD_RESOURCE_FLUSH: u32 = 0x0104;
const VIRTIO_GPU_CMD_TRANSFER_TO_HOST_2D: u32 = 0x0105;
const VIRTIO_GPU_CMD_RESOURCE_ATTACH_BACKING: u32 = 0x0106;
const VIRTIO_GPU_CMD_UPDATE_CURSOR: u32 = 0x0300;
const VIRTIO_GPU_CMD_MOVE_CURSOR: u32 = 0x0301;

// Response codes.
const VIRTIO_GPU_RESP_OK_NODATA: u32 = 0x1100;
const VIRTIO_GPU_RESP_OK_DISPLAY_INFO: u32 = 0x1101;

// Pixel formats.
const VIRTIO_GPU_FORMAT_B8G8R8A8_UNORM: u32 = 1;
const VIRTIO_GPU_FORMAT_B8G8R8X8_UNORM: u32 = 2;

const SCANOUT_RES_ID: u32 = 1;
const CURSOR_RES_ID: u32 = 2;
const CHUNK_BYTES: usize = 65536;
const HDR_LEN: usize = 24;

struct Inner {
    pci: VirtioPci,
    ctrl_vq: Virtqueue,
    cursor_vq: Option<Virtqueue>,
    cmd_buf: DmaBuf,
    resp_buf: DmaBuf,
    cursor_cmd_buf: DmaBuf,
    fb_chunks: Vec<DmaBuf>,
    cursor_buf: DmaBuf,
    width: u32,
    height: u32,
    cursor_hot_x: i32,
    cursor_hot_y: i32,
}

impl Inner {
    fn write_hdr(&mut self, cmd_type: u32) {
        let s = self.cmd_buf.as_mut_slice();
        s[..HDR_LEN].fill(0);
        s[0..4].copy_from_slice(&cmd_type.to_le_bytes());
    }

    fn exec_ctrl(&mut self, req_len: usize, resp_len: usize) -> Result<u32> {
        self.cmd_buf.sync_for_device();
        self.resp_buf.as_mut_slice()[..resp_len].fill(0);
        self.resp_buf.sync_for_device();
        #[allow(clippy::cast_possible_truncation)]
        let descs = [
            (self.cmd_buf.phys(), req_len as u32, 0u16),
            (self.resp_buf.phys(), resp_len as u32, VRING_DESC_F_WRITE),
        ];
        self.ctrl_vq.exec_chain(self.pci.notify_mmio(), &descs)?;
        self.pci.ack_isr();
        self.resp_buf.sync_for_cpu();
        let resp_type = self.resp_buf.read_u32(0);
        Ok(resp_type)
    }

    fn get_display_info(&mut self) -> Result<(u32, u32)> {
        self.write_hdr(VIRTIO_GPU_CMD_GET_DISPLAY_INFO);
        // Header (24) + 16 display_one entries (24 bytes each) = 408 bytes.
        let resp = self.exec_ctrl(HDR_LEN, HDR_LEN + 16 * 24)?;
        if resp != VIRTIO_GPU_RESP_OK_DISPLAY_INFO {
            return Err("virtio-gpu GET_DISPLAY_INFO failed".into());
        }
        // First scanout: rect { x: u32, y: u32, width: u32, height: u32 }, enabled: u32, flags: u32.
        let w = self.resp_buf.read_u32(HDR_LEN + 8);
        let h = self.resp_buf.read_u32(HDR_LEN + 12);
        let enabled = self.resp_buf.read_u32(HDR_LEN + 16);
        if enabled != 0 && w >= 320 && h >= 200 && w <= 4096 && h <= 2160 {
            Ok((w, h))
        } else {
            Ok((1024, 768))
        }
    }

    fn resource_create_2d(&mut self, res_id: u32, format: u32, w: u32, h: u32) -> Result<()> {
        self.write_hdr(VIRTIO_GPU_CMD_RESOURCE_CREATE_2D);
        self.cmd_buf.write_u32(24, res_id);
        self.cmd_buf.write_u32(28, format);
        self.cmd_buf.write_u32(32, w);
        self.cmd_buf.write_u32(36, h);
        let resp = self.exec_ctrl(40, HDR_LEN)?;
        if resp != VIRTIO_GPU_RESP_OK_NODATA {
            return Err("virtio-gpu RESOURCE_CREATE_2D failed".into());
        }
        Ok(())
    }

    fn resource_attach_backing(&mut self, res_id: u32, entries: &[(u64, u32)]) -> Result<()> {
        self.write_hdr(VIRTIO_GPU_CMD_RESOURCE_ATTACH_BACKING);
        self.cmd_buf.write_u32(24, res_id);
        #[allow(clippy::cast_possible_truncation)]
        self.cmd_buf.write_u32(28, entries.len() as u32);
        let mut off = 32usize;
        for &(addr, len) in entries {
            self.cmd_buf.write_u64(off, addr);
            self.cmd_buf.write_u32(off + 8, len);
            self.cmd_buf.write_u32(off + 12, 0);
            off += 16;
        }
        let resp = self.exec_ctrl(off, HDR_LEN)?;
        if resp != VIRTIO_GPU_RESP_OK_NODATA {
            return Err("virtio-gpu RESOURCE_ATTACH_BACKING failed".into());
        }
        Ok(())
    }

    fn set_scanout(&mut self, scanout_id: u32, res_id: u32, w: u32, h: u32) -> Result<()> {
        self.write_hdr(VIRTIO_GPU_CMD_SET_SCANOUT);
        self.cmd_buf.write_u32(24, 0); // r.x
        self.cmd_buf.write_u32(28, 0); // r.y
        self.cmd_buf.write_u32(32, w); // r.width
        self.cmd_buf.write_u32(36, h); // r.height
        self.cmd_buf.write_u32(40, scanout_id);
        self.cmd_buf.write_u32(44, res_id);
        let resp = self.exec_ctrl(48, HDR_LEN)?;
        if resp != VIRTIO_GPU_RESP_OK_NODATA {
            return Err("virtio-gpu SET_SCANOUT failed".into());
        }
        Ok(())
    }

    fn transfer_to_host_2d(&mut self, res_id: u32, x: u32, y: u32, w: u32, h: u32, offset: u64) -> Result<()> {
        self.write_hdr(VIRTIO_GPU_CMD_TRANSFER_TO_HOST_2D);
        self.cmd_buf.write_u32(24, x);
        self.cmd_buf.write_u32(28, y);
        self.cmd_buf.write_u32(32, w);
        self.cmd_buf.write_u32(36, h);
        self.cmd_buf.write_u64(40, offset);
        self.cmd_buf.write_u32(48, res_id);
        self.cmd_buf.write_u32(52, 0);
        let resp = self.exec_ctrl(56, HDR_LEN)?;
        if resp != VIRTIO_GPU_RESP_OK_NODATA {
            return Err("virtio-gpu TRANSFER_TO_HOST_2D failed".into());
        }
        Ok(())
    }

    fn resource_flush(&mut self, res_id: u32, x: u32, y: u32, w: u32, h: u32) -> Result<()> {
        self.write_hdr(VIRTIO_GPU_CMD_RESOURCE_FLUSH);
        self.cmd_buf.write_u32(24, x);
        self.cmd_buf.write_u32(28, y);
        self.cmd_buf.write_u32(32, w);
        self.cmd_buf.write_u32(36, h);
        self.cmd_buf.write_u32(40, res_id);
        self.cmd_buf.write_u32(44, 0);
        let resp = self.exec_ctrl(48, HDR_LEN)?;
        if resp != VIRTIO_GPU_RESP_OK_NODATA {
            return Err("virtio-gpu RESOURCE_FLUSH failed".into());
        }
        Ok(())
    }

    fn send_cursor_cmd(&mut self, cmd_type: u32, x: i32, y: i32, res_id: u32) -> bool {
        let Some(ref mut vq) = self.cursor_vq else {
            return false;
        };
        let s = self.cursor_cmd_buf.as_mut_slice();
        s[..56].fill(0);
        s[0..4].copy_from_slice(&cmd_type.to_le_bytes());
        // pos: scanout_id (24), x (28), y (32), padding (36)
        s[24..28].copy_from_slice(&0u32.to_le_bytes());
        s[28..32].copy_from_slice(&x.max(0).cast_unsigned().to_le_bytes());
        s[32..36].copy_from_slice(&y.max(0).cast_unsigned().to_le_bytes());
        s[36..40].copy_from_slice(&0u32.to_le_bytes());
        // resource_id (40), hot_x (44), hot_y (48), padding (52)
        s[40..44].copy_from_slice(&res_id.to_le_bytes());
        s[44..48].copy_from_slice(&self.cursor_hot_x.max(0).cast_unsigned().to_le_bytes());
        s[48..52].copy_from_slice(&self.cursor_hot_y.max(0).cast_unsigned().to_le_bytes());
        self.cursor_cmd_buf.sync_for_device();
        let ok = vq
            .exec_chain(self.pci.notify_mmio(), &[(self.cursor_cmd_buf.phys(), 56, 0)])
            .is_ok();
        self.pci.ack_isr();
        ok
    }
}

struct VirtioGpuDev {
    width: u32,
    height: u32,
    inner: SpinLock<Option<Inner>>,
}

impl DisplayBackend for VirtioGpuDev {
    fn mode(&self) -> DisplayMode {
        let dpi = if self.width >= 2560 {
            DpiInfo::from_dpi(192)
        } else {
            DpiInfo::default()
        };
        DisplayMode {
            width: self.width,
            height: self.height,
            dpi,
            name: "virtio-gpu",
        }
    }

    fn blit_rect(&self, src: &MemImage, rect: Rectangle) {
        let mut guard = self.inner.lock();
        let Some(inner) = guard.as_mut() else {
            return;
        };
        let bounds = Rectangle::new(0, 0, inner.width.cast_signed(), inner.height.cast_signed());
        let clip = rect.clip(bounds).clip(src.r);
        if clip.is_empty() {
            return;
        }
        let fb_stride_bytes = inner.width as usize * 4;
        let x0 = (clip.min.x - src.r.min.x).cast_unsigned() as usize;
        let dx0 = clip.min.x.cast_unsigned() as usize;
        let w = (clip.max.x - clip.min.x).cast_unsigned() as usize;

        for y in clip.min.y..clip.max.y {
            let sy = (y - src.r.min.y).cast_unsigned() as usize;
            let dy = y.cast_unsigned() as usize;
            let src_row = &src.pixels[sy * src.width + x0..sy * src.width + x0 + w];
            let row_byte_start = dy * fb_stride_bytes + dx0 * 4;
            let mut byte_pos = row_byte_start;
            for px in src_row {
                let chunk_idx = byte_pos / CHUNK_BYTES;
                let off = byte_pos % CHUNK_BYTES;
                if let Some(chunk) = inner.fb_chunks.get_mut(chunk_idx) {
                    chunk.as_mut_slice()[off..off + 4].copy_from_slice(&px.to_bgra_u32().to_le_bytes());
                }
                byte_pos += 4;
            }
        }
        for chunk in &inner.fb_chunks {
            chunk.sync_for_device();
        }
    }

    fn flush_rect(&self, rect: Rectangle) {
        let mut guard = self.inner.lock();
        let Some(inner) = guard.as_mut() else {
            return;
        };
        let bounds = Rectangle::new(0, 0, inner.width.cast_signed(), inner.height.cast_signed());
        let clip = rect.clip(bounds);
        if clip.is_empty() {
            return;
        }
        let x = clip.min.x.cast_unsigned();
        let y = clip.min.y.cast_unsigned();
        let w = clip.dx().cast_unsigned();
        let h = clip.dy().cast_unsigned();
        let offset = (u64::from(y) * u64::from(inner.width) + u64::from(x)) * 4;
        let _ = inner.transfer_to_host_2d(SCANOUT_RES_ID, x, y, w, h, offset);
        let _ = inner.resource_flush(SCANOUT_RES_ID, x, y, w, h);
    }

    fn set_cursor(&self, bgra: &[u32; 64 * 64], hot_x: i32, hot_y: i32) -> bool {
        let mut guard = self.inner.lock();
        let Some(inner) = guard.as_mut() else {
            return false;
        };
        if inner.cursor_vq.is_none() {
            return false;
        }
        inner.cursor_hot_x = hot_x;
        inner.cursor_hot_y = hot_y;
        let dst = inner.cursor_buf.as_mut_slice();
        for (i, &px) in bgra.iter().enumerate() {
            dst[i * 4..i * 4 + 4].copy_from_slice(&px.to_le_bytes());
        }
        inner.cursor_buf.sync_for_device();
        let _ = inner.transfer_to_host_2d(CURSOR_RES_ID, 0, 0, 64, 64, 0);
        inner.send_cursor_cmd(VIRTIO_GPU_CMD_UPDATE_CURSOR, 0, 0, CURSOR_RES_ID)
    }

    fn move_cursor(&self, x: i32, y: i32) -> bool {
        let mut guard = self.inner.lock();
        let Some(inner) = guard.as_mut() else {
            return false;
        };
        inner.send_cursor_cmd(VIRTIO_GPU_CMD_MOVE_CURSOR, x, y, CURSOR_RES_ID)
    }
}

struct VirtioGpuBinding {
    unit_name: String,
    dev: Arc<VirtioGpuDev>,
}

impl DriverBinding for VirtioGpuBinding {
    fn stop(&mut self, _cx: &mut StopCx) {
        display::unregister_primary(&self.unit_name);
        if let Some(inner) = self.dev.inner.lock().take() {
            inner.pci.reset();
        }
    }
}

fn attach(cx: &AttachCx) -> Result<Box<dyn DriverBinding>> {
    let pdev = pci::device(cx.id)?;
    let vpci = VirtioPci::init(cx.id, &pdev, 0)?;
    let ctrl_vq = vpci.setup_queue(cx.id, 0)?;
    let cursor_vq = vpci.setup_queue(cx.id, 1).ok();

    let cmd_buf = DmaBuf::alloc(Some(cx.id), 8192)?;
    let resp_buf = DmaBuf::alloc(Some(cx.id), 4096)?;
    let cursor_cmd_buf = DmaBuf::alloc(Some(cx.id), 4096)?;
    let cursor_buf = DmaBuf::alloc(Some(cx.id), 64 * 64 * 4)?;
    vpci.set_driver_ok()?;

    let mut inner = Inner {
        pci: vpci,
        ctrl_vq,
        cursor_vq,
        cmd_buf,
        resp_buf,
        cursor_cmd_buf,
        fb_chunks: Vec::new(),
        cursor_buf,
        width: 1024,
        height: 768,
        cursor_hot_x: 0,
        cursor_hot_y: 0,
    };

    let (width, height) = inner.get_display_info()?;
    inner.width = width;
    inner.height = height;

    let total_bytes = (width as usize)
        .checked_mul(height as usize)
        .and_then(|n| n.checked_mul(4))
        .ok_or("virtio-gpu framebuffer size overflow")?;
    let n_chunks = total_bytes.div_ceil(CHUNK_BYTES);
    let mut entries = Vec::with_capacity(n_chunks);
    let mut remaining = total_bytes;
    for _ in 0..n_chunks {
        let chunk = DmaBuf::alloc(Some(cx.id), CHUNK_BYTES)?;
        #[allow(clippy::cast_possible_truncation)]
        let seg_len = remaining.min(CHUNK_BYTES) as u32;
        entries.push((chunk.phys(), seg_len));
        inner.fb_chunks.push(chunk);
        remaining = remaining.saturating_sub(CHUNK_BYTES);
    }

    inner.resource_create_2d(SCANOUT_RES_ID, VIRTIO_GPU_FORMAT_B8G8R8X8_UNORM, width, height)?;
    inner.resource_attach_backing(SCANOUT_RES_ID, &entries)?;
    inner.set_scanout(0, SCANOUT_RES_ID, width, height)?;

    // Prepare 64x64 hardware cursor resource.
    if inner.cursor_vq.is_some() {
        let cphys = inner.cursor_buf.phys();
        if inner
            .resource_create_2d(CURSOR_RES_ID, VIRTIO_GPU_FORMAT_B8G8R8A8_UNORM, 64, 64)
            .is_ok()
        {
            let _ = inner.resource_attach_backing(CURSOR_RES_ID, &[(cphys, 64 * 64 * 4)]);
        }
    }

    let dev = Arc::new(VirtioGpuDev {
        width,
        height,
        inner: SpinLock::new(Some(inner)),
    });
    display::register_primary(&cx.unit_name, Arc::clone(&dev) as Arc<dyn DisplayBackend>);
    Ok(Box::new(VirtioGpuBinding {
        unit_name: cx.unit_name.clone(),
        dev,
    }))
}

const MATCHES: &[MatchEntry] = &[MatchEntry::Pci(PciMatch::device(0x1af4, 0x1050).with_rank(Rank::Exact))];

const SPEC: DriverSpec = DriverSpec {
    name: "virtio-gpu",
    naming: Naming::Indexed("gpu"),
    matches: MATCHES,
    user_tier: false,
};

pub(crate) fn register() {
    devmgr::register_driver(SPEC, attach);
}

pub(crate) mod ktests {
    use crate::port::ktest::{Fail, TestResult};
    use crate::port::{devmgr, display, pci};

    pub(crate) fn virtio_gpu_scanout_and_rebind() -> TestResult {
        let Some(gpu_id) = pci::all_devices()
            .into_iter()
            .find(|d| d.vendor == 0x1af4 && d.device == 0x1050)
            .map(|d| d.id)
        else {
            return Err(Fail::Skipped("no virtio-gpu PCI device"));
        };
        let mode = display::active_mode().ok_or("no active display mode")?;
        if mode.name != "virtio-gpu" || mode.width == 0 || mode.height == 0 {
            return Err("virtio-gpu not registered as primary backend".into());
        }
        devmgr::reset(gpu_id).map_err(|_| "virtio-gpu reset failed")?;
        let after = display::active_mode().ok_or("no display mode after reset")?;
        if after.name != "virtio-gpu" {
            return Err("virtio-gpu missing after reset".into());
        }
        Ok(())
    }
}

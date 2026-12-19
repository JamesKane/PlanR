//! Minimal pure-Rust QMP JSON client over Unix domain sockets + golden PNG comparator.
//!
//! Used by `cargo xtask test --only gui-rio` to drive real `virtio-tablet` /
//! `virtio-keyboard` input events, capture QEMU's `virtio-gpu` scanout via
//! `screendump`, convert PPM → PNG with `lib/memdraw`, and compare pixel-by-pixel
//! against `oracle/screenshots/*.png`.

use std::fs;
use std::io::{BufRead, BufReader, Write};
use std::os::unix::net::UnixStream;
use std::path::Path;
use std::time::{Duration, Instant};

use memdraw::{Chan, MemImage, Rgba, decode_png, decode_ppm, encode_png};

use crate::json::{self, Value};

pub(crate) struct QmpClient {
    reader: BufReader<UnixStream>,
    writer: UnixStream,
}

impl QmpClient {
    /// Connects to QEMU's QMP Unix socket (waiting up to `timeout` for it to appear)
    /// and completes the `qmp_capabilities` handshake.
    pub(crate) fn connect(sock: &Path, timeout: Duration) -> Result<Self, String> {
        let deadline = Instant::now() + timeout;
        let stream = loop {
            match UnixStream::connect(sock) {
                Ok(s) => break s,
                Err(_) if Instant::now() < deadline => {
                    std::thread::sleep(Duration::from_millis(25));
                }
                Err(e) => return Err(format!("QMP connect {}: {e}", sock.display())),
            }
        };
        let _ = stream.set_read_timeout(Some(Duration::from_secs(30)));
        let _ = stream.set_write_timeout(Some(Duration::from_secs(10)));
        let writer = stream.try_clone().map_err(|e| format!("QMP clone: {e}"))?;
        let mut client = Self {
            reader: BufReader::new(stream),
            writer,
        };
        // Read initial QMP greeting `{"QMP": ...}`.
        let greeting = client.read_json_line()?;
        if greeting.get("QMP").is_none() {
            return Err(format!("unexpected QMP greeting: {greeting:?}"));
        }
        // Negotiate capabilities.
        client.exec_raw(r#"{"execute":"qmp_capabilities"}"#)?;
        Ok(client)
    }

    fn read_json_line(&mut self) -> Result<Value, String> {
        let mut line = String::new();
        let n = self.reader.read_line(&mut line).map_err(|e| format!("QMP read: {e}"))?;
        if n == 0 {
            return Err(String::from("QMP EOF"));
        }
        json::parse(line.trim())
    }

    fn exec_raw(&mut self, cmd_json: &str) -> Result<Value, String> {
        self.writer
            .write_all(cmd_json.as_bytes())
            .and_then(|()| self.writer.write_all(b"\n"))
            .and_then(|()| self.writer.flush())
            .map_err(|e| format!("QMP write: {e}"))?;
        loop {
            let val = self.read_json_line()?;
            if val.get("event").is_some() {
                continue;
            }
            if let Some(err) = val.get("error") {
                return Err(format!("QMP error: {err:?}"));
            }
            if let Some(ret) = val.get("return") {
                return Ok(ret.clone());
            }
        }
    }

    /// Captures QEMU's scanout (optionally targeting a specific `device`, e.g. `"gpu0"`)
    /// into a binary PPM (P6) file at `ppm_path`.
    pub(crate) fn screendump(&mut self, ppm_path: &Path, device: Option<&str>) -> Result<(), String> {
        let path_str = ppm_path
            .to_str()
            .ok_or("screendump path is not valid UTF-8")?
            .replace('\\', "\\\\")
            .replace('"', "\\\"");
        let cmd = if let Some(dev) = device {
            format!(r#"{{"execute":"screendump","arguments":{{"filename":"{path_str}","device":"{dev}","head":0}}}}"#)
        } else {
            format!(r#"{{"execute":"screendump","arguments":{{"filename":"{path_str}"}}}}"#)
        };
        self.exec_raw(&cmd)?;
        Ok(())
    }

    /// Moves QEMU's absolute tablet pointer (`virtio-tablet-pci`) to pixel `(x, y)`
    /// on a `width × height` display.
    pub(crate) fn move_abs_mouse(&mut self, x: i32, y: i32, width: i32, height: i32) -> Result<(), String> {
        let ax = (i64::from(x.clamp(0, width - 1)) * 32_767) / i64::from((width - 1).max(1));
        let ay = (i64::from(y.clamp(0, height - 1)) * 32_767) / i64::from((height - 1).max(1));
        let cmd = format!(
            r#"{{"execute":"input-send-event","arguments":{{"events":[{{"type":"abs","data":{{"axis":"x","value":{ax}}}}},{{"type":"abs","data":{{"axis":"y","value":{ay}}}}}]}}}}"#
        );
        self.exec_raw(&cmd)?;
        Ok(())
    }

    /// Presses (`down`) or releases a pointer button: `"left"`, `"middle"` or `"right"`.
    pub(crate) fn mouse_button(&mut self, button: &str, down: bool) -> Result<(), String> {
        let cmd = format!(
            r#"{{"execute":"input-send-event","arguments":{{"events":[{{"type":"btn","data":{{"down":{down},"button":"{button}"}}}}]}}}}"#
        );
        self.exec_raw(&cmd)?;
        Ok(())
    }

    /// Injects a relative pointer movement `(dx, dy)` (e.g. for `usb-mouse`).
    pub(crate) fn move_rel_mouse(&mut self, dx: i32, dy: i32) -> Result<(), String> {
        let cmd = format!(
            r#"{{"execute":"input-send-event","arguments":{{"events":[{{"type":"rel","data":{{"axis":"x","value":{dx}}}}},{{"type":"rel","data":{{"axis":"y","value":{dy}}}}}]}}}}"#
        );
        self.exec_raw(&cmd)?;
        Ok(())
    }

    /// Hot-plugs a QEMU device (`driver`, `id`) onto `bus` (e.g. `"xhci0.0"`),
    /// optionally at a specific `port` (e.g. `"3"` for a hub, `"3.1"` behind it).
    pub(crate) fn device_add(&mut self, driver: &str, id: &str, bus: &str, port: Option<&str>) -> Result<(), String> {
        let cmd = if let Some(p) = port {
            format!(
                r#"{{"execute":"device_add","arguments":{{"driver":"{driver}","id":"{id}","bus":"{bus}","port":"{p}"}}}}"#
            )
        } else {
            format!(r#"{{"execute":"device_add","arguments":{{"driver":"{driver}","id":"{id}","bus":"{bus}"}}}}"#)
        };
        self.exec_raw(&cmd)?;
        Ok(())
    }

    /// Hot-unplugs a QEMU device by `id`.
    pub(crate) fn device_del(&mut self, id: &str) -> Result<(), String> {
        let cmd = format!(r#"{{"execute":"device_del","arguments":{{"id":"{id}"}}}}"#);
        self.exec_raw(&cmd)?;
        Ok(())
    }
}

/// Converts `actual_ppm` → PNG at `actual_png` and compares pixel-by-pixel against
/// `golden_png`. If `PLANR_UPDATE_GOLDEN=1` is set in the environment, writes
/// `golden_png` from `actual_png` instead.
pub(crate) fn verify_screenshot(
    actual_ppm: &Path,
    golden_png: &Path,
    actual_png: &Path,
    diff_png: &Path,
) -> Result<(), String> {
    let ppm_bytes = fs::read(actual_ppm).map_err(|e| format!("read {}: {e}", actual_ppm.display()))?;
    let actual = decode_ppm(&ppm_bytes).map_err(|e| format!("decode PPM {}: {e:?}", actual_ppm.display()))?;
    let actual_png_bytes = encode_png(&actual);
    if let Some(parent) = actual_png.parent() {
        let _ = fs::create_dir_all(parent);
    }
    fs::write(actual_png, &actual_png_bytes).map_err(|e| format!("write {}: {e}", actual_png.display()))?;

    if std::env::var_os("PLANR_UPDATE_GOLDEN").is_some() {
        if let Some(parent) = golden_png.parent() {
            fs::create_dir_all(parent).map_err(|e| format!("mkdir {}: {e}", parent.display()))?;
        }
        fs::write(golden_png, &actual_png_bytes).map_err(|e| format!("write {}: {e}", golden_png.display()))?;
        println!(
            "xtask: updated golden screenshot {} ({}x{})",
            golden_png.display(),
            actual.width,
            actual.height
        );
        return Ok(());
    }

    let golden_bytes = fs::read(golden_png).map_err(|e| {
        format!(
            "missing golden screenshot {} ({e}); run with PLANR_UPDATE_GOLDEN=1 to create",
            golden_png.display()
        )
    })?;
    let golden = decode_png(&golden_bytes).map_err(|e| format!("decode golden PNG {}: {e:?}", golden_png.display()))?;

    if actual.width != golden.width || actual.height != golden.height {
        return Err(format!(
            "screenshot size mismatch: got {}x{}, expected {}x{} (saved {})",
            actual.width,
            actual.height,
            golden.width,
            golden.height,
            actual_png.display()
        ));
    }

    let mut diff_count = 0usize;
    let mut diff_img =
        MemImage::new(actual.r, Chan::RGBA32, false, 0x0000_00ff).map_err(|_| "diff image alloc failed")?;

    for y in 0..actual.height {
        for x in 0..actual.width {
            let idx = y * actual.width + x;
            let a = actual.pixels[idx];
            let g = golden.pixels[idx];
            if a.r != g.r || a.g != g.g || a.b != g.b {
                diff_count += 1;
                diff_img.pixels[idx] = Rgba::new(255, 0, 255, 255);
            } else {
                diff_img.pixels[idx] = Rgba::new(a.r / 3, a.g / 3, a.b / 3, 255);
            }
        }
    }

    if diff_count > 0 {
        let diff_bytes = encode_png(&diff_img);
        let _ = fs::write(diff_png, diff_bytes);
        return Err(format!(
            "screenshot mismatch: {diff_count} pixel(s) differ from {} (actual: {}, diff: {})",
            golden_png.display(),
            actual_png.display(),
            diff_png.display()
        ));
    }
    Ok(())
}

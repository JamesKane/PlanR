//! UEFI PXE/TFTP netboot support for 9boot.
//!
//! Supports both pure UEFI PXE boot (launched over TFTP with no local disk)
//! and ESP-launched `netboot=tftp://<ipv4>[/<prefix>]` in `plan9.ini` (with
//! fallback to the local ESP if TFTP fails).

use alloc::format;
use alloc::vec;
use alloc::vec::Vec;
use core::fmt::Write as _;

use uefi::{Boot, PxeBaseCode, Status, SystemTable};

const MAX_CONFIG_BYTES: usize = 256 * 1024;
const MAX_KERNEL_BYTES: usize = 128 * 1024 * 1024;
const MAX_ARCHIVE_BYTES: usize = 128 * 1024 * 1024;

/// Looks up the last `key=value` entry in `plan9.ini` bytes.
pub(crate) fn config_get<'a>(config: &'a [u8], key: &str) -> Option<&'a str> {
    let text = core::str::from_utf8(config).ok()?;
    text.lines()
        .map(str::trim)
        .filter(|l| !l.is_empty() && !l.starts_with('#'))
        .filter_map(|l| l.split_once('='))
        .filter(|(k, _)| k.trim() == key)
        .map(|(_, v)| v.trim())
        .next_back()
}

/// Parses `tftp://<a.b.c.d>[:port][/<prefix>]` into `(server_ipv4, prefix)`.
/// Defaults `prefix` to `"planr"` when omitted.
pub(crate) fn parse_tftp_url(url: &str) -> Option<([u8; 4], &str)> {
    let rest = url.strip_prefix("tftp://")?;
    let (host_port, raw_prefix) = match rest.find('/') {
        Some(idx) => (&rest[..idx], &rest[idx + 1..]),
        None => (rest, ""),
    };
    let host = host_port.split(':').next()?;
    let ip = parse_ipv4(host)?;
    let prefix = raw_prefix.trim_matches('/');
    let prefix = if prefix.is_empty() { "planr" } else { prefix };
    Some((ip, prefix))
}

/// Boot files retrieved over TFTP.
pub(crate) struct NetFiles {
    pub(crate) config: Vec<u8>,
    pub(crate) kernel: Vec<u8>,
    pub(crate) archive: Option<Vec<u8>>,
}

fn parse_ipv4(text: &str) -> Option<[u8; 4]> {
    let mut parts = text.split('.');
    let mut octets = [0u8; 4];
    for slot in &mut octets {
        *slot = parts.next()?.parse::<u8>().ok()?;
    }
    if parts.next().is_some() {
        return None;
    }
    Some(octets)
}

fn tftp_fetch(pxe: &PxeBaseCode, server: [u8; 4], path: &str, max_bytes: usize) -> uefi::Result<Vec<u8>> {
    let mut path_z = Vec::with_capacity(path.len() + 1);
    path_z.extend_from_slice(path.as_bytes());
    path_z.push(0);

    let initial_size = match pxe.tftp_file_size(server, &path_z) {
        Ok(sz) => {
            let sz = usize::try_from(sz).map_err(|_| Status::BAD_BUFFER_SIZE)?;
            if sz > max_bytes {
                return Err(Status::OUT_OF_RESOURCES);
            }
            sz.max(1)
        }
        Err(Status::NOT_FOUND) => return Err(Status::NOT_FOUND),
        Err(_) => (4 * 1024 * 1024).min(max_bytes),
    };

    let mut buf = vec![0u8; initial_size];
    match pxe.tftp_read_into(server, &path_z, &mut buf) {
        Ok(n) => {
            buf.truncate(n);
            Ok(buf)
        }
        Err((Status::BUFFER_TOO_SMALL, needed)) => {
            let need = usize::try_from(needed).map_err(|_| Status::BAD_BUFFER_SIZE)?;
            if need > max_bytes || need == 0 {
                return Err(Status::OUT_OF_RESOURCES);
            }
            buf.resize(need, 0);
            let n = pxe.tftp_read_into(server, &path_z, &mut buf).map_err(|(st, _)| st)?;
            buf.truncate(n);
            Ok(buf)
        }
        Err((st, _)) => Err(st),
    }
}

/// Ensures PXE is started and DHCP has obtained an IPv4 lease.
pub(crate) fn ensure_dhcp(st: &SystemTable<Boot>, pxe: &PxeBaseCode) -> uefi::Result<()> {
    if !pxe.is_started() {
        pxe.start()?;
    }
    if !pxe.has_dhcp() {
        let _ = writeln!(st.stdout(), "9boot: netboot running DHCP...");
        pxe.dhcp()?;
    }
    Ok(())
}

/// Downloads `plan9.ini` (optional), `kernel` (required), and `boot.arc`
/// (optional) from `tftp://<server>/<prefix>/...`.
pub(crate) fn load_files(
    st: &SystemTable<Boot>,
    pxe: &PxeBaseCode,
    server: [u8; 4],
    prefix: &str,
    fallback_config: Option<&[u8]>,
) -> uefi::Result<NetFiles> {
    let client = pxe.station_ipv4();
    let _ = writeln!(
        st.stdout(),
        "9boot: netboot {}.{}.{}.{} <- tftp://{}.{}.{}.{}/{prefix}",
        client[0],
        client[1],
        client[2],
        client[3],
        server[0],
        server[1],
        server[2],
        server[3]
    );

    let cfg_path = format!("{prefix}/plan9.ini");
    let config = match tftp_fetch(pxe, server, &cfg_path, MAX_CONFIG_BYTES) {
        Ok(c) => {
            let _ = writeln!(st.stdout(), "9boot: tftp {cfg_path} ({} bytes)", c.len());
            c
        }
        Err(_) => fallback_config.map_or_else(Vec::new, <[u8]>::to_vec),
    };

    let kern_path = format!("{prefix}/kernel");
    let kernel = tftp_fetch(pxe, server, &kern_path, MAX_KERNEL_BYTES)?;
    let _ = writeln!(
        st.stdout(),
        "9boot: tftp {kern_path} ({} KiB)",
        kernel.len().div_ceil(1024)
    );

    let arc_path = format!("{prefix}/boot.arc");
    let archive = match tftp_fetch(pxe, server, &arc_path, MAX_ARCHIVE_BYTES) {
        Ok(a) => {
            let _ = writeln!(st.stdout(), "9boot: tftp {arc_path} ({} KiB)", a.len().div_ceil(1024));
            Some(a)
        }
        Err(_) => None,
    };

    Ok(NetFiles {
        config,
        kernel,
        archive,
    })
}

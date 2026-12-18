//! `EFI_PXE_BASE_CODE_PROTOCOL`: DHCP and TFTP file retrieval for UEFI netboot.

use core::ffi::c_void;
use core::ptr;

use crate::{Guid, Protocol, Result, Status, raw};

const TFTP_GET_FILE_SIZE: u32 = 1;
const TFTP_READ_FILE: u32 = 2;

/// Typed view of `EFI_PXE_BASE_CODE_PROTOCOL`.
#[repr(transparent)]
#[derive(Debug)]
pub struct PxeBaseCode(raw::PxeBaseCode);

// SAFETY: GUID and layout match UEFI 2.10 §24.3 `EFI_PXE_BASE_CODE_PROTOCOL`.
unsafe impl Protocol for PxeBaseCode {
    const GUID: Guid = Guid::new(0x03c4_e603, 0xac28, 0x11d3, 0x9a2d, 0x0090_273f_c14d);
}

fn ipv4_to_efi(ip: [u8; 4]) -> [u32; 4] {
    [u32::from_ne_bytes(ip), 0, 0, 0]
}

fn efi_to_ipv4(efi: [u32; 4]) -> [u8; 4] {
    efi[0].to_ne_bytes()
}

/// Extracts the next-server IPv4 address (`siaddr` at bytes 20..24, falling back
/// to DHCP Option 54 Server Identifier) from a raw BOOTP/DHCPv4 packet.
#[must_use]
pub(crate) fn dhcp_server_ipv4(pkt: &[u8]) -> Option<[u8; 4]> {
    if pkt.len() < 240 {
        return None;
    }
    let siaddr = [pkt[20], pkt[21], pkt[22], pkt[23]];
    if siaddr != [0, 0, 0, 0] {
        return Some(siaddr);
    }
    // Check DHCP magic cookie (99.130.83.99) and scan options for Option 54.
    if pkt[236..240] != [99, 130, 83, 99] {
        return None;
    }
    let mut off = 240usize;
    while off < pkt.len() {
        let code = pkt[off];
        if code == 0 {
            off += 1;
            continue;
        }
        if code == 255 {
            break;
        }
        let len = usize::from(*pkt.get(off + 1)?);
        let data = pkt.get(off + 2..off + 2 + len)?;
        if code == 54 && len == 4 {
            let ip = [data[0], data[1], data[2], data[3]];
            if ip != [0, 0, 0, 0] {
                return Some(ip);
            }
        }
        off += 2 + len;
    }
    None
}

impl PxeBaseCode {
    fn ptr(&self) -> *mut raw::PxeBaseCode {
        (&raw const self.0).cast_mut()
    }

    fn mode(&self) -> Option<&raw::PxeBaseCodeMode> {
        // SAFETY: firmware keeps `mode` valid for the lifetime of the protocol.
        unsafe { self.0.mode.as_ref() }
    }

    /// True if PXE base code has been started.
    #[must_use]
    pub fn is_started(&self) -> bool {
        self.mode().is_some_and(|m| m.started != 0)
    }

    /// True if a DHCP ACK packet has been received.
    #[must_use]
    pub fn has_dhcp(&self) -> bool {
        self.mode().is_some_and(|m| m.dhcp_ack_received != 0)
    }

    /// Starts the PXE base code protocol in IPv4 mode.
    pub fn start(&self) -> Result<()> {
        // SAFETY: valid protocol pointer; `use_ipv6 = 0`.
        unsafe { (self.0.start)(self.ptr(), 0) }.to_result()
    }

    /// Runs DHCP discovery/request to obtain an IPv4 lease.
    pub fn dhcp(&self) -> Result<()> {
        // SAFETY: valid protocol pointer; `sort_offers = 1`.
        unsafe { (self.0.dhcp)(self.ptr(), 1) }.to_result()
    }

    /// Current station IPv4 address assigned by DHCP.
    #[must_use]
    pub fn station_ipv4(&self) -> [u8; 4] {
        self.mode().map_or([0; 4], |m| efi_to_ipv4(m.station_ip))
    }

    /// TFTP boot server IPv4 address advertised in PXE reply, proxy offer, or DHCP ACK.
    #[must_use]
    pub fn server_ipv4(&self) -> Option<[u8; 4]> {
        let m = self.mode()?;
        if m.pxe_reply_received != 0
            && let Some(ip) = dhcp_server_ipv4(&m.pxe_reply)
        {
            return Some(ip);
        }
        if m.proxy_offer_received != 0
            && let Some(ip) = dhcp_server_ipv4(&m.proxy_offer)
        {
            return Some(ip);
        }
        if m.dhcp_ack_received != 0 {
            return dhcp_server_ipv4(&m.dhcp_ack);
        }
        None
    }

    /// Queries the byte size of `filename` (NUL-terminated ASCII) on `server`
    /// using TFTP `tsize` (`TFTP_GET_FILE_SIZE`).
    pub fn tftp_file_size(&self, server: [u8; 4], filename_z: &[u8]) -> Result<u64> {
        let ip = ipv4_to_efi(server);
        let mut size = 0u64;
        let blksize = 1468usize;
        // SAFETY: valid pointers; `TFTP_GET_FILE_SIZE` writes size without touching `buf`.
        let st = unsafe {
            (self.0.mtftp)(
                self.ptr(),
                TFTP_GET_FILE_SIZE,
                ptr::null_mut(),
                0,
                &raw mut size,
                &raw const blksize,
                &raw const ip,
                filename_z.as_ptr(),
                ptr::null(),
                0,
            )
        };
        st.to_result()?;
        Ok(size)
    }

    /// Reads `filename_z` (NUL-terminated ASCII) from `server` into `buf`,
    /// returning the number of bytes read. On `Status::BUFFER_TOO_SMALL`, the
    /// required size is returned via `Err((Status::BUFFER_TOO_SMALL, needed))`.
    pub fn tftp_read_into(
        &self,
        server: [u8; 4],
        filename_z: &[u8],
        buf: &mut [u8],
    ) -> core::result::Result<usize, (Status, u64)> {
        let ip = ipv4_to_efi(server);
        let mut size = buf.len() as u64;
        let blksize = 1468usize;
        // SAFETY: `buf` is valid for `size` writable bytes; `filename_z` is NUL-terminated.
        let st = unsafe {
            (self.0.mtftp)(
                self.ptr(),
                TFTP_READ_FILE,
                buf.as_mut_ptr().cast::<c_void>(),
                0,
                &raw mut size,
                &raw const blksize,
                &raw const ip,
                filename_z.as_ptr(),
                ptr::null(),
                0,
            )
        };
        if st.is_error() {
            return Err((st, size));
        }
        usize::try_from(size).map_err(|_| (Status::BAD_BUFFER_SIZE, size))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn extracts_siaddr_and_option54() {
        let mut pkt = [0u8; 300];
        pkt[20..24].copy_from_slice(&[10, 0, 2, 2]);
        assert_eq!(dhcp_server_ipv4(&pkt), Some([10, 0, 2, 2]));

        // Zero siaddr -> fall back to DHCP Option 54.
        pkt[20..24].fill(0);
        pkt[236..240].copy_from_slice(&[99, 130, 83, 99]);
        pkt[240..246].copy_from_slice(&[54, 4, 192, 168, 0, 10]);
        pkt[246] = 255;
        assert_eq!(dhcp_server_ipv4(&pkt), Some([192, 168, 0, 10]));
    }
}

//! ACPI `_CRS` Resource Template decoder (ACPI 6.5 §6.4).

use alloc::string::String;
use alloc::vec::Vec;

/// A decoded resource from an ACPI `_CRS` buffer.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CrsResource {
    Mmio {
        base: u64,
        len: u64,
        writable: bool,
    },
    Io {
        base: u16,
        len: u16,
    },
    Irq {
        gsi: u32,
        level: bool,
        active_low: bool,
        shared: bool,
    },
    BusRange {
        min: u16,
        max: u16,
    },
    Gpio {
        resource_source: String,
        pins: Vec<u16>,
    },
    SerialBus {
        resource_source: String,
    },
}

fn u16_le(b: &[u8], o: usize) -> Option<u16> {
    Some(u16::from_le_bytes(b.get(o..o + 2)?.try_into().ok()?))
}

fn u32_le(b: &[u8], o: usize) -> Option<u32> {
    Some(u32::from_le_bytes(b.get(o..o + 4)?.try_into().ok()?))
}

fn u64_le(b: &[u8], o: usize) -> Option<u64> {
    Some(u64::from_le_bytes(b.get(o..o + 8)?.try_into().ok()?))
}

fn cstr_at(b: &[u8], o: usize) -> String {
    let slice = b.get(o..).unwrap_or(&[]);
    let end = slice.iter().position(|&c| c == 0).unwrap_or(slice.len());
    String::from_utf8_lossy(&slice[..end]).into_owned()
}

/// Decodes an ACPI `_CRS` `ResourceTemplate` byte buffer into [`CrsResource`]s.
/// Unknown descriptors are safely skipped; malformed/truncated descriptors
/// stop parsing cleanly without panicking.
#[must_use]
#[allow(clippy::too_many_lines)]
pub fn parse_crs(buf: &[u8]) -> Vec<CrsResource> {
    let mut out = Vec::new();
    let mut pos = 0usize;

    while pos < buf.len() {
        let tag = buf[pos];
        if tag & 0x80 == 0 {
            // Small resource descriptor.
            let name = (tag >> 3) & 0x0f;
            let len = usize::from(tag & 0x07);
            let Some(body) = buf.get(pos + 1..pos + 1 + len) else {
                break;
            };
            pos += 1 + len;
            match name {
                0x0f => break, // EndTag
                0x04 if len >= 2 => {
                    // IRQ descriptor
                    let mask = u16_le(body, 0).unwrap_or(0);
                    let flags = body.get(2).copied().unwrap_or(0x01);
                    let level = flags & 1 == 0;
                    let active_low = flags & 0x08 != 0;
                    let shared = flags & 0x10 != 0;
                    for bit in 0..16u32 {
                        if mask & (1u16 << bit) != 0 {
                            out.push(CrsResource::Irq {
                                gsi: bit,
                                level,
                                active_low,
                                shared,
                            });
                        }
                    }
                }
                0x08 if len >= 7 => {
                    // I/O Port descriptor
                    let base = u16_le(body, 1).unwrap_or(0);
                    let range_len = u16::from(body[6]);
                    if range_len > 0 {
                        out.push(CrsResource::Io { base, len: range_len });
                    }
                }
                0x09 if len >= 3 => {
                    // Fixed I/O Port descriptor
                    let base = u16_le(body, 0).unwrap_or(0);
                    let range_len = u16::from(body[2]);
                    if range_len > 0 {
                        out.push(CrsResource::Io { base, len: range_len });
                    }
                }
                _ => {}
            }
        } else {
            // Large resource descriptor.
            let Some(len) = u16_le(buf, pos + 1).map(usize::from) else {
                break;
            };
            let Some(body) = buf.get(pos + 3..pos + 3 + len) else {
                break;
            };
            pos += 3 + len;
            match tag {
                0x81 if len >= 9 => {
                    // 24-bit Memory Range
                    let writable = body[0] & 1 != 0;
                    let base = u64::from(u16_le(body, 1).unwrap_or(0)) << 8;
                    let rlen = u64::from(u16_le(body, 7).unwrap_or(0)) << 8;
                    if rlen > 0 {
                        out.push(CrsResource::Mmio {
                            base,
                            len: rlen,
                            writable,
                        });
                    }
                }
                0x85 if len >= 17 => {
                    // 32-bit Memory Range
                    let writable = body[0] & 1 != 0;
                    let base = u64::from(u32_le(body, 1).unwrap_or(0));
                    let rlen = u64::from(u32_le(body, 13).unwrap_or(0));
                    if rlen > 0 {
                        out.push(CrsResource::Mmio {
                            base,
                            len: rlen,
                            writable,
                        });
                    }
                }
                0x86 if len >= 9 => {
                    // 32-bit Fixed Memory Range
                    let writable = body[0] & 1 != 0;
                    let base = u64::from(u32_le(body, 1).unwrap_or(0));
                    let rlen = u64::from(u32_le(body, 5).unwrap_or(0));
                    if rlen > 0 {
                        out.push(CrsResource::Mmio {
                            base,
                            len: rlen,
                            writable,
                        });
                    }
                }
                0x87 if len >= 23 => {
                    // DWord Address Space
                    let rtype = body[0];
                    let tflags = body[2];
                    let min = u64::from(u32_le(body, 7).unwrap_or(0));
                    let max = u64::from(u32_le(body, 11).unwrap_or(0));
                    let rlen = u64::from(u32_le(body, 19).unwrap_or(0));
                    push_addr_space(&mut out, rtype, tflags, min, max, rlen);
                }
                0x88 if len >= 13 => {
                    // Word Address Space
                    let rtype = body[0];
                    let tflags = body[2];
                    let min = u64::from(u16_le(body, 5).unwrap_or(0));
                    let max = u64::from(u16_le(body, 7).unwrap_or(0));
                    let rlen = u64::from(u16_le(body, 11).unwrap_or(0));
                    push_addr_space(&mut out, rtype, tflags, min, max, rlen);
                }
                0x8a if len >= 43 => {
                    // QWord Address Space
                    let rtype = body[0];
                    let tflags = body[2];
                    let min = u64_le(body, 11).unwrap_or(0);
                    let max = u64_le(body, 19).unwrap_or(0);
                    let rlen = u64_le(body, 35).unwrap_or(0);
                    push_addr_space(&mut out, rtype, tflags, min, max, rlen);
                }
                0x89 if len >= 6 => {
                    // Extended Interrupt descriptor
                    let flags = body[0];
                    let level = flags & 0x02 == 0;
                    let active_low = flags & 0x04 != 0;
                    let shared = flags & 0x08 != 0;
                    let count = usize::from(body[1]);
                    for i in 0..count {
                        if let Some(gsi) = u32_le(body, 2 + i * 4) {
                            out.push(CrsResource::Irq {
                                gsi,
                                level,
                                active_low,
                                shared,
                            });
                        }
                    }
                }
                0x8c if len >= 20 => {
                    // GPIO Connection descriptor (ACPI 6.5 §6.4.3.8.1)
                    let pin_off = usize::from(u16_le(body, 11).unwrap_or(0)).saturating_sub(3);
                    let res_off = usize::from(u16_le(body, 14).unwrap_or(0)).saturating_sub(3);
                    let mut pins = Vec::new();
                    if pin_off < res_off && res_off <= body.len() {
                        let mut p = pin_off;
                        while p + 2 <= res_off {
                            if let Some(pin) = u16_le(body, p) {
                                pins.push(pin);
                            }
                            p += 2;
                        }
                    }
                    let resource_source = if res_off < body.len() {
                        cstr_at(body, res_off)
                    } else {
                        String::new()
                    };
                    out.push(CrsResource::Gpio { resource_source, pins });
                }
                0x8e if len >= 11 => {
                    // Generic Serial Bus (I2C/SPI/UART)
                    let type_data_len = usize::from(u16_le(body, 7).unwrap_or(0));
                    let res_off = 9 + type_data_len;
                    let resource_source = if res_off < body.len() {
                        cstr_at(body, res_off)
                    } else {
                        String::new()
                    };
                    out.push(CrsResource::SerialBus { resource_source });
                }
                _ => {}
            }
        }
    }
    out
}

fn push_addr_space(out: &mut Vec<CrsResource>, rtype: u8, tflags: u8, min: u64, max: u64, rlen: u64) {
    let eff_len = if rlen > 0 {
        rlen
    } else if max >= min {
        max.saturating_sub(min).saturating_add(1)
    } else {
        0
    };
    match rtype {
        0 if eff_len > 0 => {
            out.push(CrsResource::Mmio {
                base: min,
                len: eff_len,
                writable: tflags & 1 != 0,
            });
        }
        1 if eff_len > 0 => {
            if let (Ok(base), Ok(len)) = (u16::try_from(min), u16::try_from(eff_len)) {
                out.push(CrsResource::Io { base, len });
            }
        }
        2 => {
            if let (Ok(bmin), Ok(bmax)) = (u16::try_from(min), u16::try_from(max)) {
                out.push(CrsResource::BusRange { min: bmin, max: bmax });
            }
        }
        _ => {}
    }
}

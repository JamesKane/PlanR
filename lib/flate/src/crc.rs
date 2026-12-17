//! IEEE 802.3 CRC-32 (RFC 1952 / GZIP) and Adler-32 (RFC 1950 / ZLIB).

/// Reflected IEEE 802.3 CRC-32 polynomial (`GZCRCPOLY`).
pub const CRC32_POLY: u32 = 0xedb8_8320;

const fn make_crc_table() -> [u32; 256] {
    let mut tab = [0u32; 256];
    let mut i = 0usize;
    while i < 256 {
        #[allow(clippy::cast_possible_truncation)] // i < 256
        let mut c = i as u32;
        let mut k = 0;
        while k < 8 {
            if c & 1 != 0 {
                c = CRC32_POLY ^ (c >> 1);
            } else {
                c >>= 1;
            }
            k += 1;
        }
        tab[i] = c;
        i += 1;
    }
    tab
}

static CRC_TABLE: [u32; 256] = make_crc_table();

/// Updates a running CRC-32 with `data`. Pass `0` for the initial `crc`.
#[must_use]
pub fn crc32(crc: u32, data: &[u8]) -> u32 {
    let mut c = !crc;
    for &b in data {
        c = CRC_TABLE[((c ^ u32::from(b)) & 0xff) as usize] ^ (c >> 8);
    }
    !c
}

/// Updates a running Adler-32 checksum with `data`. Pass `1` for the initial
/// value.
#[must_use]
pub fn adler32(adler: u32, data: &[u8]) -> u32 {
    const MOD: u32 = 65521;
    let mut s1 = adler & 0xffff;
    let mut s2 = (adler >> 16) & 0xffff;
    for chunk in data.chunks(5552) {
        for &b in chunk {
            s1 += u32::from(b);
            s2 += s1;
        }
        s1 %= MOD;
        s2 %= MOD;
    }
    (s2 << 16) | s1
}

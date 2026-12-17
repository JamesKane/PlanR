//! MetroHash64-1 (`seed = 0x6765`), byte-for-byte identical to 9front's
//! `gefs/hash.c`.

use crate::format::BLKSZ;

/// Seed used by 9front's `gefs` (`"ge"` in ASCII).
pub const HASH_SEED: u32 = 0x6765;

/// `metrohash64_1` matching 9front `sys/src/cmd/gefs/hash.c`.
#[must_use]
pub fn metrohash64_1(data: &[u8], seed: u32) -> u64 {
    const K0: u64 = 0xC83A_91E1;
    const K1: u64 = 0x8648_DBDB;
    const K2: u64 = 0x7BDE_C03B;
    const K3: u64 = 0x2F58_70A5;

    let read_u64 = |b: &[u8]| u64::from_le_bytes([b[0], b[1], b[2], b[3], b[4], b[5], b[6], b[7]]);
    let read_u32 = |b: &[u8]| u64::from(u32::from_le_bytes([b[0], b[1], b[2], b[3]]));
    let read_u16 = |b: &[u8]| u64::from(u16::from_le_bytes([b[0], b[1]]));

    let len = data.len();
    let mut hash = (u64::from(seed).wrapping_add(K2).wrapping_mul(K0)).wrapping_add(len as u64);
    let mut p = 0usize;

    if len >= 32 {
        let mut v0 = hash;
        let mut v1 = hash;
        let mut v2 = hash;
        let mut v3 = hash;

        while p + 32 <= len {
            v0 = v0.wrapping_add(read_u64(&data[p..]).wrapping_mul(K0));
            v0 = v0.rotate_right(29).wrapping_add(v2);
            p += 8;

            v1 = v1.wrapping_add(read_u64(&data[p..]).wrapping_mul(K1));
            v1 = v1.rotate_right(29).wrapping_add(v3);
            p += 8;

            v2 = v2.wrapping_add(read_u64(&data[p..]).wrapping_mul(K2));
            v2 = v2.rotate_right(29).wrapping_add(v0);
            p += 8;

            v3 = v3.wrapping_add(read_u64(&data[p..]).wrapping_mul(K3));
            v3 = v3.rotate_right(29).wrapping_add(v1);
            p += 8;
        }

        let t = v0.wrapping_add(v3).wrapping_mul(K0).wrapping_add(v1);
        v2 ^= t.rotate_right(33).wrapping_mul(K1);
        let t = v1.wrapping_add(v2).wrapping_mul(K1).wrapping_add(v0);
        v3 ^= t.rotate_right(33).wrapping_mul(K0);
        let t = v0.wrapping_add(v2).wrapping_mul(K0).wrapping_add(v3);
        v0 ^= t.rotate_right(33).wrapping_mul(K1);
        let t = v1.wrapping_add(v3).wrapping_mul(K1).wrapping_add(v2);
        v1 ^= t.rotate_right(33).wrapping_mul(K0);
        hash = hash.wrapping_add(v0 ^ v1);
    }

    if len - p >= 16 {
        let mut v0 = hash.wrapping_add(read_u64(&data[p..]).wrapping_mul(K0));
        p += 8;
        v0 = v0.rotate_right(33).wrapping_mul(K1);
        let mut v1 = hash.wrapping_add(read_u64(&data[p..]).wrapping_mul(K1));
        p += 8;
        v1 = v1.rotate_right(33).wrapping_mul(K2);
        let t = v0.wrapping_mul(K0);
        v0 ^= t.rotate_right(35).wrapping_add(v1);
        let t = v1.wrapping_mul(K3);
        v1 ^= t.rotate_right(35).wrapping_add(v0);
        hash = hash.wrapping_add(v1);
    }

    if len - p >= 8 {
        hash = hash.wrapping_add(read_u64(&data[p..]).wrapping_mul(K3));
        p += 8;
        hash ^= hash.rotate_right(33).wrapping_mul(K1);
    }

    if len - p >= 4 {
        hash = hash.wrapping_add(read_u32(&data[p..]).wrapping_mul(K3));
        p += 4;
        hash ^= hash.rotate_right(15).wrapping_mul(K1);
    }

    if len - p >= 2 {
        hash = hash.wrapping_add(read_u16(&data[p..]).wrapping_mul(K3));
        p += 2;
        hash ^= hash.rotate_right(13).wrapping_mul(K1);
    }

    if len - p >= 1 {
        hash = hash.wrapping_add(u64::from(data[p]).wrapping_mul(K3));
        hash ^= hash.rotate_right(25).wrapping_mul(K1);
    }

    hash ^= hash.rotate_right(33);
    hash = hash.wrapping_mul(K0);
    hash ^= hash.rotate_right(33);
    hash
}

/// Hashes an arbitrary byte slice with `gefs`'s seed `0x6765`.
#[must_use]
pub fn bufhash(data: &[u8]) -> u64 {
    metrohash64_1(data, HASH_SEED)
}

/// Hashes a full 16 KiB `gefs` block.
#[must_use]
pub fn blkhash(blk: &[u8; BLKSZ]) -> u64 {
    metrohash64_1(blk, HASH_SEED)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ninefront_metrohash64_1_vectors() {
        // Verified directly against 9front's sys/src/cmd/gefs/hash.c (metrohash64_1).
        assert_eq!(metrohash64_1(b"", 0), 0xb9b6_1f89_292d_08a3);
        assert_eq!(
            metrohash64_1(b"012345678901234567890123456789012345678901234567890123456789012", 0),
            0x400e_735c_4f04_8f65
        );
        assert_eq!(bufhash(b"gefs9.00"), 0x11ce_dcf1_fa18_3ad0);
    }
}

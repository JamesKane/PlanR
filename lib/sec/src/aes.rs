//! Constant-time AES-128 and AES-256 block cipher (FIPS 197).
//!
//! Computes the AES `SubBytes` S-box algebraically in `GF(2^8)` (zero secret-
//! indexed lookup tables) so encryption is immune to cache-timing attacks.

use crate::ct::zeroize;

/// Constant-time multiplication in `GF(2^8)` modulo `x^8 + x^4 + x^3 + x + 1` (`0x11b`).
#[inline]
const fn gf_mul(mut a: u8, mut b: u8) -> u8 {
    let mut p = 0u8;
    let mut i = 0;
    while i < 8 {
        let mask = 0u8.wrapping_sub(b & 1);
        p ^= a & mask;
        let hi = 0u8.wrapping_sub(a >> 7);
        a = (a << 1) ^ (0x1b & hi);
        b >>= 1;
        i += 1;
    }
    p
}

/// Constant-time `x * 2` in `GF(2^8)`.
#[inline]
const fn xtime(a: u8) -> u8 {
    let hi = 0u8.wrapping_sub(a >> 7);
    (a << 1) ^ (0x1b & hi)
}

/// Constant-time AES S-box: multiplicative inverse in `GF(2^8)` via `x^254`
/// followed by the FIPS 197 affine transformation.
#[inline]
const fn sbox(x: u8) -> u8 {
    // x^254 = x^2 * x^4 * x^8 * x^16 * x^32 * x^64 * x^128
    let x2 = gf_mul(x, x);
    let x3 = gf_mul(x2, x);
    let x6 = gf_mul(x3, x3);
    let x12 = gf_mul(x6, x6);
    let x15 = gf_mul(x12, x3);
    let x30 = gf_mul(x15, x15);
    let x60 = gf_mul(x30, x30);
    let x120 = gf_mul(x60, x60);
    let x240 = gf_mul(x120, x120);
    let x252 = gf_mul(x240, x12);
    let inv = gf_mul(x252, x2);

    inv ^ inv.rotate_left(1) ^ inv.rotate_left(2) ^ inv.rotate_left(3) ^ inv.rotate_left(4) ^ 0x63
}

const RCON: [u8; 10] = [0x01, 0x02, 0x04, 0x08, 0x10, 0x20, 0x40, 0x80, 0x1b, 0x36];

#[inline]
const fn sub_word(w: u32) -> u32 {
    let b = w.to_be_bytes();
    u32::from_be_bytes([sbox(b[0]), sbox(b[1]), sbox(b[2]), sbox(b[3])])
}

fn encrypt_rounds(state: &mut [u8; 16], rk: &[[u8; 16]], rounds: usize) {
    // Initial AddRoundKey
    for (s, &k) in state.iter_mut().zip(&rk[0]) {
        *s ^= k;
    }

    for (r, round_key) in rk.iter().enumerate().take(rounds + 1).skip(1) {
        // SubBytes
        for b in state.iter_mut() {
            *b = sbox(*b);
        }
        // ShiftRows (column-major state)
        let s = *state;
        state[1] = s[5];
        state[5] = s[9];
        state[9] = s[13];
        state[13] = s[1];

        state[2] = s[10];
        state[10] = s[2];
        state[6] = s[14];
        state[14] = s[6];

        state[3] = s[15];
        state[15] = s[11];
        state[11] = s[7];
        state[7] = s[3];

        // MixColumns (omitted in final round)
        if r < rounds {
            for col in 0..4 {
                let i = col * 4;
                let a0 = state[i];
                let a1 = state[i + 1];
                let a2 = state[i + 2];
                let a3 = state[i + 3];
                let t = a0 ^ a1 ^ a2 ^ a3;
                state[i] ^= t ^ xtime(a0 ^ a1);
                state[i + 1] ^= t ^ xtime(a1 ^ a2);
                state[i + 2] ^= t ^ xtime(a2 ^ a3);
                state[i + 3] ^= t ^ xtime(a3 ^ a0);
            }
        }

        // AddRoundKey
        for (sb, &kb) in state.iter_mut().zip(round_key) {
            *sb ^= kb;
        }
    }
}

/// Expanded AES-128 key schedule (scrubbed on drop).
#[derive(Clone)]
pub struct Aes128 {
    rk: [[u8; 16]; 11],
}

impl core::fmt::Debug for Aes128 {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.write_str("Aes128([REDACTED])")
    }
}

impl Drop for Aes128 {
    fn drop(&mut self) {
        for r in &mut self.rk {
            zeroize(r);
        }
    }
}

impl Aes128 {
    #[must_use]
    pub fn new(key: &[u8; 16]) -> Self {
        let mut w = [0u32; 44];
        for i in 0..4 {
            w[i] = u32::from_be_bytes([key[i * 4], key[i * 4 + 1], key[i * 4 + 2], key[i * 4 + 3]]);
        }
        for i in 4..44 {
            let mut temp = w[i - 1];
            if i % 4 == 0 {
                temp = sub_word(temp.rotate_left(8)) ^ (u32::from(RCON[i / 4 - 1]) << 24);
            }
            w[i] = w[i - 4] ^ temp;
        }
        let mut rk = [[0u8; 16]; 11];
        for r in 0..11 {
            for c in 0..4 {
                rk[r][c * 4..c * 4 + 4].copy_from_slice(&w[r * 4 + c].to_be_bytes());
            }
        }
        Self { rk }
    }

    pub fn encrypt_block(&self, block: &mut [u8; 16]) {
        encrypt_rounds(block, &self.rk, 10);
    }
}

/// Expanded AES-256 key schedule (scrubbed on drop).
#[derive(Clone)]
pub struct Aes256 {
    rk: [[u8; 16]; 15],
}

impl core::fmt::Debug for Aes256 {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.write_str("Aes256([REDACTED])")
    }
}

impl Drop for Aes256 {
    fn drop(&mut self) {
        for r in &mut self.rk {
            zeroize(r);
        }
    }
}

impl Aes256 {
    #[must_use]
    pub fn new(key: &[u8; 32]) -> Self {
        let mut w = [0u32; 60];
        for i in 0..8 {
            w[i] = u32::from_be_bytes([key[i * 4], key[i * 4 + 1], key[i * 4 + 2], key[i * 4 + 3]]);
        }
        for i in 8..60 {
            let mut temp = w[i - 1];
            if i % 8 == 0 {
                temp = sub_word(temp.rotate_left(8)) ^ (u32::from(RCON[i / 8 - 1]) << 24);
            } else if i % 8 == 4 {
                temp = sub_word(temp);
            }
            w[i] = w[i - 8] ^ temp;
        }
        let mut rk = [[0u8; 16]; 15];
        for r in 0..15 {
            for c in 0..4 {
                rk[r][c * 4..c * 4 + 4].copy_from_slice(&w[r * 4 + c].to_be_bytes());
            }
        }
        Self { rk }
    }

    pub fn encrypt_block(&self, block: &mut [u8; 16]) {
        encrypt_rounds(block, &self.rk, 14);
    }
}

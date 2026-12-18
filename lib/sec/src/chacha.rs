//! RFC 8439 `ChaCha20`, `Poly1305`, `ChaCha20-Poly1305` AEAD, and `ChaCha20Rng`.

use crate::ct::{ct_eq, zeroize};

const CONSTANTS: [u32; 4] = [0x6170_7865, 0x3320_646e, 0x7962_2d32, 0x6b20_6574];

#[inline]
#[allow(clippy::many_single_char_names)]
fn quarter_round(s: &mut [u32; 16], a: usize, b: usize, c: usize, d: usize) {
    s[a] = s[a].wrapping_add(s[b]);
    s[d] = (s[d] ^ s[a]).rotate_left(16);
    s[c] = s[c].wrapping_add(s[d]);
    s[b] = (s[b] ^ s[c]).rotate_left(12);
    s[a] = s[a].wrapping_add(s[b]);
    s[d] = (s[d] ^ s[a]).rotate_left(8);
    s[c] = s[c].wrapping_add(s[d]);
    s[b] = (s[b] ^ s[c]).rotate_left(7);
}

/// Computes one 64-byte RFC 8439 `ChaCha20` keystream block.
#[must_use]
pub fn chacha20_block(key: &[u8; 32], counter: u32, nonce: &[u8; 12]) -> [u8; 64] {
    let mut state = [0u32; 16];
    state[0..4].copy_from_slice(&CONSTANTS);
    for i in 0..8 {
        state[4 + i] = u32::from_le_bytes([key[i * 4], key[i * 4 + 1], key[i * 4 + 2], key[i * 4 + 3]]);
    }
    state[12] = counter;
    for i in 0..3 {
        state[13 + i] = u32::from_le_bytes([nonce[i * 4], nonce[i * 4 + 1], nonce[i * 4 + 2], nonce[i * 4 + 3]]);
    }

    let mut work = state;
    for _ in 0..10 {
        quarter_round(&mut work, 0, 4, 8, 12);
        quarter_round(&mut work, 1, 5, 9, 13);
        quarter_round(&mut work, 2, 6, 10, 14);
        quarter_round(&mut work, 3, 7, 11, 15);
        quarter_round(&mut work, 0, 5, 10, 15);
        quarter_round(&mut work, 1, 6, 11, 12);
        quarter_round(&mut work, 2, 7, 8, 13);
        quarter_round(&mut work, 3, 4, 9, 14);
    }

    let mut out = [0u8; 64];
    for i in 0..16 {
        let w = work[i].wrapping_add(state[i]).to_le_bytes();
        out[i * 4..i * 4 + 4].copy_from_slice(&w);
    }
    out
}

/// Applies `ChaCha20` XOR keystream to `buf` starting at `counter`.
pub fn chacha20_xor(key: &[u8; 32], mut counter: u32, nonce: &[u8; 12], buf: &mut [u8]) {
    for chunk in buf.chunks_mut(64) {
        let blk = chacha20_block(key, counter, nonce);
        for (b, &k) in chunk.iter_mut().zip(&blk) {
            *b ^= k;
        }
        counter = counter.wrapping_add(1);
    }
}

/// Constant-time RFC 8439 `Poly1305` MAC (radix-2^26 limb arithmetic).
#[derive(Clone)]
pub struct Poly1305 {
    r: [u32; 5],
    s: [u32; 4],
    h: [u32; 5],
    buf: [u8; 16],
    buf_len: usize,
}

impl core::fmt::Debug for Poly1305 {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.write_str("Poly1305([REDACTED])")
    }
}

impl Drop for Poly1305 {
    fn drop(&mut self) {
        self.r = [0; 5];
        self.s = [0; 4];
        self.h = [0; 5];
        zeroize(&mut self.buf);
    }
}

impl Poly1305 {
    #[must_use]
    pub fn new(key: &[u8; 32]) -> Self {
        let t0 = u32::from_le_bytes([key[0], key[1], key[2], key[3]]);
        let t1 = u32::from_le_bytes([key[4], key[5], key[6], key[7]]);
        let t2 = u32::from_le_bytes([key[8], key[9], key[10], key[11]]);
        let t3 = u32::from_le_bytes([key[12], key[13], key[14], key[15]]);

        // Clamp r according to RFC 8439 §2.5.
        let r0 = t0 & 0x03ff_ffff;
        let r1 = ((t0 >> 26) | (t1 << 6)) & 0x03ff_ff03;
        let r2 = ((t1 >> 20) | (t2 << 12)) & 0x03ff_c0ff;
        let r3 = ((t2 >> 14) | (t3 << 18)) & 0x03f0_3fff;
        let r4 = (t3 >> 8) & 0x000f_ffff;

        let s = [
            u32::from_le_bytes([key[16], key[17], key[18], key[19]]),
            u32::from_le_bytes([key[20], key[21], key[22], key[23]]),
            u32::from_le_bytes([key[24], key[25], key[26], key[27]]),
            u32::from_le_bytes([key[28], key[29], key[30], key[31]]),
        ];
        Self {
            r: [r0, r1, r2, r3, r4],
            s,
            h: [0; 5],
            buf: [0; 16],
            buf_len: 0,
        }
    }

    pub fn update(&mut self, mut data: &[u8]) {
        if self.buf_len > 0 {
            let take = (16 - self.buf_len).min(data.len());
            self.buf[self.buf_len..self.buf_len + take].copy_from_slice(&data[..take]);
            self.buf_len += take;
            data = &data[take..];
            if self.buf_len == 16 {
                let blk = self.buf;
                self.block(&blk, false);
                self.buf_len = 0;
            }
        }
        while data.len() >= 16 {
            let blk: &[u8; 16] = data[..16].try_into().expect("16 bytes");
            self.block(blk, false);
            data = &data[16..];
        }
        if !data.is_empty() {
            self.buf[..data.len()].copy_from_slice(data);
            self.buf_len = data.len();
        }
    }

    fn block(&mut self, blk: &[u8; 16], is_partial: bool) {
        let hibit = if is_partial { 0u32 } else { 1u32 << 24 };
        let t0 = u32::from_le_bytes([blk[0], blk[1], blk[2], blk[3]]);
        let t1 = u32::from_le_bytes([blk[4], blk[5], blk[6], blk[7]]);
        let t2 = u32::from_le_bytes([blk[8], blk[9], blk[10], blk[11]]);
        let t3 = u32::from_le_bytes([blk[12], blk[13], blk[14], blk[15]]);

        let h0 = u64::from(self.h[0] + (t0 & 0x03ff_ffff));
        let h1 = u64::from(self.h[1] + (((t0 >> 26) | (t1 << 6)) & 0x03ff_ffff));
        let h2 = u64::from(self.h[2] + (((t1 >> 20) | (t2 << 12)) & 0x03ff_ffff));
        let h3 = u64::from(self.h[3] + (((t2 >> 14) | (t3 << 18)) & 0x03ff_ffff));
        let h4 = u64::from(self.h[4] + (t3 >> 8) + hibit);

        let r0 = u64::from(self.r[0]);
        let r1 = u64::from(self.r[1]);
        let r2 = u64::from(self.r[2]);
        let r3 = u64::from(self.r[3]);
        let r4 = u64::from(self.r[4]);

        let s1 = r1 * 5;
        let s2 = r2 * 5;
        let s3 = r3 * 5;
        let s4 = r4 * 5;

        let d0 = h0 * r0 + h1 * s4 + h2 * s3 + h3 * s2 + h4 * s1;
        let mut d1 = h0 * r1 + h1 * r0 + h2 * s4 + h3 * s3 + h4 * s2;
        let mut d2 = h0 * r2 + h1 * r1 + h2 * r0 + h3 * s4 + h4 * s3;
        let mut d3 = h0 * r3 + h1 * r2 + h2 * r1 + h3 * r0 + h4 * s4;
        let mut d4 = h0 * r4 + h1 * r3 + h2 * r2 + h3 * r1 + h4 * r0;

        let mut c = d0 >> 26;
        #[allow(clippy::cast_possible_truncation)]
        let mut nh0 = (d0 as u32) & 0x03ff_ffff;
        d1 += c;
        c = d1 >> 26;
        #[allow(clippy::cast_possible_truncation)]
        let mut nh1 = (d1 as u32) & 0x03ff_ffff;
        d2 += c;
        c = d2 >> 26;
        #[allow(clippy::cast_possible_truncation)]
        let nh2 = (d2 as u32) & 0x03ff_ffff;
        d3 += c;
        c = d3 >> 26;
        #[allow(clippy::cast_possible_truncation)]
        let nh3 = (d3 as u32) & 0x03ff_ffff;
        d4 += c;
        c = d4 >> 26;
        #[allow(clippy::cast_possible_truncation)]
        let nh4 = (d4 as u32) & 0x03ff_ffff;
        #[allow(clippy::cast_possible_truncation)]
        {
            nh0 += (c as u32) * 5;
        }
        let c0 = nh0 >> 26;
        nh0 &= 0x03ff_ffff;
        nh1 += c0;

        self.h = [nh0, nh1, nh2, nh3, nh4];
    }

    #[must_use]
    pub fn finalize(mut self) -> [u8; 16] {
        if self.buf_len > 0 {
            let mut blk = [0u8; 16];
            blk[..self.buf_len].copy_from_slice(&self.buf[..self.buf_len]);
            blk[self.buf_len] = 1;
            self.block(&blk, true);
        }

        // Full carry chain.
        let mut h0 = self.h[0];
        let mut h1 = self.h[1];
        let mut h2 = self.h[2];
        let mut h3 = self.h[3];
        let mut h4 = self.h[4];

        let mut c = h1 >> 26;
        h1 &= 0x03ff_ffff;
        h2 += c;
        c = h2 >> 26;
        h2 &= 0x03ff_ffff;
        h3 += c;
        c = h3 >> 26;
        h3 &= 0x03ff_ffff;
        h4 += c;
        c = h4 >> 26;
        h4 &= 0x03ff_ffff;
        h0 += c * 5;
        c = h0 >> 26;
        h0 &= 0x03ff_ffff;
        h1 += c;

        // Compute h + (-p) = h + 5 - 2^130 in constant time.
        let mut g0 = h0.wrapping_add(5);
        c = g0 >> 26;
        g0 &= 0x03ff_ffff;
        let mut g1 = h1.wrapping_add(c);
        c = g1 >> 26;
        g1 &= 0x03ff_ffff;
        let mut g2 = h2.wrapping_add(c);
        c = g2 >> 26;
        g2 &= 0x03ff_ffff;
        let mut g3 = h3.wrapping_add(c);
        c = g3 >> 26;
        g3 &= 0x03ff_ffff;
        let g4 = h4.wrapping_add(c).wrapping_sub(1 << 26);

        let mask = (g4 >> 31).wrapping_sub(1);
        h0 = (h0 & !mask) | (g0 & mask);
        h1 = (h1 & !mask) | (g1 & mask);
        h2 = (h2 & !mask) | (g2 & mask);
        h3 = (h3 & !mask) | (g3 & mask);
        h4 = (h4 & !mask) | (g4 & mask);

        let f0 = u64::from(h0 | (h1 << 26)) + u64::from(self.s[0]);
        let f1 = u64::from((h1 >> 6) | (h2 << 20)) + u64::from(self.s[1]) + (f0 >> 32);
        let f2 = u64::from((h2 >> 12) | (h3 << 14)) + u64::from(self.s[2]) + (f1 >> 32);
        let f3 = u64::from((h3 >> 18) | (h4 << 8)) + u64::from(self.s[3]) + (f2 >> 32);

        let mut tag = [0u8; 16];
        #[allow(clippy::cast_possible_truncation)]
        {
            tag[0..4].copy_from_slice(&(f0 as u32).to_le_bytes());
            tag[4..8].copy_from_slice(&(f1 as u32).to_le_bytes());
            tag[8..12].copy_from_slice(&(f2 as u32).to_le_bytes());
            tag[12..16].copy_from_slice(&(f3 as u32).to_le_bytes());
        }
        tag
    }
}

/// RFC 8439 `ChaCha20-Poly1305` AEAD (256-bit key, 96-bit nonce, 128-bit tag).
#[derive(Clone)]
pub struct ChaCha20Poly1305 {
    key: [u8; 32],
}

impl core::fmt::Debug for ChaCha20Poly1305 {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.write_str("ChaCha20Poly1305([REDACTED])")
    }
}

impl Drop for ChaCha20Poly1305 {
    fn drop(&mut self) {
        zeroize(&mut self.key);
    }
}

impl ChaCha20Poly1305 {
    #[must_use]
    pub const fn new(key: &[u8; 32]) -> Self {
        Self { key: *key }
    }

    fn compute_tag(&self, nonce: &[u8; 12], aad: &[u8], ct: &[u8]) -> [u8; 16] {
        let mut otk_blk = chacha20_block(&self.key, 0, nonce);
        let otk: [u8; 32] = otk_blk[..32].try_into().expect("32 bytes");
        zeroize(&mut otk_blk);

        let mut poly = Poly1305::new(&otk);
        let pad = [0u8; 16];
        poly.update(aad);
        if !aad.len().is_multiple_of(16) {
            poly.update(&pad[..16 - (aad.len() % 16)]);
        }
        poly.update(ct);
        if !ct.len().is_multiple_of(16) {
            poly.update(&pad[..16 - (ct.len() % 16)]);
        }
        poly.update(&(aad.len() as u64).to_le_bytes());
        poly.update(&(ct.len() as u64).to_le_bytes());
        poly.finalize()
    }

    /// Encrypts `buf` in place and returns the 16-byte authentication tag.
    #[must_use]
    pub fn encrypt_in_place(&self, nonce: &[u8; 12], aad: &[u8], buf: &mut [u8]) -> [u8; 16] {
        chacha20_xor(&self.key, 1, nonce, buf);
        self.compute_tag(nonce, aad, buf)
    }

    /// Verifies `tag` in constant time and decrypts `buf` in place.
    #[must_use]
    pub fn decrypt_in_place(&self, nonce: &[u8; 12], aad: &[u8], buf: &mut [u8], tag: &[u8; 16]) -> bool {
        let expected = self.compute_tag(nonce, aad, buf);
        if !ct_eq(&expected, tag) {
            return false;
        }
        chacha20_xor(&self.key, 1, nonce, buf);
        true
    }
}

/// Fast-key-erasure `ChaCha20` CSPRNG for user space and host tests.
#[derive(Clone)]
pub struct ChaCha20Rng {
    key: [u8; 32],
    nonce_ctr: u64,
}

impl core::fmt::Debug for ChaCha20Rng {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.write_str("ChaCha20Rng([REDACTED])")
    }
}

impl Drop for ChaCha20Rng {
    fn drop(&mut self) {
        zeroize(&mut self.key);
    }
}

impl ChaCha20Rng {
    #[must_use]
    pub const fn from_seed(seed: [u8; 32]) -> Self {
        Self {
            key: seed,
            nonce_ctr: 0,
        }
    }

    pub fn fill_bytes(&mut self, out: &mut [u8]) {
        self.nonce_ctr = self.nonce_ctr.wrapping_add(1);
        let mut nonce = [0u8; 12];
        nonce[..8].copy_from_slice(&self.nonce_ctr.to_le_bytes());
        let next_key = chacha20_block(&self.key, 0, &nonce);
        let mut ctr = 1u32;
        for chunk in out.chunks_mut(64) {
            let blk = chacha20_block(&self.key, ctr, &nonce);
            chunk.copy_from_slice(&blk[..chunk.len()]);
            ctr = ctr.wrapping_add(1);
        }
        self.key.copy_from_slice(&next_key[..32]);
    }
}

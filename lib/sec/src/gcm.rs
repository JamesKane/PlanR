//! Constant-time AES-128-GCM and AES-256-GCM AEAD (NIST SP 800-38D).

use crate::aes::{Aes128, Aes256};
use crate::ct::{ct_eq, zeroize};

/// Constant-time multiplication in `GF(2^128)` with GCM polynomial `x^128 + x^7 + x^2 + x + 1`.
fn ghash_mul(x: u128, y: u128) -> u128 {
    let mut z = 0u128;
    let mut v = y;
    for i in 0..128 {
        let bit = (x >> (127 - i)) & 1;
        let mask = 0u128.wrapping_sub(bit);
        z ^= v & mask;
        let lsb = v & 1;
        let red_mask = 0u128.wrapping_sub(lsb);
        v = (v >> 1) ^ ((0xe1u128 << 120) & red_mask);
    }
    z
}

fn ghash(h: u128, aad: &[u8], ct: &[u8]) -> [u8; 16] {
    let mut y = 0u128;
    let mut absorb = |data: &[u8]| {
        for chunk in data.chunks(16) {
            let mut blk = [0u8; 16];
            blk[..chunk.len()].copy_from_slice(chunk);
            y = ghash_mul(y ^ u128::from_be_bytes(blk), h);
        }
    };
    absorb(aad);
    absorb(ct);

    let mut len_blk = [0u8; 16];
    let aad_bits = (aad.len() as u64).wrapping_mul(8);
    let ct_bits = (ct.len() as u64).wrapping_mul(8);
    len_blk[0..8].copy_from_slice(&aad_bits.to_be_bytes());
    len_blk[8..16].copy_from_slice(&ct_bits.to_be_bytes());
    y = ghash_mul(y ^ u128::from_be_bytes(len_blk), h);
    y.to_be_bytes()
}

fn gctr<F: Fn(&mut [u8; 16])>(enc: F, nonce: &[u8; 12], buf: &mut [u8]) {
    let mut ctr = [0u8; 16];
    ctr[..12].copy_from_slice(nonce);
    let mut n = 2u32;
    for chunk in buf.chunks_mut(16) {
        ctr[12..16].copy_from_slice(&n.to_be_bytes());
        let mut ks = ctr;
        enc(&mut ks);
        for (b, &k) in chunk.iter_mut().zip(&ks) {
            *b ^= k;
        }
        n = n.wrapping_add(1);
    }
}

fn compute_tag<F: Fn(&mut [u8; 16])>(enc: F, h: u128, nonce: &[u8; 12], aad: &[u8], ct: &[u8]) -> [u8; 16] {
    let mut j0 = [0u8; 16];
    j0[..12].copy_from_slice(nonce);
    j0[15] = 1;
    let mut s = ghash(h, aad, ct);
    enc(&mut j0);
    for (sb, &jb) in s.iter_mut().zip(&j0) {
        *sb ^= jb;
    }
    s
}

/// AES-128-GCM AEAD (96-bit nonce, 128-bit authentication tag).
#[derive(Debug, Clone)]
pub struct Aes128Gcm {
    aes: Aes128,
    h: u128,
}

impl Drop for Aes128Gcm {
    fn drop(&mut self) {
        let mut z = self.h.to_ne_bytes();
        zeroize(&mut z);
        self.h = 0;
    }
}

impl Aes128Gcm {
    #[must_use]
    pub fn new(key: &[u8; 16]) -> Self {
        let aes = Aes128::new(key);
        let mut h_blk = [0u8; 16];
        aes.encrypt_block(&mut h_blk);
        Self {
            aes,
            h: u128::from_be_bytes(h_blk),
        }
    }

    /// Encrypts `buf` in place and returns the 16-byte authentication tag.
    #[must_use]
    pub fn encrypt_in_place(&self, nonce: &[u8; 12], aad: &[u8], buf: &mut [u8]) -> [u8; 16] {
        gctr(|b| self.aes.encrypt_block(b), nonce, buf);
        compute_tag(|b| self.aes.encrypt_block(b), self.h, nonce, aad, buf)
    }

    /// Verifies `tag` in constant time and decrypts `buf` in place.
    /// On authentication failure, `buf` is left untouched and `false` is returned.
    #[must_use]
    pub fn decrypt_in_place(&self, nonce: &[u8; 12], aad: &[u8], buf: &mut [u8], tag: &[u8; 16]) -> bool {
        let expected = compute_tag(|b| self.aes.encrypt_block(b), self.h, nonce, aad, buf);
        if !ct_eq(&expected, tag) {
            return false;
        }
        gctr(|b| self.aes.encrypt_block(b), nonce, buf);
        true
    }
}

/// AES-256-GCM AEAD (96-bit nonce, 128-bit authentication tag).
#[derive(Debug, Clone)]
pub struct Aes256Gcm {
    aes: Aes256,
    h: u128,
}

impl Drop for Aes256Gcm {
    fn drop(&mut self) {
        let mut z = self.h.to_ne_bytes();
        zeroize(&mut z);
        self.h = 0;
    }
}

impl Aes256Gcm {
    #[must_use]
    pub fn new(key: &[u8; 32]) -> Self {
        let aes = Aes256::new(key);
        let mut h_blk = [0u8; 16];
        aes.encrypt_block(&mut h_blk);
        Self {
            aes,
            h: u128::from_be_bytes(h_blk),
        }
    }

    /// Encrypts `buf` in place and returns the 16-byte authentication tag.
    #[must_use]
    pub fn encrypt_in_place(&self, nonce: &[u8; 12], aad: &[u8], buf: &mut [u8]) -> [u8; 16] {
        gctr(|b| self.aes.encrypt_block(b), nonce, buf);
        compute_tag(|b| self.aes.encrypt_block(b), self.h, nonce, aad, buf)
    }

    /// Verifies `tag` in constant time and decrypts `buf` in place.
    #[must_use]
    pub fn decrypt_in_place(&self, nonce: &[u8; 12], aad: &[u8], buf: &mut [u8], tag: &[u8; 16]) -> bool {
        let expected = compute_tag(|b| self.aes.encrypt_block(b), self.h, nonce, aad, buf);
        if !ct_eq(&expected, tag) {
            return false;
        }
        gctr(|b| self.aes.encrypt_block(b), nonce, buf);
        true
    }
}

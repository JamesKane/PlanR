//! HMAC (RFC 2104), HKDF (RFC 5869), and PBKDF2 (RFC 2898) over SHA-2.

use crate::ct::zeroize;
use crate::sha2::{Sha256, Sha384, Sha512, sha256, sha384, sha512};

/// Incremental HMAC-SHA256.
#[derive(Debug, Clone)]
pub struct HmacSha256 {
    inner: Sha256,
    outer_key: [u8; 64],
}

impl HmacSha256 {
    #[must_use]
    pub fn new(key: &[u8]) -> Self {
        let mut block = [0u8; 64];
        if key.len() > 64 {
            block[..32].copy_from_slice(&sha256(key));
        } else {
            block[..key.len()].copy_from_slice(key);
        }
        let mut ipad = [0u8; 64];
        let mut opad = [0u8; 64];
        for i in 0..64 {
            ipad[i] = block[i] ^ 0x36;
            opad[i] = block[i] ^ 0x5c;
        }
        zeroize(&mut block);
        let mut inner = Sha256::new();
        inner.update(&ipad);
        zeroize(&mut ipad);
        Self { inner, outer_key: opad }
    }

    pub fn update(&mut self, data: &[u8]) {
        self.inner.update(data);
    }

    #[must_use]
    pub fn finalize(mut self) -> [u8; 32] {
        let inner_hash = self.inner.finalize();
        let mut outer = Sha256::new();
        outer.update(&self.outer_key);
        outer.update(&inner_hash);
        zeroize(&mut self.outer_key);
        outer.finalize()
    }
}

/// One-shot HMAC-SHA256.
#[must_use]
pub fn hmac_sha256(key: &[u8], data: &[u8]) -> [u8; 32] {
    let mut m = HmacSha256::new(key);
    m.update(data);
    m.finalize()
}

/// Incremental HMAC-SHA384.
#[derive(Debug, Clone)]
pub struct HmacSha384 {
    inner: Sha384,
    outer_key: [u8; 128],
}

impl HmacSha384 {
    #[must_use]
    pub fn new(key: &[u8]) -> Self {
        let mut block = [0u8; 128];
        if key.len() > 128 {
            block[..48].copy_from_slice(&sha384(key));
        } else {
            block[..key.len()].copy_from_slice(key);
        }
        let mut ipad = [0u8; 128];
        let mut opad = [0u8; 128];
        for i in 0..128 {
            ipad[i] = block[i] ^ 0x36;
            opad[i] = block[i] ^ 0x5c;
        }
        zeroize(&mut block);
        let mut inner = Sha384::new();
        inner.update(&ipad);
        zeroize(&mut ipad);
        Self { inner, outer_key: opad }
    }

    pub fn update(&mut self, data: &[u8]) {
        self.inner.update(data);
    }

    #[must_use]
    pub fn finalize(mut self) -> [u8; 48] {
        let inner_hash = self.inner.finalize();
        let mut outer = Sha384::new();
        outer.update(&self.outer_key);
        outer.update(&inner_hash);
        zeroize(&mut self.outer_key);
        outer.finalize()
    }
}

/// One-shot HMAC-SHA384.
#[must_use]
pub fn hmac_sha384(key: &[u8], data: &[u8]) -> [u8; 48] {
    let mut m = HmacSha384::new(key);
    m.update(data);
    m.finalize()
}

/// One-shot HMAC-SHA512.
#[must_use]
pub fn hmac_sha512(key: &[u8], data: &[u8]) -> [u8; 64] {
    let mut block = [0u8; 128];
    if key.len() > 128 {
        block[..64].copy_from_slice(&sha512(key));
    } else {
        block[..key.len()].copy_from_slice(key);
    }
    let mut ipad = [0u8; 128];
    let mut opad = [0u8; 128];
    for i in 0..128 {
        ipad[i] = block[i] ^ 0x36;
        opad[i] = block[i] ^ 0x5c;
    }
    zeroize(&mut block);
    let mut inner = Sha512::new();
    inner.update(&ipad);
    inner.update(data);
    let ih = inner.finalize();
    zeroize(&mut ipad);
    let mut outer = Sha512::new();
    outer.update(&opad);
    outer.update(&ih);
    zeroize(&mut opad);
    outer.finalize()
}

/// RFC 5869 HKDF-Extract with SHA-256.
#[must_use]
pub fn hkdf_extract_sha256(salt: &[u8], ikm: &[u8]) -> [u8; 32] {
    let zero_salt = [0u8; 32];
    let salt = if salt.is_empty() { &zero_salt } else { salt };
    hmac_sha256(salt, ikm)
}

/// RFC 5869 HKDF-Expand with SHA-256 (max output 255 * 32 = 8160 bytes).
pub fn hkdf_expand_sha256(prk: &[u8; 32], info: &[u8], okm: &mut [u8]) -> bool {
    if okm.len() > 255 * 32 {
        return false;
    }
    let mut prev = [0u8; 32];
    let mut has_prev = false;
    let mut ctr = 1u8;
    for chunk in okm.chunks_mut(32) {
        let mut h = HmacSha256::new(prk);
        if has_prev {
            h.update(&prev);
        }
        h.update(info);
        h.update(&[ctr]);
        prev = h.finalize();
        has_prev = true;
        chunk.copy_from_slice(&prev[..chunk.len()]);
        ctr = ctr.wrapping_add(1);
    }
    zeroize(&mut prev);
    true
}

/// RFC 5869 HKDF-Extract with SHA-384.
#[must_use]
pub fn hkdf_extract_sha384(salt: &[u8], ikm: &[u8]) -> [u8; 48] {
    let zero_salt = [0u8; 48];
    let salt = if salt.is_empty() { &zero_salt } else { salt };
    hmac_sha384(salt, ikm)
}

/// RFC 5869 HKDF-Expand with SHA-384 (max output 255 * 48 = 12240 bytes).
pub fn hkdf_expand_sha384(prk: &[u8; 48], info: &[u8], okm: &mut [u8]) -> bool {
    if okm.len() > 255 * 48 {
        return false;
    }
    let mut prev = [0u8; 48];
    let mut has_prev = false;
    let mut ctr = 1u8;
    for chunk in okm.chunks_mut(48) {
        let mut h = HmacSha384::new(prk);
        if has_prev {
            h.update(&prev);
        }
        h.update(info);
        h.update(&[ctr]);
        prev = h.finalize();
        has_prev = true;
        chunk.copy_from_slice(&prev[..chunk.len()]);
        ctr = ctr.wrapping_add(1);
    }
    zeroize(&mut prev);
    true
}

/// RFC 2898 PBKDF2-HMAC-SHA256.
pub fn pbkdf2_hmac_sha256(password: &[u8], salt: &[u8], iterations: u32, out: &mut [u8]) {
    if iterations == 0 || out.is_empty() {
        return;
    }
    let base_hmac = HmacSha256::new(password);
    for (idx, chunk) in out.chunks_mut(32).enumerate() {
        #[allow(clippy::cast_possible_truncation)]
        let block_num = (idx as u32).wrapping_add(1);
        let mut h = base_hmac.clone();
        h.update(salt);
        h.update(&block_num.to_be_bytes());
        let mut u = h.finalize();
        let mut t = u;
        for _ in 1..iterations {
            let mut hi = base_hmac.clone();
            hi.update(&u);
            u = hi.finalize();
            for (tb, &ub) in t.iter_mut().zip(&u) {
                *tb ^= ub;
            }
        }
        chunk.copy_from_slice(&t[..chunk.len()]);
        zeroize(&mut u);
        zeroize(&mut t);
    }
}

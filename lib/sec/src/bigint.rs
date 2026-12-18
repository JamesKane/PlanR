//! Arbitrary-precision unsigned integers (`BigUint`) for RSA verification
//! and constant-time 256-bit Montgomery arithmetic helpers for elliptic curves.

use alloc::vec;
use alloc::vec::Vec;
use core::cmp::Ordering;

/// Variable-length unsigned integer in little-endian base-`2^64` limbs.
/// Used for public RSA modular exponentiation (verify-only).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BigUint {
    limbs: Vec<u64>,
}

impl BigUint {
    #[must_use]
    pub fn zero() -> Self {
        Self { limbs: Vec::new() }
    }

    #[must_use]
    pub fn from_u64(v: u64) -> Self {
        if v == 0 { Self::zero() } else { Self { limbs: vec![v] } }
    }

    #[must_use]
    pub fn from_be_bytes(bytes: &[u8]) -> Self {
        let mut limbs = Vec::with_capacity(bytes.len().div_ceil(8));
        let mut i = bytes.len();
        while i > 0 {
            let start = i.saturating_sub(8);
            let mut buf = [0u8; 8];
            let chunk = &bytes[start..i];
            buf[8 - chunk.len()..].copy_from_slice(chunk);
            limbs.push(u64::from_be_bytes(buf));
            i = start;
        }
        let mut out = Self { limbs };
        out.trim();
        out
    }

    #[must_use]
    pub fn to_be_bytes_padded(&self, len: usize) -> Vec<u8> {
        let mut out = vec![0u8; len];
        for (idx, &limb) in self.limbs.iter().enumerate() {
            let b = limb.to_be_bytes();
            for (j, &byte) in b.iter().enumerate() {
                let byte_pos = idx * 8 + (7 - j);
                if byte_pos < len {
                    out[len - 1 - byte_pos] = byte;
                }
            }
        }
        out
    }

    fn trim(&mut self) {
        while self.limbs.last() == Some(&0) {
            self.limbs.pop();
        }
    }

    #[must_use]
    pub fn is_zero(&self) -> bool {
        self.limbs.is_empty()
    }

    #[must_use]
    pub fn is_odd(&self) -> bool {
        self.limbs.first().is_some_and(|&l| l & 1 == 1)
    }

    #[must_use]
    pub fn bit_len(&self) -> usize {
        let Some(&top) = self.limbs.last() else {
            return 0;
        };
        (self.limbs.len() - 1) * 64 + (64 - top.leading_zeros() as usize)
    }

    #[must_use]
    pub fn bit(&self, idx: usize) -> bool {
        let w = idx / 64;
        let b = idx % 64;
        self.limbs.get(w).is_some_and(|&l| (l >> b) & 1 == 1)
    }

    #[must_use]
    pub fn cmp_val(&self, other: &Self) -> Ordering {
        if self.limbs.len() != other.limbs.len() {
            return self.limbs.len().cmp(&other.limbs.len());
        }
        for (&a, &b) in self.limbs.iter().rev().zip(other.limbs.iter().rev()) {
            match a.cmp(&b) {
                Ordering::Equal => {}
                ord => return ord,
            }
        }
        Ordering::Equal
    }

    fn sub_assign(&mut self, other: &Self) {
        let mut borrow = 0u128;
        for i in 0..self.limbs.len() {
            let a = u128::from(self.limbs[i]);
            let b = u128::from(other.limbs.get(i).copied().unwrap_or(0));
            let (d, b1) = a.overflowing_sub(b);
            let (d, b2) = d.overflowing_sub(borrow);
            #[allow(clippy::cast_possible_truncation)]
            {
                self.limbs[i] = d as u64;
            }
            borrow = u128::from(b1 || b2);
        }
        self.trim();
    }

    fn shl1_add_bit(&mut self, bit: bool) {
        let mut carry = u64::from(bit);
        for l in &mut self.limbs {
            let next = *l >> 63;
            *l = (*l << 1) | carry;
            carry = next;
        }
        if carry != 0 {
            self.limbs.push(carry);
        }
    }

    #[must_use]
    pub fn mul(&self, other: &Self) -> Self {
        if self.is_zero() || other.is_zero() {
            return Self::zero();
        }
        let mut out = vec![0u64; self.limbs.len() + other.limbs.len()];
        for (i, &a) in self.limbs.iter().enumerate() {
            let mut carry = 0u128;
            for (j, &b) in other.limbs.iter().enumerate() {
                let prod = u128::from(a) * u128::from(b) + u128::from(out[i + j]) + carry;
                #[allow(clippy::cast_possible_truncation)]
                {
                    out[i + j] = prod as u64;
                }
                carry = prod >> 64;
            }
            #[allow(clippy::cast_possible_truncation)]
            {
                out[i + other.limbs.len()] = carry as u64;
            }
        }
        let mut r = Self { limbs: out };
        r.trim();
        r
    }

    #[must_use]
    pub fn rem(&self, m: &Self) -> Self {
        if m.is_zero() || self.cmp_val(m) == Ordering::Less {
            return self.clone();
        }
        let mut r = Self::zero();
        for idx in (0..self.bit_len()).rev() {
            r.shl1_add_bit(self.bit(idx));
            if r.cmp_val(m) != Ordering::Less {
                r.sub_assign(m);
            }
        }
        r
    }

    /// Computes `self^exp mod m` using Montgomery multiplication (odd `m > 1`).
    #[must_use]
    pub fn mod_pow(&self, exp: &Self, m: &Self) -> Self {
        if m.is_zero() || (m.limbs.len() == 1 && m.limbs[0] == 1) {
            return Self::zero();
        }
        if !m.is_odd() {
            let mut res = Self::from_u64(1);
            let mut base = self.rem(m);
            for i in 0..exp.bit_len() {
                if exp.bit(i) {
                    res = res.mul(&base).rem(m);
                }
                base = base.mul(&base).rem(m);
            }
            return res;
        }

        // Montgomery setup for odd modulus m of k limbs (R = 2^(64*k)).
        let k = m.limbs.len();
        let n0_inv = neg_mod_inv_u64(m.limbs[0]);
        // Compute R^2 mod m by shifting 1 left by 128*k bits mod m.
        let mut r2 = Self::from_u64(1);
        for _ in 0..(128 * k) {
            r2.shl1_add_bit(false);
            if r2.cmp_val(m) != Ordering::Less {
                r2.sub_assign(m);
            }
        }
        let mut r2_limbs = r2.limbs;
        r2_limbs.resize(k, 0);

        let mut base = self.rem(m).limbs;
        base.resize(k, 0);
        let mut base_m = mont_mul(&base, &r2_limbs, &m.limbs, n0_inv);

        let mut one = vec![0u64; k];
        one[0] = 1;
        let mut acc_m = mont_mul(&one, &r2_limbs, &m.limbs, n0_inv);

        for i in 0..exp.bit_len() {
            if exp.bit(i) {
                acc_m = mont_mul(&acc_m, &base_m, &m.limbs, n0_inv);
            }
            base_m = mont_mul(&base_m, &base_m, &m.limbs, n0_inv);
        }

        let res_limbs = mont_mul(&acc_m, &one, &m.limbs, n0_inv);
        let mut out = Self { limbs: res_limbs };
        out.trim();
        out
    }
}

/// Computes `-n^(-1) mod 2^64` for odd `n` using Newton's method.
pub(crate) const fn neg_mod_inv_u64(n: u64) -> u64 {
    let mut x = 1u64;
    let mut i = 0;
    while i < 6 {
        x = x.wrapping_mul(2u64.wrapping_sub(n.wrapping_mul(x)));
        i += 1;
    }
    x.wrapping_neg()
}

/// CIOS Montgomery multiplication: returns `a * b * R^(-1) mod m` where `R = 2^(64*k)`.
#[allow(clippy::many_single_char_names)]
fn mont_mul(a: &[u64], b: &[u64], m: &[u64], n0_inv: u64) -> Vec<u64> {
    let k = m.len();
    let mut t = vec![0u64; k + 2];
    for &ai_val in a.iter().take(k) {
        let mut carry = 0u128;
        let ai = u128::from(ai_val);
        for j in 0..k {
            let prod = u128::from(t[j]) + ai * u128::from(b[j]) + carry;
            #[allow(clippy::cast_possible_truncation)]
            {
                t[j] = prod as u64;
            }
            carry = prod >> 64;
        }
        let sum = u128::from(t[k]) + carry;
        #[allow(clippy::cast_possible_truncation)]
        {
            t[k] = sum as u64;
            t[k + 1] = (sum >> 64) as u64;
        }

        let u = t[0].wrapping_mul(n0_inv);
        let u128_u = u128::from(u);
        let mut carry2 = (u128::from(t[0]) + u128_u * u128::from(m[0])) >> 64;
        for j in 1..k {
            let prod = u128::from(t[j]) + u128_u * u128::from(m[j]) + carry2;
            #[allow(clippy::cast_possible_truncation)]
            {
                t[j - 1] = prod as u64;
            }
            carry2 = prod >> 64;
        }
        let sum2 = u128::from(t[k]) + carry2;
        #[allow(clippy::cast_possible_truncation)]
        {
            t[k - 1] = sum2 as u64;
            t[k] = t[k + 1] + (sum2 >> 64) as u64;
        }
        t[k + 1] = 0;
    }

    // Conditional final subtraction if t >= m.
    let mut diff = vec![0u64; k];
    let mut borrow = 0u128;
    for j in 0..k {
        let (d, b1) = u128::from(t[j]).overflowing_sub(u128::from(m[j]));
        let (d, b2) = d.overflowing_sub(borrow);
        #[allow(clippy::cast_possible_truncation)]
        {
            diff[j] = d as u64;
        }
        borrow = u128::from(b1 || b2);
    }
    let underflow = u128::from(t[k]) < borrow;
    if underflow { t[..k].to_vec() } else { diff }
}

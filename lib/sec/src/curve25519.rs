//! Curve25519 field arithmetic (`GF(2^255 - 19)`), X25519 (RFC 7748),
//! and Ed25519 signatures (RFC 8032).
//!
//! Uses constant-time radix-`2^51` field elements (`[u64; 5]` with `u128`
//! products) and constant-time conditional swaps for secret scalar multiplies.

use crate::ct::{ct_eq, ct_select_u64, zeroize};
use crate::sha2::{Sha512, sha512};

const MASK51: u64 = (1u64 << 51) - 1;

/// Element of `GF(2^255 - 19)` in radix-`2^51` limbs.
#[derive(Debug, Clone, Copy, Default)]
struct Fe([u64; 5]);

impl Fe {
    const ZERO: Self = Self([0, 0, 0, 0, 0]);
    const ONE: Self = Self([1, 0, 0, 0, 0]);

    /// `d = -121665 / 121666 mod p` (Ed25519 curve constant).
    const ED_D: Self = Self([
        0x0003_4dca_1359_78a3,
        0x0001_a828_3b15_6ebd,
        0x0005_e7a2_6001_c029,
        0x0007_39c6_63a0_3cbb,
        0x0005_2036_cee2_b6ff,
    ]);

    /// `2 * d mod p`.
    const ED_2D: Self = Self([
        0x0006_9b94_26b2_f159,
        0x0003_5050_762a_dd7a,
        0x0003_cf44_c003_8052,
        0x0006_738c_c740_7977,
        0x0002_406d_9dc5_6dff,
    ]);

    /// `sqrt(-1) = 2^((p - 1) / 4) mod p`.
    const SQRT_M1: Self = Self([
        0x0006_1b27_4a0e_a0b0,
        0x0000_d5a5_fc8f_189d,
        0x0007_ef5e_9cbd_0c60,
        0x0007_8595_a680_4c9e,
        0x0002_b832_4804_fc1d,
    ]);

    fn from_bytes(b: &[u8; 32]) -> Self {
        let load = |off: usize| -> u64 { u64::from_le_bytes(b[off..off + 8].try_into().expect("8 bytes")) };
        let l0 = load(0) & MASK51;
        let l1 = (load(6) >> 3) & MASK51;
        let l2 = (load(12) >> 6) & MASK51;
        let l3 = (load(19) >> 1) & MASK51;
        let l4 = (load(24) >> 12) & MASK51;
        Self([l0, l1, l2, l3, l4])
    }

    fn to_bytes(self) -> [u8; 32] {
        let mut h = self.reduce_weak().0;
        // Compute q = (h + 19) / 2^255 in constant time (q is 0 or 1).
        let mut q = (h[0] + 19) >> 51;
        q = (h[1] + q) >> 51;
        q = (h[2] + q) >> 51;
        q = (h[3] + q) >> 51;
        q = (h[4] + q) >> 51;

        h[0] += 19 * q;
        let c = h[0] >> 51;
        h[0] &= MASK51;
        h[1] += c;
        let c = h[1] >> 51;
        h[1] &= MASK51;
        h[2] += c;
        let c = h[2] >> 51;
        h[2] &= MASK51;
        h[3] += c;
        let c = h[3] >> 51;
        h[3] &= MASK51;
        h[4] = (h[4] + c) & MASK51;

        let mut out = [0u8; 32];
        let w0 = h[0] | (h[1] << 51);
        let w1 = (h[1] >> 13) | (h[2] << 38);
        let w2 = (h[2] >> 26) | (h[3] << 25);
        let w3 = (h[3] >> 39) | (h[4] << 12);
        out[0..8].copy_from_slice(&w0.to_le_bytes());
        out[8..16].copy_from_slice(&w1.to_le_bytes());
        out[16..24].copy_from_slice(&w2.to_le_bytes());
        out[24..32].copy_from_slice(&w3.to_le_bytes());
        out
    }

    fn reduce_weak(self) -> Self {
        let mut h = self.0;
        let c0 = h[0] >> 51;
        h[0] &= MASK51;
        h[1] += c0;
        let c1 = h[1] >> 51;
        h[1] &= MASK51;
        h[2] += c1;
        let c2 = h[2] >> 51;
        h[2] &= MASK51;
        h[3] += c2;
        let c3 = h[3] >> 51;
        h[3] &= MASK51;
        h[4] += c3;
        let c4 = h[4] >> 51;
        h[4] &= MASK51;
        h[0] += c4 * 19;
        let c0 = h[0] >> 51;
        h[0] &= MASK51;
        h[1] += c0;
        Self(h)
    }

    fn add(self, rhs: Self) -> Self {
        Self([
            self.0[0] + rhs.0[0],
            self.0[1] + rhs.0[1],
            self.0[2] + rhs.0[2],
            self.0[3] + rhs.0[3],
            self.0[4] + rhs.0[4],
        ])
        .reduce_weak()
    }

    fn sub(self, rhs: Self) -> Self {
        // Add 2*p to avoid underflow before subtracting rhs (limbs < 2^52).
        const P2_0: u64 = 0x000f_ffff_ffff_ffda; // 2 * (2^51 - 19)
        const P2_N: u64 = 0x000f_ffff_ffff_fffe; // 2 * (2^51 - 1)
        let r = rhs.reduce_weak();
        Self([
            self.0[0] + P2_0 - r.0[0],
            self.0[1] + P2_N - r.0[1],
            self.0[2] + P2_N - r.0[2],
            self.0[3] + P2_N - r.0[3],
            self.0[4] + P2_N - r.0[4],
        ])
        .reduce_weak()
    }

    fn neg(self) -> Self {
        Self::ZERO.sub(self)
    }

    fn mul(self, rhs: Self) -> Self {
        let a = self.0;
        let b = rhs.0;
        let b1_19 = u128::from(b[1]) * 19;
        let b2_19 = u128::from(b[2]) * 19;
        let b3_19 = u128::from(b[3]) * 19;
        let b4_19 = u128::from(b[4]) * 19;

        let a0 = u128::from(a[0]);
        let a1 = u128::from(a[1]);
        let a2 = u128::from(a[2]);
        let a3 = u128::from(a[3]);
        let a4 = u128::from(a[4]);
        let b0 = u128::from(b[0]);
        let b1 = u128::from(b[1]);
        let b2 = u128::from(b[2]);
        let b3 = u128::from(b[3]);
        let b4 = u128::from(b[4]);

        let mut c0 = a0 * b0 + a1 * b4_19 + a2 * b3_19 + a3 * b2_19 + a4 * b1_19;
        let mut c1 = a0 * b1 + a1 * b0 + a2 * b4_19 + a3 * b3_19 + a4 * b2_19;
        let mut c2 = a0 * b2 + a1 * b1 + a2 * b0 + a3 * b4_19 + a4 * b3_19;
        let mut c3 = a0 * b3 + a1 * b2 + a2 * b1 + a3 * b0 + a4 * b4_19;
        let mut c4 = a0 * b4 + a1 * b3 + a2 * b2 + a3 * b1 + a4 * b0;

        c1 += c0 >> 51;
        #[allow(clippy::cast_possible_truncation)]
        let mut h0 = (c0 as u64) & MASK51;
        c2 += c1 >> 51;
        #[allow(clippy::cast_possible_truncation)]
        let mut h1 = (c1 as u64) & MASK51;
        c3 += c2 >> 51;
        #[allow(clippy::cast_possible_truncation)]
        let h2 = (c2 as u64) & MASK51;
        c4 += c3 >> 51;
        #[allow(clippy::cast_possible_truncation)]
        let h3 = (c3 as u64) & MASK51;
        let carry = (c4 >> 51) * 19;
        #[allow(clippy::cast_possible_truncation)]
        let h4 = (c4 as u64) & MASK51;
        #[allow(clippy::cast_possible_truncation)]
        {
            c0 = u128::from(h0) + carry;
            h0 = (c0 as u64) & MASK51;
            h1 += (c0 >> 51) as u64;
        }
        Self([h0, h1, h2, h3, h4]).reduce_weak()
    }

    fn sq(self) -> Self {
        self.mul(self)
    }

    fn sq_n(mut self, n: usize) -> Self {
        for _ in 0..n {
            self = self.sq();
        }
        self
    }

    /// Computes `self^(2^252 - 3)` (used for both inversion and square roots).
    fn pow22523(self) -> Self {
        let t0 = self.sq();
        let t1 = t0.sq_n(2);
        let t1 = self.mul(t1);
        let t0 = t0.mul(t1);
        let t0 = t0.sq();
        let t0 = t1.mul(t0);
        let t1 = t0.sq_n(5);
        let t0 = t1.mul(t0);
        let t1 = t0.sq_n(10);
        let t1 = t1.mul(t0);
        let t2 = t1.sq_n(20);
        let t1 = t2.mul(t1);
        let t1 = t1.sq_n(10);
        let t0 = t1.mul(t0);
        let t1 = t0.sq_n(50);
        let t1 = t1.mul(t0);
        let t2 = t1.sq_n(100);
        let t1 = t2.mul(t1);
        let t1 = t1.sq_n(50);
        let t0 = t1.mul(t0);
        let t0 = t0.sq_n(2);
        t0.mul(self)
    }

    /// Multiplicative inverse `self^(p - 2) mod p`.
    fn invert(self) -> Self {
        let t0 = self.sq();
        let t1 = t0.sq_n(2);
        let t1 = self.mul(t1);
        let t0 = t0.mul(t1);
        let t2 = t0.sq();
        let t1 = t1.mul(t2);
        let t2 = t1.sq_n(5);
        let t1 = t2.mul(t1);
        let t2 = t1.sq_n(10);
        let t2 = t2.mul(t1);
        let t3 = t2.sq_n(20);
        let t2 = t3.mul(t2);
        let t2 = t2.sq_n(10);
        let t1 = t2.mul(t1);
        let t2 = t1.sq_n(50);
        let t2 = t2.mul(t1);
        let t3 = t2.sq_n(100);
        let t2 = t3.mul(t2);
        let t2 = t2.sq_n(50);
        let t1 = t2.mul(t1);
        let t1 = t1.sq_n(5);
        t1.mul(t0)
    }

    fn mul_a24(self) -> Self {
        // 121665 = (A - 2) / 4
        let mut h = self.0;
        let mut carry = 0u128;
        for limb in &mut h {
            let v = u128::from(*limb) * 121_665 + carry;
            #[allow(clippy::cast_possible_truncation)]
            {
                *limb = (v as u64) & MASK51;
            }
            carry = v >> 51;
        }
        #[allow(clippy::cast_possible_truncation)]
        {
            h[0] += (carry as u64) * 19;
        }
        Self(h).reduce_weak()
    }

    fn cswap(choice: u8, a: &mut Self, b: &mut Self) {
        for i in 0..5 {
            let x = ct_select_u64(choice, b.0[i], a.0[i]);
            let y = ct_select_u64(choice, a.0[i], b.0[i]);
            a.0[i] = x;
            b.0[i] = y;
        }
    }

    fn eq_fe(self, other: Self) -> bool {
        ct_eq(&self.to_bytes(), &other.to_bytes())
    }
}

// ---- X25519 (RFC 7748) ----

/// RFC 7748 X25519 basepoint (`u = 9`).
pub const X25519_BASEPOINT: [u8; 32] = {
    let mut b = [0u8; 32];
    b[0] = 9;
    b
};

/// RFC 7748 X25519 scalar multiplication `scalar * u_coord`.
#[must_use]
#[allow(clippy::many_single_char_names)]
pub fn x25519(scalar: &[u8; 32], u_coord: &[u8; 32]) -> [u8; 32] {
    let mut k = *scalar;
    k[0] &= 0xf8;
    k[31] &= 0x7f;
    k[31] |= 0x40;

    let mut u_bytes = *u_coord;
    u_bytes[31] &= 127; // RFC 7748 §5: mask MSB of u-coordinate
    let x1 = Fe::from_bytes(&u_bytes);

    let mut x2 = Fe::ONE;
    let mut z2 = Fe::ZERO;
    let mut x3 = x1;
    let mut z3 = Fe::ONE;
    let mut swap = 0u8;

    for t in (0..255).rev() {
        let kt = (k[t / 8] >> (t % 8)) & 1;
        swap ^= kt;
        Fe::cswap(swap, &mut x2, &mut x3);
        Fe::cswap(swap, &mut z2, &mut z3);
        swap = kt;

        let a = x2.add(z2);
        let aa = a.sq();
        let b = x2.sub(z2);
        let bb = b.sq();
        let e = aa.sub(bb);
        let c = x3.add(z3);
        let d = x3.sub(z3);
        let da = d.mul(a);
        let cb = c.mul(b);
        x3 = da.add(cb).sq();
        z3 = x1.mul(da.sub(cb).sq());
        x2 = aa.mul(bb);
        z2 = e.mul(aa.add(e.mul_a24()));
    }
    Fe::cswap(swap, &mut x2, &mut x3);
    Fe::cswap(swap, &mut z2, &mut z3);
    zeroize(&mut k);

    x2.mul(z2.invert()).to_bytes()
}

/// Derives an X25519 public key from a 32-byte private key.
#[must_use]
pub fn x25519_public_key(secret: &[u8; 32]) -> [u8; 32] {
    x25519(secret, &X25519_BASEPOINT)
}

/// Computes X25519 shared secret, returning `None` if the output is the
/// all-zero contributory low-order point (RFC 7748 §6.1).
#[must_use]
pub fn x25519_checked(secret: &[u8; 32], peer_public: &[u8; 32]) -> Option<[u8; 32]> {
    let shared = x25519(secret, peer_public);
    if ct_eq(&shared, &[0u8; 32]) { None } else { Some(shared) }
}

// ---- Ed25519 (RFC 8032) ----

/// Extended twisted Edwards point `(X, Y, Z, T)` with `x = X/Z, y = Y/Z, x*y = T/Z`.
#[derive(Debug, Clone, Copy)]
struct EdPoint {
    x: Fe,
    y: Fe,
    z: Fe,
    t: Fe,
}

impl EdPoint {
    const IDENTITY: Self = Self {
        x: Fe::ZERO,
        y: Fe::ONE,
        z: Fe::ONE,
        t: Fe::ZERO,
    };

    fn basepoint() -> Self {
        // RFC 8032 §5.1: B_y = 4/5 mod p, B_x positive (even).
        let bx = Fe::from_bytes(&[
            0x1a, 0xd5, 0x25, 0x8f, 0x60, 0x2d, 0x56, 0xc9, 0xb2, 0xa7, 0x25, 0x95, 0x60, 0xc7, 0x2c, 0x69, 0x5c, 0xdc,
            0xd6, 0xfd, 0x31, 0xe2, 0xa4, 0xc0, 0xfe, 0x53, 0x6e, 0xcd, 0xd3, 0x36, 0x69, 0x21,
        ]);
        let by = Fe::from_bytes(&[
            0x58, 0x66, 0x66, 0x66, 0x66, 0x66, 0x66, 0x66, 0x66, 0x66, 0x66, 0x66, 0x66, 0x66, 0x66, 0x66, 0x66, 0x66,
            0x66, 0x66, 0x66, 0x66, 0x66, 0x66, 0x66, 0x66, 0x66, 0x66, 0x66, 0x66, 0x66, 0x66,
        ]);
        Self {
            x: bx,
            y: by,
            z: Fe::ONE,
            t: bx.mul(by),
        }
    }

    fn cselect(choice: u8, a: Self, b: Self) -> Self {
        let mut out = b;
        for i in 0..5 {
            out.x.0[i] = ct_select_u64(choice, a.x.0[i], b.x.0[i]);
            out.y.0[i] = ct_select_u64(choice, a.y.0[i], b.y.0[i]);
            out.z.0[i] = ct_select_u64(choice, a.z.0[i], b.z.0[i]);
            out.t.0[i] = ct_select_u64(choice, a.t.0[i], b.t.0[i]);
        }
        out
    }

    /// Unified complete twisted Edwards addition (`a = -1`).
    #[allow(clippy::many_single_char_names)]
    fn add(self, q: Self) -> Self {
        let a = self.y.sub(self.x).mul(q.y.sub(q.x));
        let b = self.y.add(self.x).mul(q.y.add(q.x));
        let c = self.t.mul(Fe::ED_2D).mul(q.t);
        let d = self.z.mul(q.z);
        let d = d.add(d);
        let e = b.sub(a);
        let f = d.sub(c);
        let g = d.add(c);
        let h = b.add(a);
        Self {
            x: e.mul(f),
            y: g.mul(h),
            z: f.mul(g),
            t: e.mul(h),
        }
    }

    fn double(self) -> Self {
        self.add(self)
    }

    /// Constant-time scalar multiplication `s * self` (256-bit LE scalar).
    fn scalar_mul(self, scalar: &[u8; 32]) -> Self {
        let mut r = Self::IDENTITY;
        let mut p = self;
        for bit_idx in 0..256 {
            let bit = (scalar[bit_idx / 8] >> (bit_idx % 8)) & 1;
            let sum = r.add(p);
            r = Self::cselect(bit, sum, r);
            p = p.double();
        }
        r
    }

    fn to_bytes(self) -> [u8; 32] {
        let recip = self.z.invert();
        let x = self.x.mul(recip).to_bytes();
        let mut y = self.y.mul(recip).to_bytes();
        y[31] |= (x[0] & 1) << 7;
        y
    }

    fn from_bytes(enc: &[u8; 32]) -> Option<Self> {
        let sign = enc[31] >> 7;
        let mut y_bytes = *enc;
        y_bytes[31] &= 0x7f;

        // Reject non-canonical y >= p (p = 2^255 - 19).
        let y = Fe::from_bytes(&y_bytes);
        if !ct_eq(&y.to_bytes(), &y_bytes) {
            return None;
        }

        let y2 = y.sq();
        let u = y2.sub(Fe::ONE);
        let v = y2.mul(Fe::ED_D).add(Fe::ONE);
        let v3 = v.sq().mul(v);
        let v7 = v3.sq().mul(v);
        let mut x = u.mul(v3).mul(u.mul(v7).pow22523());

        let vx2 = v.mul(x.sq());
        if !vx2.eq_fe(u) {
            if vx2.eq_fe(u.neg()) {
                x = x.mul(Fe::SQRT_M1);
            } else {
                return None;
            }
        }
        let x_bytes = x.to_bytes();
        if ct_eq(&x_bytes, &[0u8; 32]) && sign == 1 {
            return None;
        }
        if (x_bytes[0] & 1) != sign {
            x = x.neg();
        }
        Some(Self {
            x,
            y,
            z: Fe::ONE,
            t: x.mul(y),
        })
    }
}

/// Ed25519 subgroup order `L = 2^252 + 27742317777372353535851937790883648493` (LE `u64` limbs).
const ED_L: [u64; 4] = [
    0x5812_631a_5cf5_d3ed,
    0x14de_f9de_a2f7_9cd6,
    0x0000_0000_0000_0000,
    0x1000_0000_0000_0000,
];

/// Reduces a 64-byte little-endian integer modulo `L`.
fn reduce_scalar_mod_l(input: &[u8; 64]) -> [u8; 32] {
    let mut big_be = [0u8; 64];
    for i in 0..64 {
        big_be[i] = input[63 - i];
    }
    let mut l_be = [0u8; 32];
    for i in 0..4 {
        l_be[24 - i * 8..32 - i * 8].copy_from_slice(&ED_L[i].to_be_bytes());
    }
    let val = crate::bigint::BigUint::from_be_bytes(&big_be);
    let modulus = crate::bigint::BigUint::from_be_bytes(&l_be);
    let rem = val.rem(&modulus).to_be_bytes_padded(32);
    let mut out = [0u8; 32];
    for i in 0..32 {
        out[i] = rem[31 - i];
    }
    out
}

/// Computes `(a + b * c) mod L` for 32-byte little-endian scalars.
fn scalar_muladd_mod_l(a: &[u8; 32], b: &[u8; 32], c: &[u8; 32]) -> [u8; 32] {
    let to_be = |x: &[u8; 32]| -> [u8; 32] {
        let mut r = [0u8; 32];
        for i in 0..32 {
            r[i] = x[31 - i];
        }
        r
    };
    let ba = crate::bigint::BigUint::from_be_bytes(&to_be(a));
    let bb = crate::bigint::BigUint::from_be_bytes(&to_be(b));
    let bc = crate::bigint::BigUint::from_be_bytes(&to_be(c));
    let mut l_be = [0u8; 32];
    for i in 0..4 {
        l_be[24 - i * 8..32 - i * 8].copy_from_slice(&ED_L[i].to_be_bytes());
    }
    let modulus = crate::bigint::BigUint::from_be_bytes(&l_be);
    // Compute prod = b * c, then add a.
    let prod = bb.mul(&bc);
    // Add ba + prod via padded bytes.
    let p_bytes = prod.to_be_bytes_padded(65);
    let a_bytes = ba.to_be_bytes_padded(65);
    let mut sum = [0u8; 65];
    let mut carry = 0u16;
    for i in (0..65).rev() {
        let v = u16::from(p_bytes[i]) + u16::from(a_bytes[i]) + carry;
        sum[i] = (v & 0xff) as u8;
        carry = v >> 8;
    }
    let rem = crate::bigint::BigUint::from_be_bytes(&sum)
        .rem(&modulus)
        .to_be_bytes_padded(32);
    let mut out = [0u8; 32];
    for i in 0..32 {
        out[i] = rem[31 - i];
    }
    out
}

fn is_canonical_scalar(s: &[u8; 32]) -> bool {
    // Check s < L in little-endian.
    let limbs = [
        u64::from_le_bytes(s[0..8].try_into().expect("8")),
        u64::from_le_bytes(s[8..16].try_into().expect("8")),
        u64::from_le_bytes(s[16..24].try_into().expect("8")),
        u64::from_le_bytes(s[24..32].try_into().expect("8")),
    ];
    for i in (0..4).rev() {
        if limbs[i] < ED_L[i] {
            return true;
        }
        if limbs[i] > ED_L[i] {
            return false;
        }
    }
    false
}

/// Derives the 32-byte Ed25519 public key from a 32-byte secret seed (RFC 8032 §5.1.5).
#[must_use]
pub fn ed25519_public_key(seed: &[u8; 32]) -> [u8; 32] {
    let mut h = sha512(seed);
    let mut a: [u8; 32] = h[..32].try_into().expect("32 bytes");
    a[0] &= 0xf8;
    a[31] &= 0x3f;
    a[31] |= 0x40;
    let pk = EdPoint::basepoint().scalar_mul(&a).to_bytes();
    zeroize(&mut h);
    zeroize(&mut a);
    pk
}

/// Signs `msg` with a 32-byte Ed25519 secret seed (RFC 8032 §5.1.6).
#[must_use]
#[allow(clippy::many_single_char_names)]
pub fn ed25519_sign(seed: &[u8; 32], msg: &[u8]) -> [u8; 64] {
    let mut h = sha512(seed);
    let mut a: [u8; 32] = h[..32].try_into().expect("32 bytes");
    a[0] &= 0xf8;
    a[31] &= 0x3f;
    a[31] |= 0x40;
    let prefix = &h[32..64];
    let pk = EdPoint::basepoint().scalar_mul(&a).to_bytes();

    let mut hr = Sha512::new();
    hr.update(prefix);
    hr.update(msg);
    let r = reduce_scalar_mod_l(&hr.finalize());
    let r_enc = EdPoint::basepoint().scalar_mul(&r).to_bytes();

    let mut hk = Sha512::new();
    hk.update(&r_enc);
    hk.update(&pk);
    hk.update(msg);
    let k = reduce_scalar_mod_l(&hk.finalize());

    let s = scalar_muladd_mod_l(&r, &k, &a);
    zeroize(&mut h);
    zeroize(&mut a);

    let mut sig = [0u8; 64];
    sig[..32].copy_from_slice(&r_enc);
    sig[32..64].copy_from_slice(&s);
    sig
}

/// Verifies an Ed25519 signature (RFC 8032 §5.1.7, strict canonical check).
#[must_use]
pub fn ed25519_verify(public_key: &[u8; 32], msg: &[u8], sig: &[u8; 64]) -> bool {
    let r_bytes: [u8; 32] = sig[..32].try_into().expect("32 bytes");
    let s_bytes: [u8; 32] = sig[32..64].try_into().expect("32 bytes");
    if !is_canonical_scalar(&s_bytes) {
        return false;
    }
    let Some(a_pt) = EdPoint::from_bytes(public_key) else {
        return false;
    };
    let Some(r_pt) = EdPoint::from_bytes(&r_bytes) else {
        return false;
    };

    let mut hk = Sha512::new();
    hk.update(&r_bytes);
    hk.update(public_key);
    hk.update(msg);
    let k = reduce_scalar_mod_l(&hk.finalize());

    let lhs = EdPoint::basepoint().scalar_mul(&s_bytes);
    let rhs = r_pt.add(a_pt.scalar_mul(&k));
    ct_eq(&lhs.to_bytes(), &rhs.to_bytes())
}

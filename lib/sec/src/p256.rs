//! NIST P-256 (`secp256r1`) elliptic curve: ECDH and ECDSA (RFC 6979).
//!
//! Uses constant-time 4-limb CIOS Montgomery arithmetic for both field (`mod p`)
//! and scalar (`mod n`) operations, and Renes–Costello–Batina complete
//! projective point addition (`a = -3`) with zero exception branches.

use alloc::vec::Vec;

use crate::bigint::neg_mod_inv_u64;
use crate::ct::{ct_eq, ct_select_u64, zeroize};
use crate::hmac::HmacSha256;
use crate::sha2::sha256;

/// P-256 prime modulus `p = 2^256 - 2^224 + 2^192 + 2^96 - 1` (LE limbs).
const P: [u64; 4] = [
    0xffff_ffff_ffff_ffff,
    0x0000_0000_ffff_ffff,
    0x0000_0000_0000_0000,
    0xffff_ffff_0000_0001,
];
const P_N0_INV: u64 = neg_mod_inv_u64(P[0]);
/// `R^2 mod p` where `R = 2^256`.
const P_R2: [u64; 4] = [
    0x0000_0000_0000_0003,
    0xffff_fffb_ffff_ffff,
    0xffff_ffff_ffff_fffe,
    0x0000_0004_ffff_fffd,
];
/// `1 * R mod p`.
const P_ONE: [u64; 4] = [
    0x0000_0000_0000_0001,
    0xffff_ffff_0000_0000,
    0xffff_ffff_ffff_ffff,
    0x0000_0000_ffff_fffe,
];

/// P-256 group order `n` (LE limbs).
const N: [u64; 4] = [
    0xf3b9_cac2_fc63_2551,
    0xbce6_faad_a717_9e84,
    0xffff_ffff_ffff_ffff,
    0xffff_ffff_0000_0000,
];
const N_N0_INV: u64 = neg_mod_inv_u64(N[0]);
/// `R^2 mod n`.
const N_R2: [u64; 4] = [
    0x8324_4c95_be79_eea2,
    0x4699_799c_49bd_6fa6,
    0x2845_b239_2b6b_ec59,
    0x66e1_2d94_f3d9_5620,
];
/// `1 * R mod n`.
const N_ONE: [u64; 4] = [
    0x0c46_353d_039c_daaf,
    0x4319_0552_58e8_617b,
    0x0000_0000_0000_0000,
    0x0000_0000_ffff_ffff,
];

/// Curve constant `b` (standard big-endian).
const B_BE: [u8; 32] = [
    0x5a, 0xc6, 0x35, 0xd8, 0xaa, 0x3a, 0x93, 0xe7, 0xb3, 0xeb, 0xbd, 0x55, 0x76, 0x98, 0x86, 0xbc, 0x65, 0x1d, 0x06,
    0xb0, 0xcc, 0x53, 0xb0, 0xf6, 0x3b, 0xce, 0x3c, 0x3e, 0x27, 0xd2, 0x60, 0x4b,
];

/// Generator `G` coordinates (standard big-endian).
const GX_BE: [u8; 32] = [
    0x6b, 0x17, 0xd1, 0xf2, 0xe1, 0x2c, 0x42, 0x47, 0xf8, 0xbc, 0xe6, 0xe5, 0x63, 0xa4, 0x40, 0xf2, 0x77, 0x03, 0x7d,
    0x81, 0x2d, 0xeb, 0x33, 0xa0, 0xf4, 0xa1, 0x39, 0x45, 0xd8, 0x98, 0xc2, 0x96,
];
const GY_BE: [u8; 32] = [
    0x4f, 0xe3, 0x42, 0xe2, 0xfe, 0x1a, 0x7f, 0x9b, 0x8e, 0xe7, 0xeb, 0x4a, 0x7c, 0x0f, 0x9e, 0x16, 0x2b, 0xce, 0x33,
    0x57, 0x6b, 0x31, 0x5e, 0xce, 0xcb, 0xb6, 0x40, 0x68, 0x37, 0xbf, 0x51, 0xf5,
];

fn limbs_from_be(b: &[u8; 32]) -> [u64; 4] {
    [
        u64::from_be_bytes(b[24..32].try_into().expect("8")),
        u64::from_be_bytes(b[16..24].try_into().expect("8")),
        u64::from_be_bytes(b[8..16].try_into().expect("8")),
        u64::from_be_bytes(b[0..8].try_into().expect("8")),
    ]
}

fn limbs_to_be(l: [u64; 4]) -> [u8; 32] {
    let mut out = [0u8; 32];
    out[0..8].copy_from_slice(&l[3].to_be_bytes());
    out[8..16].copy_from_slice(&l[2].to_be_bytes());
    out[16..24].copy_from_slice(&l[1].to_be_bytes());
    out[24..32].copy_from_slice(&l[0].to_be_bytes());
    out
}

fn sub_limbs(a: [u64; 4], b: [u64; 4]) -> ([u64; 4], u64) {
    let mut out = [0u64; 4];
    let mut borrow = 0u128;
    for i in 0..4 {
        let (d, b1) = u128::from(a[i]).overflowing_sub(u128::from(b[i]));
        let (d, b2) = d.overflowing_sub(borrow);
        #[allow(clippy::cast_possible_truncation)]
        {
            out[i] = d as u64;
        }
        borrow = u128::from(b1 || b2);
    }
    #[allow(clippy::cast_possible_truncation)]
    (out, borrow as u64)
}

fn add_limbs(a: [u64; 4], b: [u64; 4]) -> ([u64; 4], u64) {
    let mut out = [0u64; 4];
    let mut carry = 0u128;
    for i in 0..4 {
        let s = u128::from(a[i]) + u128::from(b[i]) + carry;
        #[allow(clippy::cast_possible_truncation)]
        {
            out[i] = s as u64;
        }
        carry = s >> 64;
    }
    #[allow(clippy::cast_possible_truncation)]
    (out, carry as u64)
}

fn ct_select4(choice: u8, a: [u64; 4], b: [u64; 4]) -> [u64; 4] {
    [
        ct_select_u64(choice, a[0], b[0]),
        ct_select_u64(choice, a[1], b[1]),
        ct_select_u64(choice, a[2], b[2]),
        ct_select_u64(choice, a[3], b[3]),
    ]
}

fn is_lt(a: [u64; 4], b: [u64; 4]) -> bool {
    sub_limbs(a, b).1 != 0
}

fn add_mod(a: [u64; 4], b: [u64; 4], m: [u64; 4]) -> [u64; 4] {
    let (sum, carry) = add_limbs(a, b);
    let (diff, borrow) = sub_limbs(sum, m);
    let use_diff = u8::from(carry != 0 || borrow == 0);
    ct_select4(use_diff, diff, sum)
}

fn sub_mod(a: [u64; 4], b: [u64; 4], m: [u64; 4]) -> [u64; 4] {
    let (diff, borrow) = sub_limbs(a, b);
    let (fixed, _) = add_limbs(diff, m);
    ct_select4(u8::from(borrow != 0), fixed, diff)
}

/// Constant-time 4-limb CIOS Montgomery multiplication: `a * b * R^-1 mod m`.
#[allow(clippy::many_single_char_names)]
fn mont_mul4(a: [u64; 4], b: [u64; 4], m: [u64; 4], n0_inv: u64) -> [u64; 4] {
    let mut t = [0u64; 6];
    for ai_val in a {
        let mut carry = 0u128;
        let ai = u128::from(ai_val);
        for j in 0..4 {
            let prod = u128::from(t[j]) + ai * u128::from(b[j]) + carry;
            #[allow(clippy::cast_possible_truncation)]
            {
                t[j] = prod as u64;
            }
            carry = prod >> 64;
        }
        let s = u128::from(t[4]) + carry;
        #[allow(clippy::cast_possible_truncation)]
        {
            t[4] = s as u64;
            t[5] = (s >> 64) as u64;
        }

        let u = t[0].wrapping_mul(n0_inv);
        let u128_u = u128::from(u);
        let mut carry2 = (u128::from(t[0]) + u128_u * u128::from(m[0])) >> 64;
        for j in 1..4 {
            let prod = u128::from(t[j]) + u128_u * u128::from(m[j]) + carry2;
            #[allow(clippy::cast_possible_truncation)]
            {
                t[j - 1] = prod as u64;
            }
            carry2 = prod >> 64;
        }
        let s2 = u128::from(t[4]) + carry2;
        #[allow(clippy::cast_possible_truncation)]
        {
            t[3] = s2 as u64;
            t[4] = t[5] + (s2 >> 64) as u64;
        }
        t[5] = 0;
    }

    let res = [t[0], t[1], t[2], t[3]];
    let (diff, borrow) = sub_limbs(res, m);
    let use_diff = u8::from(t[4] != 0 || borrow == 0);
    ct_select4(use_diff, diff, res)
}

/// Element of `GF(p)` stored in Montgomery form.
#[derive(Debug, Clone, Copy, Default)]
struct Fp([u64; 4]);

impl Fp {
    const ZERO: Self = Self([0; 4]);
    const ONE: Self = Self(P_ONE);

    fn from_be_checked(b: &[u8; 32]) -> Option<Self> {
        let l = limbs_from_be(b);
        if !is_lt(l, P) {
            return None;
        }
        Some(Self(mont_mul4(l, P_R2, P, P_N0_INV)))
    }

    fn from_be_unchecked(b: &[u8; 32]) -> Self {
        Self(mont_mul4(limbs_from_be(b), P_R2, P, P_N0_INV))
    }

    fn to_be(self) -> [u8; 32] {
        limbs_to_be(mont_mul4(self.0, [1, 0, 0, 0], P, P_N0_INV))
    }

    fn add(self, rhs: Self) -> Self {
        Self(add_mod(self.0, rhs.0, P))
    }

    fn sub(self, rhs: Self) -> Self {
        Self(sub_mod(self.0, rhs.0, P))
    }

    fn double(self) -> Self {
        self.add(self)
    }

    fn mul(self, rhs: Self) -> Self {
        Self(mont_mul4(self.0, rhs.0, P, P_N0_INV))
    }

    fn sq(self) -> Self {
        self.mul(self)
    }

    /// Computes `self^(p - 2) mod p` in constant time.
    fn invert(self) -> Self {
        // p - 2 in LE limbs:
        const PM2: [u64; 4] = [
            0xffff_ffff_ffff_fffd,
            0x0000_0000_ffff_ffff,
            0x0000_0000_0000_0000,
            0xffff_ffff_0000_0001,
        ];
        let mut acc = Self::ONE;
        let mut base = self;
        for limb in PM2 {
            for bit in 0..64 {
                let prod = acc.mul(base);
                acc = Self(ct_select4(((limb >> bit) & 1) as u8, prod.0, acc.0));
                base = base.sq();
            }
        }
        acc
    }

    fn eq_fp(self, other: Self) -> bool {
        ct_eq(&self.to_be(), &other.to_be())
    }
}

/// Scalar modulo `n` stored in Montgomery form.
#[derive(Debug, Clone, Copy, Default)]
struct Fn256([u64; 4]);

impl Fn256 {
    const ONE: Self = Self(N_ONE);

    fn from_be_checked(b: &[u8; 32]) -> Option<Self> {
        let l = limbs_from_be(b);
        if l == [0; 4] || !is_lt(l, N) {
            return None;
        }
        Some(Self(mont_mul4(l, N_R2, N, N_N0_INV)))
    }

    fn from_be_mod_n(b: &[u8; 32]) -> Self {
        let l = limbs_from_be(b);
        let (diff, borrow) = sub_limbs(l, N);
        let reduced = ct_select4(u8::from(borrow == 0), diff, l);
        Self(mont_mul4(reduced, N_R2, N, N_N0_INV))
    }

    fn to_be(self) -> [u8; 32] {
        limbs_to_be(mont_mul4(self.0, [1, 0, 0, 0], N, N_N0_INV))
    }

    fn is_zero(self) -> bool {
        self.0 == [0; 4]
    }

    fn add(self, rhs: Self) -> Self {
        Self(add_mod(self.0, rhs.0, N))
    }

    fn mul(self, rhs: Self) -> Self {
        Self(mont_mul4(self.0, rhs.0, N, N_N0_INV))
    }

    fn sq(self) -> Self {
        self.mul(self)
    }

    /// Computes `self^(n - 2) mod n` in constant time.
    fn invert(self) -> Self {
        const NM2: [u64; 4] = [
            0xf3b9_cac2_fc63_254f,
            0xbce6_faad_a717_9e84,
            0xffff_ffff_ffff_ffff,
            0xffff_ffff_0000_0000,
        ];
        let mut acc = Self::ONE;
        let mut base = self;
        for limb in NM2 {
            for bit in 0..64 {
                let prod = acc.mul(base);
                acc = Self(ct_select4(((limb >> bit) & 1) as u8, prod.0, acc.0));
                base = base.sq();
            }
        }
        acc
    }
}

/// Projective point `(X, Y, Z)` on P-256 (`a = -3`).
#[derive(Debug, Clone, Copy)]
struct Point {
    x: Fp,
    y: Fp,
    z: Fp,
}

impl Point {
    const IDENTITY: Self = Self {
        x: Fp::ZERO,
        y: Fp::ONE,
        z: Fp::ZERO,
    };

    fn generator() -> Self {
        Self {
            x: Fp::from_be_unchecked(&GX_BE),
            y: Fp::from_be_unchecked(&GY_BE),
            z: Fp::ONE,
        }
    }

    fn cselect(choice: u8, a: Self, b: Self) -> Self {
        Self {
            x: Fp(ct_select4(choice, a.x.0, b.x.0)),
            y: Fp(ct_select4(choice, a.y.0, b.y.0)),
            z: Fp(ct_select4(choice, a.z.0, b.z.0)),
        }
    }

    /// Renes–Costello–Batina (2015) Algorithm 4 complete projective addition
    /// for short Weierstrass curves with `a = -3`. Zero exception cases!
    fn add(self, q: Self) -> Self {
        let b = Fp::from_be_unchecked(&B_BE);
        let b3 = b.double().add(b);

        let t0 = self.x.mul(q.x);
        let t1 = self.y.mul(q.y);
        let t2 = self.z.mul(q.z);
        let t3 = self.x.add(self.y);
        let t4 = q.x.add(q.y);
        let t3 = t3.mul(t4);
        let t4 = t0.add(t1);
        let t3 = t3.sub(t4);
        let t4 = self.y.add(self.z);
        let x3 = q.y.add(q.z);
        let t4 = t4.mul(x3);
        let x3 = t1.add(t2);
        let t4 = t4.sub(x3);
        let x3 = self.x.add(self.z);
        let y3 = q.x.add(q.z);
        let x3 = x3.mul(y3);
        let y3 = t0.add(t2);
        let y3 = x3.sub(y3);
        let z3 = b.mul(t2);
        let x3 = y3.sub(z3);
        let z3 = x3.double();
        let x3 = x3.add(z3);
        let z3 = t1.sub(x3);
        let x3 = t1.add(x3);
        let y3 = b.mul(y3);
        let t1 = t2.double();
        let t2 = t1.add(t2);
        let y3 = y3.sub(t2);
        let y3 = y3.sub(t0);
        let t1 = y3.double();
        let y3 = t1.add(y3);
        let t1 = t0.double();
        let t0 = t1.add(t0);
        let t0 = t0.sub(t2);
        let t1 = t4.mul(y3);
        let t2 = t0.mul(y3);
        let y3 = x3.mul(z3);
        let y3 = y3.add(t2);
        let x3 = t3.mul(x3);
        let x3 = x3.sub(t1);
        let z3 = t4.mul(z3);
        let t1 = t3.mul(t0);
        let z3 = z3.add(t1);
        let _ = b3;
        Self { x: x3, y: y3, z: z3 }
    }

    fn double(self) -> Self {
        self.add(self)
    }

    /// Constant-time scalar multiplication with 32-byte big-endian scalar.
    fn scalar_mul(self, scalar_be: &[u8; 32]) -> Self {
        let mut r = Self::IDENTITY;
        let mut p = self;
        for byte_idx in (0..32).rev() {
            let byte = scalar_be[byte_idx];
            for bit in 0..8 {
                let sum = r.add(p);
                r = Self::cselect((byte >> bit) & 1, sum, r);
                p = p.double();
            }
        }
        r
    }

    /// Parses an uncompressed SEC1 point (`0x04 || x || y`) and verifies it
    /// lies on P-256 (`y^2 = x^3 - 3x + b mod p`).
    fn from_uncompressed(bytes: &[u8]) -> Option<Self> {
        if bytes.len() != 65 || bytes[0] != 0x04 {
            return None;
        }
        let xb: [u8; 32] = bytes[1..33].try_into().ok()?;
        let yb: [u8; 32] = bytes[33..65].try_into().ok()?;
        let x = Fp::from_be_checked(&xb)?;
        let y = Fp::from_be_checked(&yb)?;
        let b = Fp::from_be_unchecked(&B_BE);
        let lhs = y.sq();
        let x3 = x.sq().mul(x);
        let three_x = x.double().add(x);
        let rhs = x3.sub(three_x).add(b);
        if !lhs.eq_fp(rhs) {
            return None;
        }
        Some(Self { x, y, z: Fp::ONE })
    }

    fn to_affine(self) -> Option<([u8; 32], [u8; 32])> {
        if self.z.0 == [0; 4] {
            return None;
        }
        let inv = self.z.invert();
        Some((self.x.mul(inv).to_be(), self.y.mul(inv).to_be()))
    }

    fn to_uncompressed(self) -> Option<[u8; 65]> {
        let (x, y) = self.to_affine()?;
        let mut out = [0u8; 65];
        out[0] = 0x04;
        out[1..33].copy_from_slice(&x);
        out[33..65].copy_from_slice(&y);
        Some(out)
    }
}

/// Derives the 65-byte uncompressed SEC1 P-256 public key from a 32-byte
/// big-endian private scalar (`1 <= secret < n`).
#[must_use]
pub fn p256_public_key(secret: &[u8; 32]) -> Option<[u8; 65]> {
    let _ = Fn256::from_be_checked(secret)?;
    Point::generator().scalar_mul(secret).to_uncompressed()
}

/// Computes the 32-byte P-256 ECDH shared secret (`x`-coordinate) from a
/// 32-byte private scalar and a 65-byte uncompressed SEC1 peer public key.
#[must_use]
pub fn p256_ecdh(secret: &[u8; 32], peer_public: &[u8]) -> Option<[u8; 32]> {
    let _ = Fn256::from_be_checked(secret)?;
    let peer = Point::from_uncompressed(peer_public)?;
    let (x, _) = peer.scalar_mul(secret).to_affine()?;
    Some(x)
}

/// RFC 6979 deterministic nonce generation for P-256 + SHA-256.
fn rfc6979_k(secret: &[u8; 32], h1: &[u8; 32]) -> [u8; 32] {
    let h1_reduced = Fn256::from_be_mod_n(h1).to_be();
    let mut v = [0x01u8; 32];
    let mut k = [0x00u8; 32];

    let mut hm = HmacSha256::new(&k);
    hm.update(&v);
    hm.update(&[0x00]);
    hm.update(secret);
    hm.update(&h1_reduced);
    k = hm.finalize();

    let mut hv = HmacSha256::new(&k);
    hv.update(&v);
    v = hv.finalize();

    let mut hm2 = HmacSha256::new(&k);
    hm2.update(&v);
    hm2.update(&[0x01]);
    hm2.update(secret);
    hm2.update(&h1_reduced);
    k = hm2.finalize();

    let mut hv2 = HmacSha256::new(&k);
    hv2.update(&v);
    v = hv2.finalize();

    loop {
        let mut hv3 = HmacSha256::new(&k);
        hv3.update(&v);
        v = hv3.finalize();
        if Fn256::from_be_checked(&v).is_some() {
            let out = v;
            zeroize(&mut k);
            zeroize(&mut v);
            return out;
        }
        let mut hm3 = HmacSha256::new(&k);
        hm3.update(&v);
        hm3.update(&[0x00]);
        k = hm3.finalize();
        let mut hv4 = HmacSha256::new(&k);
        hv4.update(&v);
        v = hv4.finalize();
    }
}

/// Signs `msg` with ECDSA-P256-SHA256 using RFC 6979 deterministic nonces,
/// returning the raw 64-byte `(r || s)` signature.
#[must_use]
#[allow(clippy::many_single_char_names)]
pub fn p256_ecdsa_sign_raw(secret: &[u8; 32], msg: &[u8]) -> Option<[u8; 64]> {
    let d = Fn256::from_be_checked(secret)?;
    let hash = sha256(msg);
    let z = Fn256::from_be_mod_n(&hash);
    let mut k_bytes = rfc6979_k(secret, &hash);
    let k = Fn256::from_be_checked(&k_bytes)?;
    let (rx, _) = Point::generator().scalar_mul(&k_bytes).to_affine()?;
    zeroize(&mut k_bytes);

    let r = Fn256::from_be_mod_n(&rx);
    if r.is_zero() {
        return None;
    }
    let s = k.invert().mul(z.add(r.mul(d)));
    if s.is_zero() {
        return None;
    }
    let mut sig = [0u8; 64];
    sig[..32].copy_from_slice(&r.to_be());
    sig[32..64].copy_from_slice(&s.to_be());
    Some(sig)
}

/// Encodes a raw 64-byte `(r || s)` ECDSA signature into ASN.1 DER `SEQUENCE { INTEGER r, INTEGER s }`.
#[must_use]
pub fn p256_ecdsa_raw_to_der(raw: &[u8; 64]) -> Vec<u8> {
    fn encode_int(bytes: &[u8], out: &mut Vec<u8>) {
        let mut i = 0;
        while i + 1 < bytes.len() && bytes[i] == 0 {
            i += 1;
        }
        let slice = &bytes[i..];
        let pad = usize::from(slice[0] >= 0x80);
        out.push(0x02);
        #[allow(clippy::cast_possible_truncation)]
        out.push((slice.len() + pad) as u8);
        if pad == 1 {
            out.push(0x00);
        }
        out.extend_from_slice(slice);
    }
    let mut body = Vec::with_capacity(70);
    encode_int(&raw[..32], &mut body);
    encode_int(&raw[32..64], &mut body);
    let mut der = Vec::with_capacity(body.len() + 2);
    der.push(0x30);
    #[allow(clippy::cast_possible_truncation)]
    der.push(body.len() as u8);
    der.extend_from_slice(&body);
    der
}

/// Verifies a raw 64-byte `(r || s)` ECDSA-P256 signature over pre-hashed `digest` (32 bytes).
#[must_use]
#[allow(clippy::many_single_char_names)]
pub fn p256_ecdsa_verify_prehash_raw(public_key: &[u8], digest: &[u8; 32], sig: &[u8; 64]) -> bool {
    let Some(q) = Point::from_uncompressed(public_key) else {
        return false;
    };
    let r_bytes: [u8; 32] = sig[..32].try_into().expect("32");
    let s_bytes: [u8; 32] = sig[32..64].try_into().expect("32");
    let Some(r) = Fn256::from_be_checked(&r_bytes) else {
        return false;
    };
    let Some(s) = Fn256::from_be_checked(&s_bytes) else {
        return false;
    };

    let z = Fn256::from_be_mod_n(digest);
    let w = s.invert();
    let u1 = z.mul(w).to_be();
    let u2 = r.mul(w).to_be();
    let pt = Point::generator().scalar_mul(&u1).add(q.scalar_mul(&u2));
    let Some((x, _)) = pt.to_affine() else {
        return false;
    };
    let v = Fn256::from_be_mod_n(&x);
    ct_eq(&v.to_be(), &r.to_be())
}

/// Verifies an ECDSA-P256-SHA256 signature in raw 64-byte `(r || s)` format.
#[must_use]
pub fn p256_ecdsa_verify_raw(public_key: &[u8], msg: &[u8], sig: &[u8; 64]) -> bool {
    p256_ecdsa_verify_prehash_raw(public_key, &sha256(msg), sig)
}

/// Verifies an ECDSA-P256-SHA256 signature in ASN.1 DER format.
#[must_use]
pub fn p256_ecdsa_verify_der(public_key: &[u8], msg: &[u8], der_sig: &[u8]) -> bool {
    let Some(raw) = der_to_raw_ecdsa(der_sig) else {
        return false;
    };
    p256_ecdsa_verify_raw(public_key, msg, &raw)
}

/// Verifies an ECDSA-P256-SHA384 signature in ASN.1 DER format (leftmost 256 bits of SHA-384).
#[must_use]
pub fn p256_ecdsa_verify_sha384_der(public_key: &[u8], msg: &[u8], der_sig: &[u8]) -> bool {
    let Some(raw) = der_to_raw_ecdsa(der_sig) else {
        return false;
    };
    let h = crate::sha2::sha384(msg);
    let trunc: [u8; 32] = h[..32].try_into().expect("32");
    p256_ecdsa_verify_prehash_raw(public_key, &trunc, &raw)
}

fn der_to_raw_ecdsa(der: &[u8]) -> Option<[u8; 64]> {
    if der.len() < 8 || der[0] != 0x30 {
        return None;
    }
    let total_len = usize::from(der[1]);
    if total_len + 2 != der.len() {
        return None;
    }
    let mut pos = 2usize;
    let mut read_int = |out: &mut [u8; 32]| -> Option<()> {
        if pos + 2 > der.len() || der[pos] != 0x02 {
            return None;
        }
        let len = usize::from(der[pos + 1]);
        pos += 2;
        if len == 0 || pos + len > der.len() {
            return None;
        }
        let mut slice = &der[pos..pos + len];
        pos += len;
        // Reject negative integers or non-minimal leading zeroes.
        if slice[0] & 0x80 != 0 {
            return None;
        }
        if slice.len() > 1 && slice[0] == 0x00 {
            if slice[1] & 0x80 == 0 {
                return None;
            }
            slice = &slice[1..];
        }
        if slice.len() > 32 {
            return None;
        }
        out[32 - slice.len()..].copy_from_slice(slice);
        Some(())
    };
    let mut r = [0u8; 32];
    let mut s = [0u8; 32];
    read_int(&mut r)?;
    read_int(&mut s)?;
    if pos != der.len() {
        return None;
    }
    let mut raw = [0u8; 64];
    raw[..32].copy_from_slice(&r);
    raw[32..64].copy_from_slice(&s);
    Some(raw)
}

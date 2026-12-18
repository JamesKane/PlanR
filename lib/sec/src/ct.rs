//! Constant-time primitives and zeroize-on-drop secret buffers.

use core::fmt;
use core::hint::black_box;
use core::sync::atomic::{Ordering, compiler_fence};

/// Constant-time equality for equal-length byte slices.
/// Returns `false` immediately only when `a.len() != b.len()` (lengths are public).
#[must_use]
pub fn ct_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let mut diff = 0u8;
    for (&x, &y) in a.iter().zip(b.iter()) {
        diff |= x ^ y;
    }
    black_box(diff) == 0
}

/// Constant-time select: returns `a` if `choice == 1`, `b` if `choice == 0`.
#[must_use]
#[inline]
pub fn ct_select_u8(choice: u8, a: u8, b: u8) -> u8 {
    let mask = 0u8.wrapping_sub(black_box(choice & 1));
    (a & mask) | (b & !mask)
}

/// Constant-time select for `u32`: returns `a` if `choice == 1`, `b` if `choice == 0`.
#[must_use]
#[inline]
pub fn ct_select_u32(choice: u8, a: u32, b: u32) -> u32 {
    let mask = 0u32.wrapping_sub(u32::from(black_box(choice & 1)));
    (a & mask) | (b & !mask)
}

/// Constant-time select for `u64`: returns `a` if `choice == 1`, `b` if `choice == 0`.
#[must_use]
#[inline]
pub fn ct_select_u64(choice: u8, a: u64, b: u64) -> u64 {
    let mask = 0u64.wrapping_sub(u64::from(black_box(choice & 1)));
    (a & mask) | (b & !mask)
}

/// Constant-time conditional swap of two equal-length byte slices when `choice == 1`.
pub fn ct_cswap(choice: u8, a: &mut [u8], b: &mut [u8]) {
    let mask = 0u8.wrapping_sub(black_box(choice & 1));
    for (x, y) in a.iter_mut().zip(b.iter_mut()) {
        let t = (*x ^ *y) & mask;
        *x ^= t;
        *y ^= t;
    }
}

/// Overwrites `buf` with zeroes using volatile writes so the compiler cannot
/// dead-store-eliminate scrubbing secret material.
pub fn zeroize(buf: &mut [u8]) {
    for b in buf.iter_mut() {
        // SAFETY: `b` is a valid, aligned, mutable reference to a `u8`.
        unsafe { core::ptr::write_volatile(b, 0) };
    }
    compiler_fence(Ordering::SeqCst);
}

/// Fixed-size secret byte array that scrubs itself on drop and never prints
/// its contents in [`fmt::Debug`].
#[derive(Clone, PartialEq, Eq)]
pub struct Secret<const N: usize>([u8; N]);

impl<const N: usize> Secret<N> {
    #[must_use]
    pub const fn new(bytes: [u8; N]) -> Self {
        Self(bytes)
    }

    #[must_use]
    pub const fn as_bytes(&self) -> &[u8; N] {
        &self.0
    }

    pub fn as_mut_bytes(&mut self) -> &mut [u8; N] {
        &mut self.0
    }
}

impl<const N: usize> Drop for Secret<N> {
    fn drop(&mut self) {
        zeroize(&mut self.0);
    }
}

impl<const N: usize> fmt::Debug for Secret<N> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "Secret<{N}>([REDACTED])")
    }
}

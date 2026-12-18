//! Kernel cryptographic pseudo-random number generator (CSPRNG).
//!
//! Built on RFC 8439 `ChaCha20` with fast key erasure (backtracking resistance),
//! seeded from CPU hardware RNG (`RDRAND` on amd64, `RNDR` on arm64 when
//! available), high-resolution counter/RTC jitter, and `virtio-rng`.
//! Exposed to user space via both `#c/random` and `Sys::Getrandom` (Q7).

use core::sync::atomic::{AtomicBool, Ordering};

use crate::port::devrtc;
use crate::port::lock::SpinLock;

const CHACHA_CONST: [u32; 4] = [0x6170_7865, 0x3320_646e, 0x7962_2d32, 0x6b20_6574];

struct RngState {
    key: [u8; 32],
    reseed_ctr: u64,
    seeded: bool,
}

impl RngState {
    const fn new() -> Self {
        Self {
            key: [0u8; 32],
            reseed_ctr: 0,
            seeded: false,
        }
    }

    fn ensure_seeded(&mut self) {
        if self.seeded {
            return;
        }
        self.seeded = true;
        let mut seed = [0u8; 64];
        seed[0..8].copy_from_slice(&devrtc::nanoseconds().to_le_bytes());
        seed[8..16].copy_from_slice(&crate::arch::counter().to_le_bytes());
        for chunk in seed[16..64].as_chunks_mut::<8>().0 {
            let v = crate::arch::hw_random_u64()
                .unwrap_or_else(|| crate::arch::counter().rotate_left(13) ^ 0x9e37_79b9_7f4a_7c15);
            chunk.copy_from_slice(&v.to_le_bytes());
        }
        self.mix(&seed);
    }

    /// Absorbs arbitrary entropy bytes into the 256-bit key using `ChaCha20`
    /// permutation blocks (sponge-like mixing).
    fn mix(&mut self, bytes: &[u8]) {
        self.reseed_ctr = self.reseed_ctr.wrapping_add(1);
        let mut nonce = [0u8; 12];
        nonce[0..8].copy_from_slice(&self.reseed_ctr.to_le_bytes());
        nonce[8..12].copy_from_slice(&crate::arch::counter().to_le_bytes()[..4]);

        let mut blk_ctr = 0u32;
        for chunk in bytes.chunks(32) {
            let mut mixed = self.key;
            for (k, &b) in mixed.iter_mut().zip(chunk) {
                *k ^= b;
            }
            let block = chacha20_block(&mixed, blk_ctr, &nonce);
            self.key.copy_from_slice(&block[..32]);
            blk_ctr = blk_ctr.wrapping_add(1);
        }
        if bytes.is_empty() {
            let block = chacha20_block(&self.key, 0, &nonce);
            self.key.copy_from_slice(&block[..32]);
        }
    }

    /// Generates `out.len()` CSPRNG bytes and immediately rotates `self.key`
    /// (fast key erasure) so past outputs cannot be recovered.
    fn fill(&mut self, out: &mut [u8]) {
        self.ensure_seeded();
        // Opportunistically mix CPU hardware entropy if available.
        if let Some(hw) = crate::arch::hw_random_u64() {
            let mut extra = [0u8; 16];
            extra[0..8].copy_from_slice(&hw.to_le_bytes());
            extra[8..16].copy_from_slice(&crate::arch::counter().to_le_bytes());
            self.mix(&extra);
        } else {
            self.reseed_ctr = self.reseed_ctr.wrapping_add(1);
        }

        let mut nonce = [0u8; 12];
        nonce[0..8].copy_from_slice(&self.reseed_ctr.to_le_bytes());
        nonce[8..12].copy_from_slice(&crate::arch::counter().to_le_bytes()[..4]);

        // Block 0 produces the next key (fast key erasure); blocks 1.. produce output.
        let next_key_blk = chacha20_block(&self.key, 0, &nonce);
        let mut ctr = 1u32;
        for chunk in out.chunks_mut(64) {
            let blk = chacha20_block(&self.key, ctr, &nonce);
            chunk.copy_from_slice(&blk[..chunk.len()]);
            ctr = ctr.wrapping_add(1);
            if ctr == 0 {
                self.key.copy_from_slice(&next_key_blk[..32]);
                self.reseed_ctr = self.reseed_ctr.wrapping_add(1);
                nonce[0..8].copy_from_slice(&self.reseed_ctr.to_le_bytes());
                ctr = 1;
            }
        }
        self.key.copy_from_slice(&next_key_blk[..32]);
    }
}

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

fn chacha20_block(key: &[u8; 32], counter: u32, nonce: &[u8; 12]) -> [u8; 64] {
    let mut state = [0u32; 16];
    state[0..4].copy_from_slice(&CHACHA_CONST);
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

static RNG: SpinLock<RngState> = SpinLock::new(RngState::new());
static VIRTIO_SEEDED: AtomicBool = AtomicBool::new(false);

/// Seeds the kernel CSPRNG from CPU hardware RNG and boot clock jitter.
pub(crate) fn init() {
    RNG.lock().ensure_seeded();
    let hw = if crate::arch::hw_random_u64().is_some() {
        "hw-rng"
    } else {
        "counter-jitter"
    };
    crate::println!("rng: ChaCha20 CSPRNG ready ({hw})");
}

/// Mixes external entropy (e.g. from `virtio-rng`) into the CSPRNG pool.
pub(crate) fn mix_entropy(seed: &[u8]) {
    let mut g = RNG.lock();
    g.ensure_seeded();
    g.mix(seed);
}

/// Records that a `virtio-rng` device contributed hardware entropy.
pub(crate) fn mark_virtio_seeded() {
    VIRTIO_SEEDED.store(true, Ordering::Release);
}

/// Returns true if `virtio-rng` has seeded the CSPRNG.
pub(crate) fn virtio_seeded() -> bool {
    VIRTIO_SEEDED.load(Ordering::Acquire)
}

/// Fills `out` with cryptographically strong pseudo-random bytes.
pub(crate) fn fill_bytes(out: &mut [u8]) {
    if out.is_empty() {
        return;
    }
    RNG.lock().fill(out);
}

//! FIPS 202 SHA-3 family (`Keccak-f[1600]`): SHA3-256 and SHA3-512.

const RC: [u64; 24] = [
    0x0000_0000_0000_0001,
    0x0000_0000_0000_8082,
    0x8000_0000_0000_808a,
    0x8000_0000_8000_8000,
    0x0000_0000_0000_808b,
    0x0000_0000_8000_0001,
    0x8000_0000_8000_8081,
    0x8000_0000_0000_8009,
    0x0000_0000_0000_008a,
    0x0000_0000_0000_0088,
    0x0000_0000_8000_8009,
    0x0000_0000_8000_000a,
    0x0000_0000_8000_808b,
    0x8000_0000_0000_008b,
    0x8000_0000_0000_8089,
    0x8000_0000_0000_8003,
    0x8000_0000_0000_8002,
    0x8000_0000_0000_0080,
    0x0000_0000_0000_800a,
    0x8000_0000_8000_000a,
    0x8000_0000_8000_8081,
    0x8000_0000_0000_8080,
    0x0000_0000_8000_0001,
    0x8000_0000_8000_8008,
];

const RHO: [u32; 24] = [
    1, 3, 6, 10, 15, 21, 28, 36, 45, 55, 2, 14, 27, 41, 56, 8, 25, 43, 62, 18, 39, 61, 20, 44,
];

const PI: [usize; 24] = [
    10, 7, 11, 17, 18, 3, 5, 16, 8, 21, 24, 4, 15, 23, 19, 13, 12, 2, 20, 14, 22, 9, 6, 1,
];

fn keccak_f1600(a: &mut [u64; 25]) {
    for &rc in &RC {
        // Theta
        let mut c = [0u64; 5];
        for x in 0..5 {
            c[x] = a[x] ^ a[x + 5] ^ a[x + 10] ^ a[x + 15] ^ a[x + 20];
        }
        for x in 0..5 {
            let d = c[(x + 4) % 5] ^ c[(x + 1) % 5].rotate_left(1);
            for y in 0..5 {
                a[x + 5 * y] ^= d;
            }
        }
        // Rho and Pi
        let mut cur = a[1];
        for i in 0..24 {
            let j = PI[i];
            let tmp = a[j];
            a[j] = cur.rotate_left(RHO[i]);
            cur = tmp;
        }
        // Chi
        for y in 0..5 {
            let row = [a[5 * y], a[5 * y + 1], a[5 * y + 2], a[5 * y + 3], a[5 * y + 4]];
            for x in 0..5 {
                a[5 * y + x] = row[x] ^ ((!row[(x + 1) % 5]) & row[(x + 2) % 5]);
            }
        }
        // Iota
        a[0] ^= rc;
    }
}

#[derive(Debug, Clone)]
struct Sponge<const RATE: usize> {
    state: [u64; 25],
    pos: usize,
}

impl<const RATE: usize> Sponge<RATE> {
    const fn new() -> Self {
        Self {
            state: [0u64; 25],
            pos: 0,
        }
    }

    fn absorb(&mut self, data: &[u8]) {
        for &b in data {
            self.state[self.pos / 8] ^= u64::from(b) << ((self.pos % 8) * 8);
            self.pos += 1;
            if self.pos == RATE {
                keccak_f1600(&mut self.state);
                self.pos = 0;
            }
        }
    }

    fn squeeze_sha3(&mut self, out: &mut [u8]) {
        // FIPS 202 domain separation suffix 0x06, pad10*1 ending with 0x80.
        self.state[self.pos / 8] ^= 0x06u64 << ((self.pos % 8) * 8);
        self.state[(RATE - 1) / 8] ^= 0x80u64 << (((RATE - 1) % 8) * 8);
        keccak_f1600(&mut self.state);

        let mut i = 0usize;
        while i < out.len() {
            let take = RATE.min(out.len() - i);
            for j in 0..take {
                out[i + j] = self.state[j / 8].to_le_bytes()[j % 8];
            }
            i += take;
            if i < out.len() {
                keccak_f1600(&mut self.state);
            }
        }
    }
}

/// Incremental SHA3-256 hasher (rate = 136 bytes).
#[derive(Debug, Clone)]
pub struct Sha3_256(Sponge<136>);

impl Default for Sha3_256 {
    fn default() -> Self {
        Self::new()
    }
}

impl Sha3_256 {
    #[must_use]
    pub const fn new() -> Self {
        Self(Sponge::new())
    }

    pub fn update(&mut self, data: &[u8]) {
        self.0.absorb(data);
    }

    #[must_use]
    pub fn finalize(mut self) -> [u8; 32] {
        let mut out = [0u8; 32];
        self.0.squeeze_sha3(&mut out);
        out
    }
}

/// One-shot SHA3-256 digest.
#[must_use]
pub fn sha3_256(data: &[u8]) -> [u8; 32] {
    let mut h = Sha3_256::new();
    h.update(data);
    h.finalize()
}

/// Incremental SHA3-512 hasher (rate = 72 bytes).
#[derive(Debug, Clone)]
pub struct Sha3_512(Sponge<72>);

impl Default for Sha3_512 {
    fn default() -> Self {
        Self::new()
    }
}

impl Sha3_512 {
    #[must_use]
    pub const fn new() -> Self {
        Self(Sponge::new())
    }

    pub fn update(&mut self, data: &[u8]) {
        self.0.absorb(data);
    }

    #[must_use]
    pub fn finalize(mut self) -> [u8; 64] {
        let mut out = [0u8; 64];
        self.0.squeeze_sha3(&mut out);
        out
    }
}

/// One-shot SHA3-512 digest.
#[must_use]
pub fn sha3_512(data: &[u8]) -> [u8; 64] {
    let mut h = Sha3_512::new();
    h.update(data);
    h.finalize()
}

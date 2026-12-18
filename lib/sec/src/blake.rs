//! `BLAKE2b`, `BLAKE2s` (RFC 7693), and `BLAKE3` cryptographic hash functions.

const SIGMA: [[usize; 16]; 10] = [
    [0, 1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15],
    [14, 10, 4, 8, 9, 15, 13, 6, 1, 12, 0, 2, 11, 7, 5, 3],
    [11, 8, 12, 0, 5, 2, 15, 13, 10, 14, 3, 6, 7, 1, 9, 4],
    [7, 9, 3, 1, 13, 12, 11, 14, 2, 6, 5, 10, 4, 0, 15, 8],
    [9, 0, 5, 7, 2, 4, 10, 15, 14, 1, 11, 12, 6, 8, 3, 13],
    [2, 12, 6, 10, 0, 11, 8, 3, 4, 13, 7, 5, 15, 14, 1, 9],
    [12, 5, 1, 15, 14, 13, 4, 10, 0, 7, 6, 3, 9, 2, 8, 11],
    [13, 11, 7, 14, 12, 1, 3, 9, 5, 0, 15, 4, 8, 6, 2, 10],
    [6, 15, 14, 9, 11, 3, 0, 8, 12, 2, 13, 7, 1, 4, 10, 5],
    [10, 2, 8, 4, 7, 6, 1, 5, 15, 11, 9, 14, 3, 12, 13, 0],
];

// ---- BLAKE2b (RFC 7693) ----

const IV2B: [u64; 8] = [
    0x6a09_e667_f3bc_c908,
    0xbb67_ae85_84ca_a73b,
    0x3c6e_f372_fe94_f82b,
    0xa54f_f53a_5f1d_36f1,
    0x510e_527f_ade6_82d1,
    0x9b05_688c_2b3e_6c1f,
    0x1f83_d9ab_fb41_bd6b,
    0x5be0_cd19_137e_2179,
];

/// Incremental `BLAKE2b` hasher (1..=64 byte output, optional 0..=64 byte key).
#[derive(Debug, Clone)]
pub struct Blake2b {
    h: [u64; 8],
    t: u128,
    buf: [u8; 128],
    buf_len: usize,
    out_len: usize,
}

impl Blake2b {
    /// Creates a `BLAKE2b` hasher with output length `out_len` (clamped to `1..=64`)
    /// and optional `key` (at most 64 bytes).
    #[must_use]
    pub fn new(out_len: usize, key: &[u8]) -> Self {
        let out_len = out_len.clamp(1, 64);
        let key_len = key.len().min(64);
        let mut h = IV2B;
        h[0] ^= 0x0101_0000 ^ ((key_len as u64) << 8) ^ (out_len as u64);
        let mut st = Self {
            h,
            t: 0,
            buf: [0u8; 128],
            buf_len: 0,
            out_len,
        };
        if key_len > 0 {
            let mut blk = [0u8; 128];
            blk[..key_len].copy_from_slice(&key[..key_len]);
            st.update(&blk);
        }
        st
    }

    pub fn update(&mut self, mut data: &[u8]) {
        while !data.is_empty() {
            if self.buf_len == 128 {
                self.t = self.t.wrapping_add(128);
                let blk = self.buf;
                compress2b(&mut self.h, &blk, self.t, false);
                self.buf_len = 0;
            }
            let take = (128 - self.buf_len).min(data.len());
            self.buf[self.buf_len..self.buf_len + take].copy_from_slice(&data[..take]);
            self.buf_len += take;
            data = &data[take..];
        }
    }

    /// Writes the digest into `out` (at least `out_len` bytes).
    pub fn finalize_into(mut self, out: &mut [u8]) {
        self.t = self.t.wrapping_add(self.buf_len as u128);
        self.buf[self.buf_len..128].fill(0);
        let blk = self.buf;
        compress2b(&mut self.h, &blk, self.t, true);
        let mut full = [0u8; 64];
        for (i, &w) in self.h.iter().enumerate() {
            full[i * 8..i * 8 + 8].copy_from_slice(&w.to_le_bytes());
        }
        let n = out.len().min(self.out_len);
        out[..n].copy_from_slice(&full[..n]);
    }
}

#[allow(clippy::many_single_char_names)]
fn g2b(v: &mut [u64; 16], a: usize, b: usize, c: usize, d: usize, x: u64, y: u64) {
    v[a] = v[a].wrapping_add(v[b]).wrapping_add(x);
    v[d] = (v[d] ^ v[a]).rotate_right(32);
    v[c] = v[c].wrapping_add(v[d]);
    v[b] = (v[b] ^ v[c]).rotate_right(24);
    v[a] = v[a].wrapping_add(v[b]).wrapping_add(y);
    v[d] = (v[d] ^ v[a]).rotate_right(16);
    v[c] = v[c].wrapping_add(v[d]);
    v[b] = (v[b] ^ v[c]).rotate_right(63);
}

#[allow(clippy::many_single_char_names)]
fn compress2b(h: &mut [u64; 8], block: &[u8; 128], t: u128, last: bool) {
    let mut m = [0u64; 16];
    for i in 0..16 {
        let b: [u8; 8] = block[i * 8..i * 8 + 8].try_into().expect("8 bytes");
        m[i] = u64::from_le_bytes(b);
    }
    let mut v = [0u64; 16];
    v[0..8].copy_from_slice(h);
    v[8..16].copy_from_slice(&IV2B);
    #[allow(clippy::cast_possible_truncation)]
    {
        v[12] ^= t as u64;
        v[13] ^= (t >> 64) as u64;
    }
    if last {
        v[14] = !v[14];
    }
    for r in 0..12 {
        let s = &SIGMA[r % 10];
        g2b(&mut v, 0, 4, 8, 12, m[s[0]], m[s[1]]);
        g2b(&mut v, 1, 5, 9, 13, m[s[2]], m[s[3]]);
        g2b(&mut v, 2, 6, 10, 14, m[s[4]], m[s[5]]);
        g2b(&mut v, 3, 7, 11, 15, m[s[6]], m[s[7]]);
        g2b(&mut v, 0, 5, 10, 15, m[s[8]], m[s[9]]);
        g2b(&mut v, 1, 6, 11, 12, m[s[10]], m[s[11]]);
        g2b(&mut v, 2, 7, 8, 13, m[s[12]], m[s[13]]);
        g2b(&mut v, 3, 4, 9, 14, m[s[14]], m[s[15]]);
    }
    for i in 0..8 {
        h[i] ^= v[i] ^ v[i + 8];
    }
}

/// One-shot unkeyed BLAKE2b-512.
#[must_use]
pub fn blake2b_512(data: &[u8]) -> [u8; 64] {
    let mut st = Blake2b::new(64, &[]);
    st.update(data);
    let mut out = [0u8; 64];
    st.finalize_into(&mut out);
    out
}

// ---- BLAKE2s (RFC 7693) ----

const IV2S: [u32; 8] = [
    0x6a09_e667,
    0xbb67_ae85,
    0x3c6e_f372,
    0xa54f_f53a,
    0x510e_527f,
    0x9b05_688c,
    0x1f83_d9ab,
    0x5be0_cd19,
];

/// Incremental BLAKE2s hasher (1..=32 byte output, optional 0..=32 byte key).
#[derive(Debug, Clone)]
pub struct Blake2s {
    h: [u32; 8],
    t: u64,
    buf: [u8; 64],
    buf_len: usize,
    out_len: usize,
}

impl Blake2s {
    #[must_use]
    pub fn new(out_len: usize, key: &[u8]) -> Self {
        let out_len = out_len.clamp(1, 32);
        let key_len = key.len().min(32);
        let mut h = IV2S;
        #[allow(clippy::cast_possible_truncation)]
        {
            h[0] ^= 0x0101_0000 ^ ((key_len as u32) << 8) ^ (out_len as u32);
        }
        let mut st = Self {
            h,
            t: 0,
            buf: [0u8; 64],
            buf_len: 0,
            out_len,
        };
        if key_len > 0 {
            let mut blk = [0u8; 64];
            blk[..key_len].copy_from_slice(&key[..key_len]);
            st.update(&blk);
        }
        st
    }

    pub fn update(&mut self, mut data: &[u8]) {
        while !data.is_empty() {
            if self.buf_len == 64 {
                self.t = self.t.wrapping_add(64);
                let blk = self.buf;
                compress2s(&mut self.h, &blk, self.t, false);
                self.buf_len = 0;
            }
            let take = (64 - self.buf_len).min(data.len());
            self.buf[self.buf_len..self.buf_len + take].copy_from_slice(&data[..take]);
            self.buf_len += take;
            data = &data[take..];
        }
    }

    pub fn finalize_into(mut self, out: &mut [u8]) {
        self.t = self.t.wrapping_add(self.buf_len as u64);
        self.buf[self.buf_len..64].fill(0);
        let blk = self.buf;
        compress2s(&mut self.h, &blk, self.t, true);
        let mut full = [0u8; 32];
        for (i, &w) in self.h.iter().enumerate() {
            full[i * 4..i * 4 + 4].copy_from_slice(&w.to_le_bytes());
        }
        let n = out.len().min(self.out_len);
        out[..n].copy_from_slice(&full[..n]);
    }
}

#[allow(clippy::many_single_char_names)]
fn g2s(v: &mut [u32; 16], a: usize, b: usize, c: usize, d: usize, x: u32, y: u32) {
    v[a] = v[a].wrapping_add(v[b]).wrapping_add(x);
    v[d] = (v[d] ^ v[a]).rotate_right(16);
    v[c] = v[c].wrapping_add(v[d]);
    v[b] = (v[b] ^ v[c]).rotate_right(12);
    v[a] = v[a].wrapping_add(v[b]).wrapping_add(y);
    v[d] = (v[d] ^ v[a]).rotate_right(8);
    v[c] = v[c].wrapping_add(v[d]);
    v[b] = (v[b] ^ v[c]).rotate_right(7);
}

fn compress2s(h: &mut [u32; 8], block: &[u8; 64], t: u64, last: bool) {
    let mut m = [0u32; 16];
    for i in 0..16 {
        let b: [u8; 4] = block[i * 4..i * 4 + 4].try_into().expect("4 bytes");
        m[i] = u32::from_le_bytes(b);
    }
    let mut v = [0u32; 16];
    v[0..8].copy_from_slice(h);
    v[8..16].copy_from_slice(&IV2S);
    #[allow(clippy::cast_possible_truncation)]
    {
        v[12] ^= t as u32;
        v[13] ^= (t >> 32) as u32;
    }
    if last {
        v[14] = !v[14];
    }
    for s in &SIGMA {
        g2s(&mut v, 0, 4, 8, 12, m[s[0]], m[s[1]]);
        g2s(&mut v, 1, 5, 9, 13, m[s[2]], m[s[3]]);
        g2s(&mut v, 2, 6, 10, 14, m[s[4]], m[s[5]]);
        g2s(&mut v, 3, 7, 11, 15, m[s[6]], m[s[7]]);
        g2s(&mut v, 0, 5, 10, 15, m[s[8]], m[s[9]]);
        g2s(&mut v, 1, 6, 11, 12, m[s[10]], m[s[11]]);
        g2s(&mut v, 2, 7, 8, 13, m[s[12]], m[s[13]]);
        g2s(&mut v, 3, 4, 9, 14, m[s[14]], m[s[15]]);
    }
    for i in 0..8 {
        h[i] ^= v[i] ^ v[i + 8];
    }
}

/// One-shot unkeyed BLAKE2s-256.
#[must_use]
pub fn blake2s_256(data: &[u8]) -> [u8; 32] {
    let mut st = Blake2s::new(32, &[]);
    st.update(data);
    let mut out = [0u8; 32];
    st.finalize_into(&mut out);
    out
}

// ---- BLAKE3 ----

const B3_CHUNK_START: u32 = 1 << 0;
const B3_CHUNK_END: u32 = 1 << 1;
const B3_PARENT: u32 = 1 << 2;
const B3_ROOT: u32 = 1 << 3;
const B3_KEYED_HASH: u32 = 1 << 4;
const B3_DERIVE_KEY_CONTEXT: u32 = 1 << 5;
const B3_DERIVE_KEY_MATERIAL: u32 = 1 << 6;

const B3_PERM: [usize; 16] = [2, 6, 3, 10, 7, 0, 4, 13, 1, 11, 12, 5, 9, 14, 15, 8];

fn b3_compress(cv: &[u32; 8], block_words: &[u32; 16], counter: u64, block_len: u32, flags: u32) -> [u32; 16] {
    #[allow(clippy::cast_possible_truncation)]
    let mut state = [
        cv[0],
        cv[1],
        cv[2],
        cv[3],
        cv[4],
        cv[5],
        cv[6],
        cv[7],
        IV2S[0],
        IV2S[1],
        IV2S[2],
        IV2S[3],
        counter as u32,
        (counter >> 32) as u32,
        block_len,
        flags,
    ];
    let mut m = *block_words;
    for r in 0..7 {
        g2s(&mut state, 0, 4, 8, 12, m[0], m[1]);
        g2s(&mut state, 1, 5, 9, 13, m[2], m[3]);
        g2s(&mut state, 2, 6, 10, 14, m[4], m[5]);
        g2s(&mut state, 3, 7, 11, 15, m[6], m[7]);
        g2s(&mut state, 0, 5, 10, 15, m[8], m[9]);
        g2s(&mut state, 1, 6, 11, 12, m[10], m[11]);
        g2s(&mut state, 2, 7, 8, 13, m[12], m[13]);
        g2s(&mut state, 3, 4, 9, 14, m[14], m[15]);
        if r < 6 {
            let mut next = [0u32; 16];
            for i in 0..16 {
                next[i] = m[B3_PERM[i]];
            }
            m = next;
        }
    }
    for i in 0..8 {
        state[i] ^= state[i + 8];
        state[i + 8] ^= cv[i];
    }
    state
}

fn words_from_le(block: &[u8; 64]) -> [u32; 16] {
    let mut out = [0u32; 16];
    for i in 0..16 {
        out[i] = u32::from_le_bytes([block[i * 4], block[i * 4 + 1], block[i * 4 + 2], block[i * 4 + 3]]);
    }
    out
}

#[derive(Debug, Clone)]
struct B3Output {
    input_cv: [u32; 8],
    block_words: [u32; 16],
    counter: u64,
    block_len: u32,
    flags: u32,
}

impl B3Output {
    fn chaining_value(&self) -> [u32; 8] {
        let out = b3_compress(
            &self.input_cv,
            &self.block_words,
            self.counter,
            self.block_len,
            self.flags,
        );
        let mut cv = [0u32; 8];
        cv.copy_from_slice(&out[..8]);
        cv
    }

    fn root_output_bytes(&self, out: &mut [u8]) {
        let mut ctr = 0u64;
        for chunk in out.chunks_mut(64) {
            let words = b3_compress(
                &self.input_cv,
                &self.block_words,
                ctr,
                self.block_len,
                self.flags | B3_ROOT,
            );
            let mut bytes = [0u8; 64];
            for (i, w) in words.iter().enumerate() {
                bytes[i * 4..i * 4 + 4].copy_from_slice(&w.to_le_bytes());
            }
            chunk.copy_from_slice(&bytes[..chunk.len()]);
            ctr = ctr.wrapping_add(1);
        }
    }
}

#[derive(Debug, Clone)]
struct ChunkState {
    cv: [u32; 8],
    chunk_counter: u64,
    buf: [u8; 64],
    buf_len: usize,
    blocks_compressed: u8,
    flags: u32,
}

impl ChunkState {
    const fn new(key_words: [u32; 8], chunk_counter: u64, flags: u32) -> Self {
        Self {
            cv: key_words,
            chunk_counter,
            buf: [0u8; 64],
            buf_len: 0,
            blocks_compressed: 0,
            flags,
        }
    }

    fn len(&self) -> usize {
        64 * usize::from(self.blocks_compressed) + self.buf_len
    }

    fn start_flag(&self) -> u32 {
        if self.blocks_compressed == 0 { B3_CHUNK_START } else { 0 }
    }

    fn update(&mut self, mut input: &[u8]) {
        while !input.is_empty() {
            if self.buf_len == 64 {
                let words = words_from_le(&self.buf);
                let out = b3_compress(&self.cv, &words, self.chunk_counter, 64, self.flags | self.start_flag());
                self.cv.copy_from_slice(&out[..8]);
                self.blocks_compressed += 1;
                self.buf = [0u8; 64];
                self.buf_len = 0;
            }
            let take = (64 - self.buf_len).min(input.len());
            self.buf[self.buf_len..self.buf_len + take].copy_from_slice(&input[..take]);
            self.buf_len += take;
            input = &input[take..];
        }
    }

    fn output(&self) -> B3Output {
        let mut padded = [0u8; 64];
        padded[..self.buf_len].copy_from_slice(&self.buf[..self.buf_len]);
        #[allow(clippy::cast_possible_truncation)]
        let blen = self.buf_len as u32;
        B3Output {
            input_cv: self.cv,
            block_words: words_from_le(&padded),
            counter: self.chunk_counter,
            block_len: blen,
            flags: self.flags | self.start_flag() | B3_CHUNK_END,
        }
    }
}

fn parent_output(left: [u32; 8], right: [u32; 8], key_words: [u32; 8], flags: u32) -> B3Output {
    let mut block_words = [0u32; 16];
    block_words[..8].copy_from_slice(&left);
    block_words[8..16].copy_from_slice(&right);
    B3Output {
        input_cv: key_words,
        block_words,
        counter: 0,
        block_len: 64,
        flags: B3_PARENT | flags,
    }
}

/// Incremental BLAKE3 hasher supporting standard, keyed, and key-derivation modes.
#[derive(Debug, Clone)]
pub struct Blake3 {
    chunk: ChunkState,
    key_words: [u32; 8],
    cv_stack: [[u32; 8]; 54],
    cv_stack_len: usize,
    flags: u32,
}

impl Default for Blake3 {
    fn default() -> Self {
        Self::new()
    }
}

impl Blake3 {
    #[must_use]
    pub const fn new() -> Self {
        Self::new_internal(IV2S, 0)
    }

    #[must_use]
    pub fn new_keyed(key: &[u8; 32]) -> Self {
        let mut kw = [0u32; 8];
        for i in 0..8 {
            kw[i] = u32::from_le_bytes([key[i * 4], key[i * 4 + 1], key[i * 4 + 2], key[i * 4 + 3]]);
        }
        Self::new_internal(kw, B3_KEYED_HASH)
    }

    #[must_use]
    pub fn new_derive_key(context: &str) -> Self {
        let mut ctx_hasher = Self::new_internal(IV2S, B3_DERIVE_KEY_CONTEXT);
        ctx_hasher.update(context.as_bytes());
        let ctx_key = ctx_hasher.finalize();
        let mut kw = [0u32; 8];
        for i in 0..8 {
            kw[i] = u32::from_le_bytes([
                ctx_key[i * 4],
                ctx_key[i * 4 + 1],
                ctx_key[i * 4 + 2],
                ctx_key[i * 4 + 3],
            ]);
        }
        Self::new_internal(kw, B3_DERIVE_KEY_MATERIAL)
    }

    const fn new_internal(key_words: [u32; 8], flags: u32) -> Self {
        Self {
            chunk: ChunkState::new(key_words, 0, flags),
            key_words,
            cv_stack: [[0u32; 8]; 54],
            cv_stack_len: 0,
            flags,
        }
    }

    fn add_chunk_cv(&mut self, mut new_cv: [u32; 8], mut total_chunks: u64) {
        while total_chunks & 1 == 0 {
            self.cv_stack_len -= 1;
            let left = self.cv_stack[self.cv_stack_len];
            new_cv = parent_output(left, new_cv, self.key_words, self.flags).chaining_value();
            total_chunks >>= 1;
        }
        self.cv_stack[self.cv_stack_len] = new_cv;
        self.cv_stack_len += 1;
    }

    pub fn update(&mut self, mut input: &[u8]) {
        while !input.is_empty() {
            if self.chunk.len() == 1024 {
                let cv = self.chunk.output().chaining_value();
                let total_chunks = self.chunk.chunk_counter + 1;
                self.add_chunk_cv(cv, total_chunks);
                self.chunk = ChunkState::new(self.key_words, total_chunks, self.flags);
            }
            let take = (1024 - self.chunk.len()).min(input.len());
            self.chunk.update(&input[..take]);
            input = &input[take..];
        }
    }

    /// Finalizes into an arbitrary-length XOF output buffer.
    pub fn finalize_xof(&self, out: &mut [u8]) {
        let mut output = self.chunk.output();
        let mut idx = self.cv_stack_len;
        while idx > 0 {
            idx -= 1;
            output = parent_output(self.cv_stack[idx], output.chaining_value(), self.key_words, self.flags);
        }
        output.root_output_bytes(out);
    }

    #[must_use]
    pub fn finalize(&self) -> [u8; 32] {
        let mut out = [0u8; 32];
        self.finalize_xof(&mut out);
        out
    }
}

/// One-shot 32-byte BLAKE3 digest.
#[must_use]
pub fn blake3(data: &[u8]) -> [u8; 32] {
    let mut h = Blake3::new();
    h.update(data);
    h.finalize()
}

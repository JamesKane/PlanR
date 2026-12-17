//! RFC 1951 DEFLATE compressor.
//!
//! Level 0 emits uncompressed stored blocks; levels 1..=9 run LZ77 hash-chain
//! matching over a 32 KiB window (with lazy matching at levels >= 4) and pick
//! the smallest encoding per block among stored, fixed Huffman, and dynamic
//! Huffman.

use alloc::vec;
use alloc::vec::Vec;

use crate::inflate::{CLEN_ORDER, DIST_BASE, DIST_EXTRA, LEN_BASE, LEN_EXTRA};

const WINDOW_SIZE: usize = 32768;
const WINDOW_MASK: usize = WINDOW_SIZE - 1;
const HASH_BITS: usize = 15;
const HASH_SIZE: usize = 1 << HASH_BITS;
const HASH_MASK: usize = HASH_SIZE - 1;
const MIN_MATCH: usize = 3;
const MAX_MATCH: usize = 258;
const BLOCK_MAX_TOKENS: usize = 16384;
const NIL: u32 = u32::MAX;

struct BitWriter {
    out: Vec<u8>,
    buf: u64,
    bits: u32,
}

impl BitWriter {
    fn new() -> Self {
        Self {
            out: Vec::new(),
            buf: 0,
            bits: 0,
        }
    }

    fn write_bits(&mut self, val: u32, count: u32) {
        if count == 0 {
            return;
        }
        self.buf |= u64::from(val) << self.bits;
        self.bits += count;
        while self.bits >= 8 {
            #[allow(clippy::cast_possible_truncation)]
            self.out.push((self.buf & 0xff) as u8);
            self.buf >>= 8;
            self.bits -= 8;
        }
    }

    fn flush_byte(&mut self) {
        if self.bits > 0 {
            #[allow(clippy::cast_possible_truncation)]
            self.out.push((self.buf & 0xff) as u8);
            self.buf = 0;
            self.bits = 0;
        }
    }

    fn write_aligned_u16(&mut self, v: u16) {
        self.flush_byte();
        self.out.extend_from_slice(&v.to_le_bytes());
    }

    fn write_aligned_bytes(&mut self, b: &[u8]) {
        self.flush_byte();
        self.out.extend_from_slice(b);
    }

    fn finish(mut self) -> Vec<u8> {
        self.flush_byte();
        self.out
    }
}

#[derive(Clone, Copy)]
enum Token {
    Lit(u8),
    Match { len: u16, dist: u16 },
}

fn len_code(len: u16) -> (usize, u32, u32) {
    for i in (0..LEN_BASE.len()).rev() {
        if len >= LEN_BASE[i] {
            return (257 + i, u32::from(len - LEN_BASE[i]), u32::from(LEN_EXTRA[i]));
        }
    }
    unreachable!("match length >= 3")
}

fn dist_code(dist: u16) -> (usize, u32, u32) {
    for i in (0..DIST_BASE.len()).rev() {
        if dist >= DIST_BASE[i] {
            return (i, u32::from(dist - DIST_BASE[i]), u32::from(DIST_EXTRA[i]));
        }
    }
    unreachable!("match distance >= 1")
}

fn reverse_bits(mut v: u32, bits: u32) -> u32 {
    let mut r = 0u32;
    for _ in 0..bits {
        r = (r << 1) | (v & 1);
        v >>= 1;
    }
    r
}

/// Builds canonical Huffman bit-reversed codes from code lengths.
fn build_codes(lengths: &[u8]) -> Vec<(u32, u32)> {
    let mut bl_count = [0u32; 16];
    for &l in lengths {
        if l > 0 {
            bl_count[usize::from(l)] += 1;
        }
    }
    let mut next_code = [0u32; 16];
    let mut code = 0u32;
    for bits in 1..=15 {
        code = (code + bl_count[bits - 1]) << 1;
        next_code[bits] = code;
    }
    let mut out = vec![(0u32, 0u32); lengths.len()];
    for (sym, &l) in lengths.iter().enumerate() {
        let lu = usize::from(l);
        if lu > 0 {
            let c = next_code[lu];
            next_code[lu] += 1;
            out[sym] = (reverse_bits(c, u32::from(l)), u32::from(l));
        }
    }
    out
}

struct HuffNode {
    weight: u64,
    children: Option<(usize, usize)>,
    sym: Option<usize>,
}

/// Computes length-limited Huffman code lengths (max `max_bits`) from symbol
/// frequencies using package-merge / Kraft-clamped Huffman.
fn build_code_lengths(freqs: &[u32], max_bits: u8) -> Vec<u8> {
    let n = freqs.len();
    let mut lengths = vec![0u8; n];
    let mut active: Vec<(u32, usize)> = freqs
        .iter()
        .enumerate()
        .filter(|&(_, &f)| f > 0)
        .map(|(i, &f)| (f, i))
        .collect();
    if active.is_empty() {
        return lengths;
    }
    if active.len() == 1 {
        lengths[active[0].1] = 1;
        return lengths;
    }

    // Standard Huffman tree construction.
    let m = active.len();
    let mut nodes: Vec<HuffNode> = active
        .iter()
        .map(|&(f, s)| HuffNode {
            weight: u64::from(f),
            children: None,
            sym: Some(s),
        })
        .collect();
    let mut live: Vec<usize> = (0..m).collect();
    while live.len() > 1 {
        live.sort_unstable_by(|&a, &b| nodes[b].weight.cmp(&nodes[a].weight));
        let a = live.pop().unwrap();
        let b = live.pop().unwrap();
        let parent = nodes.len();
        nodes.push(HuffNode {
            weight: nodes[a].weight + nodes[b].weight,
            children: Some((a, b)),
            sym: None,
        });
        live.push(parent);
    }

    // Compute depths via explicit stack.
    let root = live[0];
    let mut stack = vec![(root, 0u8)];
    let mut overflow = false;
    while let Some((idx, depth)) = stack.pop() {
        if let Some((l, r)) = nodes[idx].children {
            stack.push((l, depth + 1));
            stack.push((r, depth + 1));
        } else if let Some(sym) = nodes[idx].sym {
            if depth > max_bits {
                overflow = true;
                lengths[sym] = max_bits;
            } else {
                lengths[sym] = depth;
            }
        }
    }

    if overflow {
        // Restore Kraft equality when clamped to `max_bits`: sort symbols by
        // descending frequency so frequent symbols keep shorter codes.
        active.sort_unstable_by(|a, b| b.0.cmp(&a.0).then(a.1.cmp(&b.1)));
        let max_kraft = 1u32 << max_bits;
        let kraft = |ls: &[u8]| -> u32 { ls.iter().filter(|&&l| l > 0).map(|&l| 1u32 << (max_bits - l)).sum() };
        // First lengthen least-frequent symbols until Kraft <= max_kraft.
        while kraft(&lengths) > max_kraft {
            let mut changed = false;
            for &(_, sym) in active.iter().rev() {
                if lengths[sym] < max_bits {
                    lengths[sym] += 1;
                    changed = true;
                    break;
                }
            }
            if !changed {
                break;
            }
        }
        // Then shorten most-frequent symbols where space permits.
        loop {
            let cur = kraft(&lengths);
            let mut improved = false;
            for &(_, sym) in &active {
                if lengths[sym] > 1 {
                    let add = 1u32 << (max_bits - lengths[sym]);
                    if cur + add <= max_kraft {
                        lengths[sym] -= 1;
                        improved = true;
                        break;
                    }
                }
            }
            if !improved {
                break;
            }
        }
    }

    lengths
}

fn fixed_lengths() -> ([u8; 288], [u8; 30]) {
    let mut litlen = [0u8; 288];
    litlen[..=143].fill(8);
    litlen[144..=255].fill(9);
    litlen[256..=279].fill(7);
    litlen[280..=287].fill(8);
    (litlen, [5u8; 30])
}

fn rle_lengths(lengths: &[u8]) -> Vec<(u8, u8, u8)> {
    let mut out = Vec::new();
    let mut i = 0;
    while i < lengths.len() {
        let v = lengths[i];
        let mut run = 1usize;
        while i + run < lengths.len() && lengths[i + run] == v {
            run += 1;
        }
        if v == 0 {
            let mut rem = run;
            while rem >= 11 {
                let take = rem.min(138);
                #[allow(clippy::cast_possible_truncation)]
                out.push((18, (take - 11) as u8, 7));
                rem -= take;
            }
            while rem >= 3 {
                let take = rem.min(10);
                #[allow(clippy::cast_possible_truncation)]
                out.push((17, (take - 3) as u8, 3));
                rem -= take;
            }
            for _ in 0..rem {
                out.push((0, 0, 0));
            }
        } else {
            out.push((v, 0, 0));
            let mut rem = run - 1;
            while rem >= 3 {
                let take = rem.min(6);
                #[allow(clippy::cast_possible_truncation)]
                out.push((16, (take - 3) as u8, 2));
                rem -= take;
            }
            for _ in 0..rem {
                out.push((v, 0, 0));
            }
        }
        i += run;
    }
    out
}

fn write_tokens(bw: &mut BitWriter, tokens: &[Token], lit_codes: &[(u32, u32)], dist_codes: &[(u32, u32)]) {
    for &tok in tokens {
        match tok {
            Token::Lit(b) => {
                let (c, l) = lit_codes[usize::from(b)];
                bw.write_bits(c, l);
            }
            Token::Match { len, dist } => {
                let (lc, lextra, lbits) = len_code(len);
                let (c, l) = lit_codes[lc];
                bw.write_bits(c, l);
                bw.write_bits(lextra, lbits);
                let (dc, dextra, dbits) = dist_code(dist);
                let (c, l) = dist_codes[dc];
                bw.write_bits(c, l);
                bw.write_bits(dextra, dbits);
            }
        }
    }
    let (eob_c, eob_l) = lit_codes[256];
    bw.write_bits(eob_c, eob_l);
}

fn token_bit_cost(tokens: &[Token], lit_lens: &[u8], dist_lens: &[u8]) -> usize {
    let mut bits = usize::from(lit_lens[256]);
    for &tok in tokens {
        match tok {
            Token::Lit(b) => bits += usize::from(lit_lens[usize::from(b)]),
            Token::Match { len, dist } => {
                let (lc, _, lbits) = len_code(len);
                let (dc, _, dbits) = dist_code(dist);
                bits += usize::from(lit_lens[lc]) + lbits as usize + usize::from(dist_lens[dc]) + dbits as usize;
            }
        }
    }
    bits
}

fn emit_stored(bw: &mut BitWriter, raw: &[u8], is_final: bool) {
    let mut offset = 0;
    loop {
        let chunk_len = (raw.len() - offset).min(65535);
        let last = is_final && offset + chunk_len == raw.len();
        bw.write_bits(u32::from(last), 1);
        bw.write_bits(0, 2);
        #[allow(clippy::cast_possible_truncation)]
        let len16 = chunk_len as u16;
        bw.write_aligned_u16(len16);
        bw.write_aligned_u16(!len16);
        bw.write_aligned_bytes(&raw[offset..offset + chunk_len]);
        offset += chunk_len;
        if offset == raw.len() {
            break;
        }
    }
}

fn emit_block(bw: &mut BitWriter, raw: &[u8], tokens: &[Token], is_final: bool) {
    let mut lit_freqs = [0u32; 286];
    let mut dist_freqs = [0u32; 30];
    lit_freqs[256] = 1;
    for &tok in tokens {
        match tok {
            Token::Lit(b) => lit_freqs[usize::from(b)] += 1,
            Token::Match { len, dist } => {
                let (lc, _, _) = len_code(len);
                let (dc, _, _) = dist_code(dist);
                lit_freqs[lc] += 1;
                dist_freqs[dc] += 1;
            }
        }
    }

    let dyn_lit = build_code_lengths(&lit_freqs, 15);
    let mut dyn_dist = build_code_lengths(&dist_freqs, 15);
    if dyn_dist.iter().all(|&l| l == 0) {
        dyn_dist[0] = 1;
    }

    let hlit = (257..=286).rev().find(|&n| dyn_lit[n - 1] != 0).unwrap_or(257);
    let hdist = (1..=30).rev().find(|&n| dyn_dist[n - 1] != 0).unwrap_or(1);

    let mut combined = Vec::with_capacity(hlit + hdist);
    combined.extend_from_slice(&dyn_lit[..hlit]);
    combined.extend_from_slice(&dyn_dist[..hdist]);
    let rle = rle_lengths(&combined);

    let mut clen_freqs = [0u32; 19];
    for &(sym, _, _) in &rle {
        clen_freqs[usize::from(sym)] += 1;
    }
    let clen_lens = build_code_lengths(&clen_freqs, 7);
    let hclen = (4..=19).rev().find(|&n| clen_lens[CLEN_ORDER[n - 1]] != 0).unwrap_or(4);

    let dyn_hdr_bits = 14
        + hclen * 3
        + rle
            .iter()
            .map(|&(sym, _, eb)| usize::from(clen_lens[usize::from(sym)]) + usize::from(eb))
            .sum::<usize>();
    let dyn_bits = 3 + dyn_hdr_bits + token_bit_cost(tokens, &dyn_lit, &dyn_dist);

    let (fix_lit, fix_dist) = fixed_lengths();
    let fix_bits = 3 + token_bit_cost(tokens, &fix_lit, &fix_dist);

    let stored_chunks = raw.len().div_ceil(65535).max(1);
    let stored_bits = stored_chunks * (3 + 7 + 32) + raw.len() * 8;

    if stored_bits <= fix_bits && stored_bits <= dyn_bits {
        emit_stored(bw, raw, is_final);
    } else if fix_bits <= dyn_bits {
        bw.write_bits(u32::from(is_final), 1);
        bw.write_bits(1, 2);
        let lc = build_codes(&fix_lit);
        let dc = build_codes(&fix_dist);
        write_tokens(bw, tokens, &lc, &dc);
    } else {
        bw.write_bits(u32::from(is_final), 1);
        bw.write_bits(2, 2);
        #[allow(clippy::cast_possible_truncation)]
        {
            bw.write_bits((hlit - 257) as u32, 5);
            bw.write_bits((hdist - 1) as u32, 5);
            bw.write_bits((hclen - 4) as u32, 4);
        }
        for &idx in &CLEN_ORDER[..hclen] {
            bw.write_bits(u32::from(clen_lens[idx]), 3);
        }
        let cc = build_codes(&clen_lens);
        for &(sym, extra, eb) in &rle {
            let (c, l) = cc[usize::from(sym)];
            bw.write_bits(c, l);
            bw.write_bits(u32::from(extra), u32::from(eb));
        }
        let lc = build_codes(&dyn_lit);
        let dc = build_codes(&dyn_dist);
        write_tokens(bw, tokens, &lc, &dc);
    }
}

fn hash3(data: &[u8], pos: usize) -> usize {
    let h = (usize::from(data[pos]) << 10) ^ (usize::from(data[pos + 1]) << 5) ^ usize::from(data[pos + 2]);
    h & HASH_MASK
}

struct Matcher {
    head: Vec<u32>,
    prev: Vec<u32>,
    max_chain: usize,
    nice_len: usize,
    lazy: bool,
}

impl Matcher {
    fn new(level: u8) -> Self {
        let (max_chain, nice_len, lazy) = match level {
            1 => (4, 8, false),
            2 => (8, 16, false),
            3 => (16, 32, false),
            4 => (16, 32, true),
            5 => (32, 64, true),
            6 => (64, 128, true),
            7 => (128, 128, true),
            8 => (256, 258, true),
            _ => (512, 258, true),
        };
        Self {
            head: vec![NIL; HASH_SIZE],
            prev: vec![NIL; WINDOW_SIZE],
            max_chain,
            nice_len,
            lazy,
        }
    }

    fn insert(&mut self, data: &[u8], pos: usize) -> u32 {
        if pos + MIN_MATCH > data.len() {
            return NIL;
        }
        let h = hash3(data, pos);
        let prev = self.head[h];
        #[allow(clippy::cast_possible_truncation)]
        let pos32 = pos as u32;
        self.prev[pos & WINDOW_MASK] = prev;
        self.head[h] = pos32;
        prev
    }

    fn best_match(&self, data: &[u8], pos: usize, mut cur: u32) -> (usize, usize) {
        let max_len = (data.len() - pos).min(MAX_MATCH);
        if max_len < MIN_MATCH {
            return (0, 0);
        }
        let min_pos = pos.saturating_sub(WINDOW_SIZE);
        let mut best_len = MIN_MATCH - 1;
        let mut best_dist = 0usize;
        let mut steps = self.max_chain;

        while cur != NIL && steps > 0 {
            let cpos = cur as usize;
            if cpos < min_pos || cpos >= pos {
                break;
            }
            if data[cpos + best_len] == data[pos + best_len] && data[cpos] == data[pos] {
                let mut len = 0;
                while len < max_len && data[cpos + len] == data[pos + len] {
                    len += 1;
                }
                if len > best_len {
                    best_len = len;
                    best_dist = pos - cpos;
                    if best_len >= self.nice_len || best_len == max_len {
                        break;
                    }
                }
            }
            cur = self.prev[cpos & WINDOW_MASK];
            steps -= 1;
        }
        if best_len >= MIN_MATCH {
            (best_len, best_dist)
        } else {
            (0, 0)
        }
    }
}

/// Compresses `input` into a raw RFC 1951 DEFLATE stream.
/// `level` is clamped to `0..=9` (`0` = stored, `6` = default).
#[must_use]
pub fn deflate(input: &[u8], level: u8) -> Vec<u8> {
    let mut bw = BitWriter::new();
    if level == 0 || input.is_empty() {
        emit_stored(&mut bw, input, true);
        return bw.finish();
    }

    let mut matcher = Matcher::new(level.min(9));
    let mut tokens = Vec::with_capacity(BLOCK_MAX_TOKENS);
    let mut block_start = 0usize;
    let mut pos = 0usize;

    while pos < input.len() {
        let prev = matcher.insert(input, pos);
        let (mut mlen, mut mdist) = matcher.best_match(input, pos, prev);

        if matcher.lazy && mlen >= MIN_MATCH && mlen < matcher.nice_len && pos + 1 < input.len() {
            let next_prev = matcher.insert(input, pos + 1);
            let (nlen, ndist) = matcher.best_match(input, pos + 1, next_prev);
            if nlen > mlen {
                tokens.push(Token::Lit(input[pos]));
                pos += 1;
                mlen = nlen;
                mdist = ndist;
            } else {
                // We already inserted pos+1; advance carefully below.
                #[allow(clippy::cast_possible_truncation)]
                tokens.push(Token::Match {
                    len: mlen as u16,
                    dist: mdist as u16,
                });
                for skip in 2..mlen {
                    matcher.insert(input, pos + skip);
                }
                pos += mlen;
                mlen = 0;
            }
        }

        if mlen >= MIN_MATCH {
            #[allow(clippy::cast_possible_truncation)]
            tokens.push(Token::Match {
                len: mlen as u16,
                dist: mdist as u16,
            });
            for skip in 1..mlen {
                matcher.insert(input, pos + skip);
            }
            pos += mlen;
        } else if mdist == 0 {
            tokens.push(Token::Lit(input[pos]));
            pos += 1;
        }

        if tokens.len() >= BLOCK_MAX_TOKENS {
            let is_final = pos >= input.len();
            emit_block(&mut bw, &input[block_start..pos], &tokens, is_final);
            tokens.clear();
            block_start = pos;
        }
    }

    if !tokens.is_empty() || block_start == 0 {
        emit_block(&mut bw, &input[block_start..], &tokens, true);
    }

    bw.finish()
}

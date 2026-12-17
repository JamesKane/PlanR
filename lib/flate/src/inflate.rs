//! RFC 1951 DEFLATE decompressor.

use alloc::vec::Vec;

use crate::Error;

const MAX_BITS: usize = 15;
const MAX_LITLEN: usize = 286;
const MAX_DIST: usize = 30;

/// Length base values for codes 257..=285.
pub(crate) const LEN_BASE: [u16; 29] = [
    3, 4, 5, 6, 7, 8, 9, 10, 11, 13, 15, 17, 19, 23, 27, 31, 35, 43, 51, 59, 67, 83, 99, 115, 131, 163, 195, 227, 258,
];

/// Extra bits for length codes 257..=285.
pub(crate) const LEN_EXTRA: [u8; 29] = [
    0, 0, 0, 0, 0, 0, 0, 0, 1, 1, 1, 1, 2, 2, 2, 2, 3, 3, 3, 3, 4, 4, 4, 4, 5, 5, 5, 5, 0,
];

/// Distance base values for codes 0..=29.
pub(crate) const DIST_BASE: [u16; 30] = [
    1, 2, 3, 4, 5, 7, 9, 13, 17, 25, 33, 49, 65, 97, 129, 193, 257, 385, 513, 769, 1025, 1537, 2049, 3073, 4097, 6145,
    8193, 12289, 16385, 24577,
];

/// Extra bits for distance codes 0..=29.
pub(crate) const DIST_EXTRA: [u8; 30] = [
    0, 0, 0, 0, 1, 1, 2, 2, 3, 3, 4, 4, 5, 5, 6, 6, 7, 7, 8, 8, 9, 9, 10, 10, 11, 11, 12, 12, 13, 13,
];

/// Order of code-length alphabet symbols in dynamic Huffman headers.
pub(crate) const CLEN_ORDER: [usize; 19] = [16, 17, 18, 0, 8, 7, 9, 6, 10, 5, 11, 4, 12, 3, 13, 2, 14, 1, 15];

struct BitReader<'a> {
    data: &'a [u8],
    pos: usize,
    buf: u64,
    bits: u32,
}

impl<'a> BitReader<'a> {
    fn new(data: &'a [u8]) -> Self {
        Self {
            data,
            pos: 0,
            buf: 0,
            bits: 0,
        }
    }

    fn refill(&mut self) {
        while self.bits <= 56 && self.pos < self.data.len() {
            self.buf |= u64::from(self.data[self.pos]) << self.bits;
            self.pos += 1;
            self.bits += 8;
        }
    }

    fn read_bits(&mut self, n: u32) -> Result<u32, Error> {
        if n == 0 {
            return Ok(0);
        }
        if self.bits < n {
            self.refill();
            if self.bits < n {
                return Err(Error::UnexpectedEof);
            }
        }
        let mask = (1u64 << n) - 1;
        #[allow(clippy::cast_possible_truncation)] // n <= 32
        let val = (self.buf & mask) as u32;
        self.buf >>= n;
        self.bits -= n;
        Ok(val)
    }

    fn align_byte(&mut self) {
        let drop = self.bits & 7;
        self.buf >>= drop;
        self.bits -= drop;
    }

    fn read_aligned_u16(&mut self) -> Result<u16, Error> {
        self.align_byte();
        #[allow(clippy::cast_possible_truncation)]
        let v = self.read_bits(16)? as u16;
        Ok(v)
    }

    fn copy_aligned_bytes(&mut self, len: usize, out: &mut Vec<u8>) -> Result<(), Error> {
        self.align_byte();
        let mut left = len;
        while left > 0 && self.bits >= 8 {
            #[allow(clippy::cast_possible_truncation)]
            out.push((self.buf & 0xff) as u8);
            self.buf >>= 8;
            self.bits -= 8;
            left -= 1;
        }
        if self.pos + left > self.data.len() {
            return Err(Error::UnexpectedEof);
        }
        out.extend_from_slice(&self.data[self.pos..self.pos + left]);
        self.pos += left;
        Ok(())
    }

    /// Byte position of the first unconsumed byte (rounding up partial bits).
    fn bytes_consumed(&self) -> usize {
        self.pos - (self.bits as usize / 8)
    }
}

/// Canonical Huffman decoding table (MSB-first canonical codes, decoded
/// LSB-first from the DEFLATE bitstream).
struct HuffTable {
    counts: [u16; MAX_BITS + 1],
    symbols: Vec<u16>,
    max_bits: u32,
}

impl HuffTable {
    fn build(lengths: &[u8]) -> Result<Self, Error> {
        let mut counts = [0u16; MAX_BITS + 1];
        let mut max_bits = 0usize;
        for &len in lengths {
            let l = usize::from(len);
            if l > MAX_BITS {
                return Err(Error::BadHuffman);
            }
            if l > 0 {
                counts[l] += 1;
                if l > max_bits {
                    max_bits = l;
                }
            }
        }
        if max_bits == 0 {
            // Empty tree (allowed for unused distance alphabet).
            return Ok(Self {
                counts,
                symbols: Vec::new(),
                max_bits: 0,
            });
        }
        // Check over-subscribed Kraft inequality.
        let mut left: i32 = 1;
        for &c in &counts[1..=max_bits] {
            left = (left << 1) - i32::from(c);
            if left < 0 {
                return Err(Error::BadHuffman);
            }
        }
        let mut offsets = [0usize; MAX_BITS + 1];
        let mut total = 0usize;
        for b in 1..=max_bits {
            offsets[b] = total;
            total += usize::from(counts[b]);
        }
        let mut symbols = alloc::vec![0u16; total];
        for (sym, &len) in lengths.iter().enumerate() {
            let l = usize::from(len);
            if l > 0 {
                #[allow(clippy::cast_possible_truncation)] // sym < 288
                let s = sym as u16;
                symbols[offsets[l]] = s;
                offsets[l] += 1;
            }
        }
        #[allow(clippy::cast_possible_truncation)] // max_bits <= 15
        Ok(Self {
            counts,
            symbols,
            max_bits: max_bits as u32,
        })
    }

    fn decode(&self, r: &mut BitReader<'_>) -> Result<u16, Error> {
        if self.max_bits == 0 {
            return Err(Error::BadHuffman);
        }
        let mut code: i32 = 0;
        let mut first: i32 = 0;
        let mut index: i32 = 0;
        for len in 1..=self.max_bits {
            let bit = i32::try_from(r.read_bits(1)?).unwrap_or(0);
            code = (code << 1) | bit;
            let count = i32::from(self.counts[len as usize]);
            if code - count < first {
                #[allow(clippy::cast_sign_loss)]
                let idx = (index + (code - first)) as usize;
                return self.symbols.get(idx).copied().ok_or(Error::BadHuffman);
            }
            index += count;
            first = (first + count) << 1;
        }
        Err(Error::BadHuffman)
    }
}

fn fixed_tables() -> (HuffTable, HuffTable) {
    let mut litlen = [0u8; 288];
    litlen[..=143].fill(8);
    litlen[144..=255].fill(9);
    litlen[256..=279].fill(7);
    litlen[280..=287].fill(8);
    let dist = [5u8; 32];
    (
        HuffTable::build(&litlen).expect("valid fixed litlen"),
        HuffTable::build(&dist).expect("valid fixed dist"),
    )
}

fn read_dynamic_tables(r: &mut BitReader<'_>) -> Result<(HuffTable, HuffTable), Error> {
    let hlit = r.read_bits(5)? as usize + 257;
    let hdist = r.read_bits(5)? as usize + 1;
    let hclen = r.read_bits(4)? as usize + 4;
    if hlit > MAX_LITLEN || hdist > MAX_DIST {
        return Err(Error::BadHuffman);
    }

    let mut clen_lens = [0u8; 19];
    for &idx in &CLEN_ORDER[..hclen] {
        #[allow(clippy::cast_possible_truncation)] // 3-bit value
        let v = r.read_bits(3)? as u8;
        clen_lens[idx] = v;
    }
    let clen_table = HuffTable::build(&clen_lens)?;

    let total = hlit + hdist;
    let mut lengths = Vec::with_capacity(total);
    while lengths.len() < total {
        let sym = clen_table.decode(r)?;
        match sym {
            0..=15 => {
                #[allow(clippy::cast_possible_truncation)]
                lengths.push(sym as u8);
            }
            16 => {
                let &prev = lengths.last().ok_or(Error::BadHuffman)?;
                let repeat = r.read_bits(2)? as usize + 3;
                if lengths.len() + repeat > total {
                    return Err(Error::BadHuffman);
                }
                for _ in 0..repeat {
                    lengths.push(prev);
                }
            }
            17 => {
                let repeat = r.read_bits(3)? as usize + 3;
                if lengths.len() + repeat > total {
                    return Err(Error::BadHuffman);
                }
                lengths.resize(lengths.len() + repeat, 0);
            }
            18 => {
                let repeat = r.read_bits(7)? as usize + 11;
                if lengths.len() + repeat > total {
                    return Err(Error::BadHuffman);
                }
                lengths.resize(lengths.len() + repeat, 0);
            }
            _ => return Err(Error::BadHuffman),
        }
    }

    // End-of-block symbol (256) must have a non-zero code length.
    if lengths.get(256).copied().unwrap_or(0) == 0 {
        return Err(Error::BadHuffman);
    }

    let litlen = HuffTable::build(&lengths[..hlit])?;
    let dist = HuffTable::build(&lengths[hlit..])?;
    Ok((litlen, dist))
}

fn inflate_huffman(
    r: &mut BitReader<'_>,
    litlen: &HuffTable,
    dist: &HuffTable,
    out: &mut Vec<u8>,
) -> Result<(), Error> {
    loop {
        let sym = litlen.decode(r)?;
        match sym {
            0..=255 => {
                #[allow(clippy::cast_possible_truncation)]
                out.push(sym as u8);
            }
            256 => return Ok(()),
            257..=285 => {
                let idx = (sym - 257) as usize;
                let extra_len = r.read_bits(u32::from(LEN_EXTRA[idx]))? as usize;
                let length = usize::from(LEN_BASE[idx]) + extra_len;

                let dsym = dist.decode(r)? as usize;
                if dsym >= DIST_BASE.len() {
                    return Err(Error::BadDistance);
                }
                let extra_dist = r.read_bits(u32::from(DIST_EXTRA[dsym]))? as usize;
                let distance = usize::from(DIST_BASE[dsym]) + extra_dist;
                if distance == 0 || distance > out.len() {
                    return Err(Error::BadDistance);
                }
                let start = out.len() - distance;
                out.reserve(length);
                for i in 0..length {
                    let b = out[start + i];
                    out.push(b);
                }
            }
            _ => return Err(Error::BadHuffman),
        }
    }
}

/// Decompresses a raw RFC 1951 DEFLATE stream, returning `(decompressed,
/// bytes_consumed)`.
pub fn inflate_with_consumed(input: &[u8]) -> Result<(Vec<u8>, usize), Error> {
    let mut r = BitReader::new(input);
    let mut out = Vec::new();
    let mut fixed: Option<(HuffTable, HuffTable)> = None;

    loop {
        let bfinal = r.read_bits(1)?;
        let btype = r.read_bits(2)?;
        match btype {
            0 => {
                let len = r.read_aligned_u16()?;
                let nlen = r.read_aligned_u16()?;
                if len != !nlen {
                    return Err(Error::BadStoredLength);
                }
                r.copy_aligned_bytes(usize::from(len), &mut out)?;
            }
            1 => {
                let (lt, dt) = fixed.get_or_insert_with(fixed_tables);
                inflate_huffman(&mut r, lt, dt, &mut out)?;
            }
            2 => {
                let (lt, dt) = read_dynamic_tables(&mut r)?;
                inflate_huffman(&mut r, &lt, &dt, &mut out)?;
            }
            _ => return Err(Error::BadBlockType),
        }
        if bfinal != 0 {
            break;
        }
    }

    Ok((out, r.bytes_consumed()))
}

/// Decompresses a raw RFC 1951 DEFLATE stream.
pub fn inflate(input: &[u8]) -> Result<Vec<u8>, Error> {
    inflate_with_consumed(input).map(|(out, _)| out)
}

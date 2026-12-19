//! Read/write FAT32 file system engine (`no_std` + `alloc`) over [`BlockIo`].

use alloc::format;
use alloc::string::String;
use alloc::vec;
use alloc::vec::Vec;
use core::fmt;

use crate::mkfs::{dir_entry, short_name};

const ATTR_READ_ONLY: u8 = 0x01;
const ATTR_VOLUME_ID: u8 = 0x08;
const ATTR_DIR: u8 = 0x10;
const ATTR_ARCHIVE: u8 = 0x20;
const ATTR_LFN: u8 = 0x0f;

const EOC: u32 = 0x0fff_ffff;
const EOC_MIN: u32 = 0x0fff_fff8;
const FAT_MASK: u32 = 0x0fff_ffff;

/// Byte-addressed block device backing a FAT32 volume.
pub trait BlockIo {
    fn read_at(&mut self, offset: u64, buf: &mut [u8]) -> Result<(), FatError>;
    fn write_at(&mut self, offset: u64, buf: &[u8]) -> Result<(), FatError>;
    fn flush(&mut self) -> Result<(), FatError> {
        Ok(())
    }
}

/// In-memory [`BlockIo`] for host tests and RAM volumes.
#[derive(Debug, Clone)]
pub struct MemBlock(pub Vec<u8>);

impl BlockIo for MemBlock {
    fn read_at(&mut self, offset: u64, buf: &mut [u8]) -> Result<(), FatError> {
        let off = usize::try_from(offset).map_err(|_| FatError::Io)?;
        let end = off.checked_add(buf.len()).ok_or(FatError::Io)?;
        if end > self.0.len() {
            return Err(FatError::Io);
        }
        buf.copy_from_slice(&self.0[off..end]);
        Ok(())
    }

    fn write_at(&mut self, offset: u64, buf: &[u8]) -> Result<(), FatError> {
        let off = usize::try_from(offset).map_err(|_| FatError::Io)?;
        let end = off.checked_add(buf.len()).ok_or(FatError::Io)?;
        if end > self.0.len() {
            return Err(FatError::Io);
        }
        self.0[off..end].copy_from_slice(buf);
        Ok(())
    }
}

/// Errors returned by [`FatFs`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FatError {
    Io,
    NotFat32,
    NotFound,
    AlreadyExists,
    IsDir,
    NotDir,
    NotEmpty,
    NoSpace,
    InvalidName,
    Corrupt,
}

impl fmt::Display for FatError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Io => f.write_str("fat i/o error"),
            Self::NotFat32 => f.write_str("not a FAT32 volume"),
            Self::NotFound => f.write_str("file does not exist"),
            Self::AlreadyExists => f.write_str("file already exists"),
            Self::IsDir => f.write_str("file is a directory"),
            Self::NotDir => f.write_str("not a directory"),
            Self::NotEmpty => f.write_str("directory not empty"),
            Self::NoSpace => f.write_str("no space left on volume"),
            Self::InvalidName => f.write_str("illegal file name"),
            Self::Corrupt => f.write_str("corrupt FAT32 metadata"),
        }
    }
}

/// One decoded directory entry inside a FAT32 directory.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DirEntry {
    pub name: String,
    pub short_name: [u8; 11],
    pub attr: u8,
    pub first_cluster: u32,
    pub size: u32,
    /// Directory cluster containing this entry.
    pub dir_cluster: u32,
    /// Byte offset of the 32-byte short entry within the directory's cluster chain.
    pub entry_offset: u32,
    /// Number of preceding LFN entries belonging to this entry.
    pub lfn_count: u8,
}

impl DirEntry {
    #[must_use]
    pub const fn is_dir(&self) -> bool {
        (self.attr & ATTR_DIR) != 0
    }

    #[must_use]
    pub const fn is_readonly(&self) -> bool {
        (self.attr & ATTR_READ_ONLY) != 0
    }
}

/// Parsed FAT32 BPB geometry and live FAT table.
#[derive(Debug)]
pub struct FatFs<B: BlockIo> {
    io: B,
    bytes_per_sector: u32,
    sectors_per_cluster: u32,
    reserved_sectors: u32,
    num_fats: u32,
    fat_sectors: u32,
    root_cluster: u32,
    fsinfo_sector: u16,
    total_clusters: u32,
    next_free: u32,
}

fn le16(b: &[u8], o: usize) -> u16 {
    u16::from_le_bytes([b[o], b[o + 1]])
}

fn le32(b: &[u8], o: usize) -> u32 {
    u32::from_le_bytes([b[o], b[o + 1], b[o + 2], b[o + 3]])
}

fn lfn_checksum(short: &[u8; 11]) -> u8 {
    let mut sum = 0u8;
    for &b in short {
        sum = sum.rotate_right(1).wrapping_add(b);
    }
    sum
}

fn format_83(raw: &[u8; 11]) -> String {
    let base = core::str::from_utf8(&raw[0..8]).unwrap_or("").trim_end_matches(' ');
    let ext = core::str::from_utf8(&raw[8..11]).unwrap_or("").trim_end_matches(' ');
    if ext.is_empty() {
        base.to_ascii_lowercase()
    } else {
        format!("{}.{}", base.to_ascii_lowercase(), ext.to_ascii_lowercase())
    }
}

fn decode_lfn_chunk(entry: &[u8]) -> [u16; 13] {
    let mut out = [0u16; 13];
    let offsets = [1, 3, 5, 7, 9, 14, 16, 18, 20, 22, 24, 28, 30];
    for (i, &o) in offsets.iter().enumerate() {
        out[i] = le16(entry, o);
    }
    out
}

fn encode_lfn_entries(name: &str, short: &[u8; 11]) -> Vec<[u8; 32]> {
    let mut u16s: Vec<u16> = name.encode_utf16().collect();
    if !u16s.len().is_multiple_of(13) {
        u16s.push(0);
        while !u16s.len().is_multiple_of(13) {
            u16s.push(0xffff);
        }
    }
    let count = u16s.len() / 13;
    let cksum = lfn_checksum(short);
    let offsets = [1, 3, 5, 7, 9, 14, 16, 18, 20, 22, 24, 28, 30];
    let mut entries = Vec::with_capacity(count);
    for seq in (1..=count).rev() {
        let mut e = [0u8; 32];
        #[allow(clippy::cast_possible_truncation)]
        let ord = seq as u8 | if seq == count { 0x40 } else { 0 };
        e[0] = ord;
        e[11] = ATTR_LFN;
        e[13] = cksum;
        let chunk = &u16s[(seq - 1) * 13..seq * 13];
        for (&o, &u) in offsets.iter().zip(chunk.iter()) {
            e[o..o + 2].copy_from_slice(&u.to_le_bytes());
        }
        entries.push(e);
    }
    entries
}

fn make_short_alias(name: &str, existing: &[[u8; 11]]) -> [u8; 11] {
    let clean = |s: &str| -> Vec<u8> {
        s.bytes()
            .filter(|b| b.is_ascii_alphanumeric() || *b == b'_' || *b == b'-')
            .map(|b| b.to_ascii_uppercase())
            .collect()
    };
    let (base_part, ext_part) = name.rsplit_once('.').unwrap_or((name, ""));
    let base = clean(base_part);
    let ext = clean(ext_part);
    for n in 1..=9999u32 {
        let suffix = format!("~{n}");
        let mut s = [b' '; 11];
        let keep = base.len().min(8usize.saturating_sub(suffix.len()));
        s[..keep].copy_from_slice(&base[..keep]);
        s[keep..keep + suffix.len()].copy_from_slice(suffix.as_bytes());
        let elen = ext.len().min(3);
        s[8..8 + elen].copy_from_slice(&ext[..elen]);
        if !existing.contains(&s) {
            return s;
        }
    }
    *b"FILE~999   "
}

impl<B: BlockIo> FatFs<B> {
    /// Opens an existing FAT32 volume on `io`.
    pub fn open(mut io: B) -> Result<Self, FatError> {
        let mut bs = [0u8; 512];
        io.read_at(0, &mut bs)?;
        if bs[510] != 0x55 || bs[511] != 0xaa {
            return Err(FatError::NotFat32);
        }
        let bytes_per_sector = u32::from(le16(&bs, 11));
        let sectors_per_cluster = u32::from(bs[13]);
        let reserved_sectors = u32::from(le16(&bs, 14));
        let num_fats = u32::from(bs[16]);
        let fat16_sz = le16(&bs, 22);
        let total_sec16 = u32::from(le16(&bs, 19));
        let total_sec32 = le32(&bs, 32);
        let total_sectors = if total_sec16 != 0 { total_sec16 } else { total_sec32 };
        let fat_sectors = le32(&bs, 36);
        let root_cluster = le32(&bs, 44);
        let fsinfo_sector = le16(&bs, 48);

        if !matches!(bytes_per_sector, 512 | 1024 | 2048 | 4096)
            || sectors_per_cluster == 0
            || num_fats == 0
            || fat16_sz != 0
            || fat_sectors == 0
            || root_cluster < 2
        {
            return Err(FatError::NotFat32);
        }
        let data_sectors = total_sectors
            .checked_sub(reserved_sectors + num_fats * fat_sectors)
            .ok_or(FatError::NotFat32)?;
        let total_clusters = data_sectors / sectors_per_cluster;
        if total_clusters < 65_525 {
            return Err(FatError::NotFat32);
        }

        let mut next_free = 2u32;
        if fsinfo_sector != 0 {
            let mut fsi = [0u8; 512];
            if io
                .read_at(u64::from(fsinfo_sector) * u64::from(bytes_per_sector), &mut fsi)
                .is_ok()
                && le32(&fsi, 0) == 0x4161_5252
                && le32(&fsi, 484) == 0x6141_7272
            {
                let hint = le32(&fsi, 492);
                if hint >= 2 && hint < total_clusters + 2 {
                    next_free = hint;
                }
            }
        }

        Ok(Self {
            io,
            bytes_per_sector,
            sectors_per_cluster,
            reserved_sectors,
            num_fats,
            fat_sectors,
            root_cluster,
            fsinfo_sector,
            total_clusters,
            next_free,
        })
    }

    #[must_use]
    pub const fn root_cluster(&self) -> u32 {
        self.root_cluster
    }

    #[must_use]
    pub fn into_inner(self) -> B {
        self.io
    }

    const fn cluster_bytes(&self) -> usize {
        (self.bytes_per_sector * self.sectors_per_cluster) as usize
    }

    fn data_start(&self) -> u64 {
        u64::from(self.reserved_sectors + self.num_fats * self.fat_sectors) * u64::from(self.bytes_per_sector)
    }

    fn cluster_offset(&self, c: u32) -> u64 {
        self.data_start() + u64::from(c - 2) * (self.cluster_bytes() as u64)
    }

    fn fat_read(&mut self, cluster: u32) -> Result<u32, FatError> {
        if cluster < 2 || cluster >= self.total_clusters + 2 {
            return Err(FatError::Corrupt);
        }
        let off = u64::from(self.reserved_sectors) * u64::from(self.bytes_per_sector) + u64::from(cluster) * 4;
        let mut b = [0u8; 4];
        self.io.read_at(off, &mut b)?;
        Ok(u32::from_le_bytes(b) & FAT_MASK)
    }

    fn fat_write(&mut self, cluster: u32, val: u32) -> Result<(), FatError> {
        if cluster < 2 || cluster >= self.total_clusters + 2 {
            return Err(FatError::Corrupt);
        }
        // Preserve top 4 reserved bits per FAT32 spec.
        let off0 = u64::from(self.reserved_sectors) * u64::from(self.bytes_per_sector) + u64::from(cluster) * 4;
        let mut cur = [0u8; 4];
        self.io.read_at(off0, &mut cur)?;
        let merged = (u32::from_le_bytes(cur) & !FAT_MASK) | (val & FAT_MASK);
        let bytes = merged.to_le_bytes();
        for f in 0..self.num_fats {
            let off = u64::from(self.reserved_sectors + f * self.fat_sectors) * u64::from(self.bytes_per_sector)
                + u64::from(cluster) * 4;
            self.io.write_at(off, &bytes)?;
        }
        Ok(())
    }

    fn cluster_chain(&mut self, start: u32) -> Result<Vec<u32>, FatError> {
        let mut out = Vec::new();
        if start < 2 {
            return Ok(out);
        }
        let mut cur = start;
        let limit = self.total_clusters as usize + 2;
        while (2..EOC_MIN).contains(&cur) {
            if out.len() >= limit {
                return Err(FatError::Corrupt);
            }
            out.push(cur);
            cur = self.fat_read(cur)?;
        }
        Ok(out)
    }

    fn alloc_cluster(&mut self, zero: bool) -> Result<u32, FatError> {
        let max_c = self.total_clusters + 2;
        let mut c = self.next_free.max(2);
        for _ in 0..self.total_clusters {
            if c >= max_c {
                c = 2;
            }
            if self.fat_read(c)? == 0 {
                self.fat_write(c, EOC)?;
                self.next_free = if c + 1 < max_c { c + 1 } else { 2 };
                if zero {
                    let zeros = vec![0u8; self.cluster_bytes()];
                    self.io.write_at(self.cluster_offset(c), &zeros)?;
                }
                return Ok(c);
            }
            c += 1;
        }
        Err(FatError::NoSpace)
    }

    fn free_chain(&mut self, start: u32) -> Result<(), FatError> {
        let chain = self.cluster_chain(start)?;
        for c in chain {
            self.fat_write(c, 0)?;
            if c < self.next_free {
                self.next_free = c;
            }
        }
        Ok(())
    }

    fn read_chain_bytes(&mut self, start: u32) -> Result<(Vec<u32>, Vec<u8>), FatError> {
        let chain = self.cluster_chain(start)?;
        let cb = self.cluster_bytes();
        let mut data = vec![0u8; chain.len() * cb];
        for (i, &c) in chain.iter().enumerate() {
            self.io
                .read_at(self.cluster_offset(c), &mut data[i * cb..(i + 1) * cb])?;
        }
        Ok((chain, data))
    }

    fn write_chain_at(&mut self, chain: &[u32], byte_off: usize, bytes: &[u8]) -> Result<(), FatError> {
        let cb = self.cluster_bytes();
        let mut done = 0usize;
        while done < bytes.len() {
            let pos = byte_off + done;
            let ci = pos / cb;
            let in_c = pos % cb;
            let take = (bytes.len() - done).min(cb - in_c);
            let c = *chain.get(ci).ok_or(FatError::Corrupt)?;
            self.io
                .write_at(self.cluster_offset(c) + in_c as u64, &bytes[done..done + take])?;
            done += take;
        }
        Ok(())
    }

    /// Reads all non-deleted entries in directory `dir_cluster` (skipping `.`
    /// and `..` and volume labels).
    pub fn read_dir(&mut self, dir_cluster: u32) -> Result<Vec<DirEntry>, FatError> {
        let (_, raw) = self.read_chain_bytes(dir_cluster)?;
        let mut out = Vec::new();
        let mut lfn_parts: Vec<(u8, [u16; 13])> = Vec::new();
        let mut lfn_cksum: Option<u8> = None;

        for (slot, chunk) in raw.as_chunks::<32>().0.iter().enumerate() {
            if chunk[0] == 0x00 {
                break;
            }
            if chunk[0] == 0xe5 {
                lfn_parts.clear();
                lfn_cksum = None;
                continue;
            }
            let attr = chunk[11];
            if attr == ATTR_LFN {
                let seq = chunk[0] & 0x1f;
                let cksum = chunk[13];
                if chunk[0] & 0x40 != 0 {
                    lfn_parts.clear();
                    lfn_cksum = Some(cksum);
                }
                if lfn_cksum == Some(cksum) {
                    lfn_parts.push((seq, decode_lfn_chunk(chunk)));
                } else {
                    lfn_parts.clear();
                    lfn_cksum = None;
                }
                continue;
            }
            if (attr & ATTR_VOLUME_ID) != 0 {
                lfn_parts.clear();
                lfn_cksum = None;
                continue;
            }

            let short: [u8; 11] = chunk[..11].try_into().expect("11 bytes");
            let lfn_count = if lfn_cksum == Some(lfn_checksum(&short)) && !lfn_parts.is_empty() {
                #[allow(clippy::cast_possible_truncation)]
                let cnt = lfn_parts.len() as u8;
                cnt
            } else {
                lfn_parts.clear();
                0
            };

            let name = if lfn_count > 0 {
                lfn_parts.sort_by_key(|(seq, _)| *seq);
                let mut u16s = Vec::new();
                for (_, units) in &lfn_parts {
                    for &u in units {
                        if u == 0 || u == 0xffff {
                            break;
                        }
                        u16s.push(u);
                    }
                }
                lfn_parts.clear();
                lfn_cksum = None;
                String::from_utf16_lossy(&u16s)
            } else {
                lfn_cksum = None;
                format_83(&short)
            };

            if name == "." || name == ".." {
                continue;
            }
            let first_cluster = (u32::from(le16(chunk, 20)) << 16) | u32::from(le16(chunk, 26));
            let size = le32(chunk, 28);
            #[allow(clippy::cast_possible_truncation)]
            out.push(DirEntry {
                name,
                short_name: short,
                attr,
                first_cluster,
                size,
                dir_cluster,
                entry_offset: (slot * 32) as u32,
                lfn_count,
            });
        }
        Ok(out)
    }

    /// Case-insensitive lookup in `dir_cluster`.
    pub fn lookup(&mut self, dir_cluster: u32, name: &str) -> Result<Option<DirEntry>, FatError> {
        let entries = self.read_dir(dir_cluster)?;
        Ok(entries.into_iter().find(|e| e.name.eq_ignore_ascii_case(name)))
    }

    /// Reads bytes from a file entry at `offset`.
    pub fn read_file(&mut self, entry: &DirEntry, offset: u64, buf: &mut [u8]) -> Result<usize, FatError> {
        if entry.is_dir() {
            return Err(FatError::IsDir);
        }
        let size = u64::from(entry.size);
        if offset >= size || buf.is_empty() {
            return Ok(0);
        }
        #[allow(clippy::cast_possible_truncation)]
        let want = (size - offset).min(buf.len() as u64) as usize;
        let chain = self.cluster_chain(entry.first_cluster)?;
        let cb = self.cluster_bytes();
        let mut done = 0usize;
        while done < want {
            #[allow(clippy::cast_possible_truncation)]
            let pos = offset as usize + done;
            let ci = pos / cb;
            let in_c = pos % cb;
            let take = (want - done).min(cb - in_c);
            let Some(&c) = chain.get(ci) else {
                break;
            };
            self.io
                .read_at(self.cluster_offset(c) + in_c as u64, &mut buf[done..done + take])?;
            done += take;
        }
        Ok(done)
    }

    fn update_dir_entry(&mut self, entry: &DirEntry) -> Result<(), FatError> {
        let chain = self.cluster_chain(entry.dir_cluster)?;
        let raw = dir_entry(entry.short_name, entry.attr, entry.first_cluster, entry.size);
        self.write_chain_at(&chain, entry.entry_offset as usize, &raw)
    }

    /// Writes `data` at `offset` in `entry`, allocating clusters and updating
    /// the on-disk directory entry as needed.
    pub fn write_file(&mut self, entry: &mut DirEntry, offset: u64, data: &[u8]) -> Result<usize, FatError> {
        if entry.is_dir() {
            return Err(FatError::IsDir);
        }
        if data.is_empty() {
            return Ok(0);
        }
        let end_u64 = offset.checked_add(data.len() as u64).ok_or(FatError::NoSpace)?;
        let end = u32::try_from(end_u64).map_err(|_| FatError::NoSpace)?;
        let cb = self.cluster_bytes();
        let need_clusters = (end as usize).div_ceil(cb);

        let mut chain = self.cluster_chain(entry.first_cluster)?;
        while chain.len() < need_clusters {
            let nc = self.alloc_cluster(true)?;
            if let Some(&last) = chain.last() {
                self.fat_write(last, nc)?;
            } else {
                entry.first_cluster = nc;
            }
            chain.push(nc);
        }

        #[allow(clippy::cast_possible_truncation)]
        self.write_chain_at(&chain, offset as usize, data)?;
        if end > entry.size {
            entry.size = end;
        }
        self.update_dir_entry(entry)?;
        Ok(data.len())
    }

    /// Truncates (or extends with zeros) a file to `new_size` bytes.
    pub fn truncate_file(&mut self, entry: &mut DirEntry, new_size: u32) -> Result<(), FatError> {
        if entry.is_dir() {
            return Err(FatError::IsDir);
        }
        let cb = self.cluster_bytes();
        let need = (new_size as usize).div_ceil(cb);
        let mut chain = self.cluster_chain(entry.first_cluster)?;
        if need == 0 {
            if entry.first_cluster >= 2 {
                self.free_chain(entry.first_cluster)?;
                entry.first_cluster = 0;
            }
        } else if need < chain.len() {
            let cut = chain[need - 1];
            let rest = chain[need];
            self.fat_write(cut, EOC)?;
            self.free_chain(rest)?;
        } else {
            while chain.len() < need {
                let nc = self.alloc_cluster(true)?;
                if let Some(&last) = chain.last() {
                    self.fat_write(last, nc)?;
                } else {
                    entry.first_cluster = nc;
                }
                chain.push(nc);
            }
        }
        entry.size = new_size;
        self.update_dir_entry(entry)
    }

    /// Creates a new file or subdirectory inside `dir_cluster`.
    pub fn create(&mut self, dir_cluster: u32, name: &str, is_dir: bool) -> Result<DirEntry, FatError> {
        if name.is_empty() || name == "." || name == ".." || name.contains('/') || name.len() > 255 {
            return Err(FatError::InvalidName);
        }
        if self.lookup(dir_cluster, name)?.is_some() {
            return Err(FatError::AlreadyExists);
        }

        let existing: Vec<[u8; 11]> = self.read_dir(dir_cluster)?.into_iter().map(|e| e.short_name).collect();
        let (short, lfns) = match short_name(name) {
            Ok(s) if !existing.contains(&s) && name == format_83(&s) => (s, Vec::new()),
            Ok(s) if !existing.contains(&s) && name.eq_ignore_ascii_case(&format_83(&s)) => (s, Vec::new()),
            _ => {
                let alias = make_short_alias(name, &existing);
                let l = encode_lfn_entries(name, &alias);
                (alias, l)
            }
        };

        let first_cluster = if is_dir {
            let c = self.alloc_cluster(true)?;
            let parent_c = if dir_cluster == self.root_cluster {
                0
            } else {
                dir_cluster
            };
            let mut init = [0u8; 64];
            init[0..32].copy_from_slice(&dir_entry(*b".          ", ATTR_DIR, c, 0));
            init[32..64].copy_from_slice(&dir_entry(*b"..         ", ATTR_DIR, parent_c, 0));
            self.io.write_at(self.cluster_offset(c), &init)?;
            c
        } else {
            0
        };
        let attr = if is_dir { ATTR_DIR } else { ATTR_ARCHIVE };
        let short_raw = dir_entry(short, attr, first_cluster, 0);

        let need_slots = lfns.len() + 1;
        let (mut chain, raw) = self.read_chain_bytes(dir_cluster)?;
        let total_slots = raw.len() / 32;
        let mut run_start = None;
        let mut run_len = 0usize;
        for slot in 0..total_slots {
            let b0 = raw[slot * 32];
            if b0 == 0x00 || b0 == 0xe5 {
                if run_len == 0 {
                    run_start = Some(slot);
                }
                run_len += 1;
                if run_len >= need_slots {
                    break;
                }
            } else {
                run_start = None;
                run_len = 0;
            }
        }

        let start_slot = if run_len >= need_slots {
            run_start.expect("run_start")
        } else {
            // Grow directory by one zeroed cluster.
            let nc = self.alloc_cluster(true)?;
            let last = *chain.last().ok_or(FatError::Corrupt)?;
            self.fat_write(last, nc)?;
            chain.push(nc);
            total_slots
        };

        let mut records = Vec::with_capacity(need_slots * 32);
        for l in &lfns {
            records.extend_from_slice(l);
        }
        records.extend_from_slice(&short_raw);
        self.write_chain_at(&chain, start_slot * 32, &records)?;

        #[allow(clippy::cast_possible_truncation)]
        Ok(DirEntry {
            name: String::from(name),
            short_name: short,
            attr,
            first_cluster,
            size: 0,
            dir_cluster,
            entry_offset: ((start_slot + lfns.len()) * 32) as u32,
            lfn_count: lfns.len() as u8,
        })
    }

    fn delete_dir_slots(&mut self, entry: &DirEntry) -> Result<(), FatError> {
        let chain = self.cluster_chain(entry.dir_cluster)?;
        let short_slot = entry.entry_offset as usize / 32;
        let first_slot = short_slot.saturating_sub(usize::from(entry.lfn_count));
        for s in first_slot..=short_slot {
            self.write_chain_at(&chain, s * 32, &[0xe5])?;
        }
        Ok(())
    }

    /// Removes file or empty directory `name` from `dir_cluster`.
    pub fn remove(&mut self, dir_cluster: u32, name: &str) -> Result<(), FatError> {
        let entry = self.lookup(dir_cluster, name)?.ok_or(FatError::NotFound)?;
        if entry.is_dir() && !self.read_dir(entry.first_cluster)?.is_empty() {
            return Err(FatError::NotEmpty);
        }
        self.delete_dir_slots(&entry)?;
        if entry.first_cluster >= 2 {
            self.free_chain(entry.first_cluster)?;
        }
        Ok(())
    }

    /// Renames `old_name` in `dir_cluster` to `new_name` (in the same directory).
    pub fn rename(&mut self, dir_cluster: u32, old_name: &str, new_name: &str) -> Result<DirEntry, FatError> {
        if old_name.eq_ignore_ascii_case(new_name) && old_name == new_name {
            return self.lookup(dir_cluster, old_name)?.ok_or(FatError::NotFound);
        }
        let old = self.lookup(dir_cluster, old_name)?.ok_or(FatError::NotFound)?;
        if !old_name.eq_ignore_ascii_case(new_name) && self.lookup(dir_cluster, new_name)?.is_some() {
            return Err(FatError::AlreadyExists);
        }

        // Remove old directory slots without freeing its cluster chain, then create new slots pointing to the same chain.
        self.delete_dir_slots(&old)?;
        let existing: Vec<[u8; 11]> = self.read_dir(dir_cluster)?.into_iter().map(|e| e.short_name).collect();
        let (short, lfns) = match short_name(new_name) {
            Ok(s) if !existing.contains(&s) && new_name.eq_ignore_ascii_case(&format_83(&s)) => (s, Vec::new()),
            _ => {
                let alias = make_short_alias(new_name, &existing);
                let l = encode_lfn_entries(new_name, &alias);
                (alias, l)
            }
        };
        let short_raw = dir_entry(short, old.attr, old.first_cluster, old.size);
        let need_slots = lfns.len() + 1;
        let (mut chain, raw) = self.read_chain_bytes(dir_cluster)?;
        let total_slots = raw.len() / 32;
        let mut run_start = None;
        let mut run_len = 0usize;
        for slot in 0..total_slots {
            let b0 = raw[slot * 32];
            if b0 == 0x00 || b0 == 0xe5 {
                if run_len == 0 {
                    run_start = Some(slot);
                }
                run_len += 1;
                if run_len >= need_slots {
                    break;
                }
            } else {
                run_start = None;
                run_len = 0;
            }
        }
        let start_slot = if run_len >= need_slots {
            run_start.expect("run_start")
        } else {
            let nc = self.alloc_cluster(true)?;
            let last = *chain.last().ok_or(FatError::Corrupt)?;
            self.fat_write(last, nc)?;
            chain.push(nc);
            total_slots
        };
        let mut records = Vec::with_capacity(need_slots * 32);
        for l in &lfns {
            records.extend_from_slice(l);
        }
        records.extend_from_slice(&short_raw);
        self.write_chain_at(&chain, start_slot * 32, &records)?;

        #[allow(clippy::cast_possible_truncation)]
        Ok(DirEntry {
            name: String::from(new_name),
            short_name: short,
            attr: old.attr,
            first_cluster: old.first_cluster,
            size: old.size,
            dir_cluster,
            entry_offset: ((start_slot + lfns.len()) * 32) as u32,
            lfn_count: lfns.len() as u8,
        })
    }

    /// Updates `FSInfo` hints and flushes the backing device.
    pub fn flush(&mut self) -> Result<(), FatError> {
        if self.fsinfo_sector != 0 {
            let off = u64::from(self.fsinfo_sector) * u64::from(self.bytes_per_sector);
            let mut fsi = [0u8; 512];
            if self.io.read_at(off, &mut fsi).is_ok() && le32(&fsi, 0) == 0x4161_5252 && le32(&fsi, 484) == 0x6141_7272
            {
                // Set free cluster count to unknown (0xffff_ffff) so fsck doesn't complain without a full scan,
                // and write our accurate next_free hint.
                fsi[488..492].copy_from_slice(&0xffff_ffffu32.to_le_bytes());
                fsi[492..496].copy_from_slice(&self.next_free.to_le_bytes());
                let _ = self.io.write_at(off, &fsi);
            }
        }
        self.io.flush()
    }
}

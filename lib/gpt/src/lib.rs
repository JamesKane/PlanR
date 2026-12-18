//! GUID Partition Table parser and writer (UEFI 2.10 §5.3), with protective MBR.
//!
//! Shared between `xtask` (disk image builder), `disk/parts`, `disk/gpt`, and
//! `/boot/boot`.

#![no_std]

extern crate alloc;

use alloc::format;
use alloc::string::String;
use alloc::vec;
use alloc::vec::Vec;
use core::fmt;

use flate::crc32;

/// Standard logical sector size (512 bytes).
pub const SECTOR: u64 = 512;
/// Standard GPT partition entry count (128).
pub const ENTRIES: u64 = 128;
/// Standard GPT partition entry size (128 bytes).
pub const ENTRY_SIZE: u64 = 128;
/// Sectors taken by the partition entry array: 128 × 128 / 512 = 32.
pub const ENTRY_SECTORS: u64 = ENTRIES * ENTRY_SIZE / SECTOR;

/// A GUID in canonical form; [`Guid::to_bytes`] gives the on-disk
/// mixed-endian layout.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Guid(pub u32, pub u16, pub u16, pub [u8; 8]);

impl Guid {
    /// All-zero GUID (marks an unused GPT partition entry).
    pub const ZERO: Guid = Guid(0, 0, 0, [0; 8]);

    /// EFI System Partition (`C12A7328-F81F-11D2-BA4B-00A0C93EC93B`).
    pub const ESP: Guid = Guid(
        0xc12a_7328,
        0xf81f,
        0x11d2,
        [0xba, 0x4b, 0x00, 0xa0, 0xc9, 0x3e, 0xc9, 0x3b],
    );

    /// Plan 9 / 9front / Plan R partition (`C91818F9-8025-47AF-89D2-F030D7000C2C`).
    pub const PLAN9: Guid = Guid(
        0xc918_18f9,
        0x8025,
        0x47af,
        [0x89, 0xd2, 0xf0, 0x30, 0xd7, 0x00, 0x0c, 0x2c],
    );

    /// Encodes the GUID in UEFI mixed-endian byte order.
    #[must_use]
    pub fn to_bytes(self) -> [u8; 16] {
        let mut b = [0; 16];
        b[..4].copy_from_slice(&self.0.to_le_bytes());
        b[4..6].copy_from_slice(&self.1.to_le_bytes());
        b[6..8].copy_from_slice(&self.2.to_le_bytes());
        b[8..].copy_from_slice(&self.3);
        b
    }

    /// Decodes a GUID from UEFI mixed-endian bytes.
    #[must_use]
    pub fn from_bytes(b: &[u8; 16]) -> Self {
        let p0 = u32::from_le_bytes([b[0], b[1], b[2], b[3]]);
        let p1 = u16::from_le_bytes([b[4], b[5]]);
        let p2 = u16::from_le_bytes([b[6], b[7]]);
        let p3 = [b[8], b[9], b[10], b[11], b[12], b[13], b[14], b[15]];
        Self(p0, p1, p2, p3)
    }

    /// Returns `true` when this is the all-zero GUID.
    #[must_use]
    pub const fn is_zero(self) -> bool {
        self.0 == 0
            && self.1 == 0
            && self.2 == 0
            && self.3[0] == 0
            && self.3[1] == 0
            && self.3[2] == 0
            && self.3[3] == 0
            && self.3[4] == 0
            && self.3[5] == 0
            && self.3[6] == 0
            && self.3[7] == 0
    }

    /// A deterministic version-4-shaped GUID derived from `name`, so images
    /// are reproducible byte for byte.
    #[must_use]
    pub fn derived(name: &str) -> Guid {
        let h = |seed: u64| {
            name.bytes()
                .fold(seed, |h, b| (h ^ u64::from(b)).wrapping_mul(0x0000_0100_0000_01b3))
        };
        let (a, b) = (h(0xcbf2_9ce4_8422_2325), h(0x6c62_272e_07bb_0142));
        let mut d4 = b.to_be_bytes();
        d4[0] = (d4[0] & 0x3f) | 0x80; // RFC 4122 variant
        #[allow(clippy::cast_possible_truncation)]
        Guid((a >> 32) as u32, (a >> 16) as u16, ((a as u16) & 0x0fff) | 0x4000, d4)
    }

    /// Short Plan 9 / 9front type name for well-known GPT type GUIDs.
    #[must_use]
    pub fn type_name(self) -> &'static str {
        if self == Self::ESP {
            "esp"
        } else if self == Self::PLAN9 {
            "plan9"
        } else {
            "other"
        }
    }
}

impl fmt::Display for Guid {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "{:08x}-{:04x}-{:04x}-{:02x}{:02x}-{:02x}{:02x}{:02x}{:02x}{:02x}{:02x}",
            self.0,
            self.1,
            self.2,
            self.3[0],
            self.3[1],
            self.3[2],
            self.3[3],
            self.3[4],
            self.3[5],
            self.3[6],
            self.3[7]
        )
    }
}

/// One GPT partition entry.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Partition {
    pub type_guid: Guid,
    pub guid: Guid,
    pub first_lba: u64,
    pub last_lba: u64,
    pub attrs: u64,
    pub name: String,
}

impl Partition {
    /// Returns `true` when this partition is a designated Plan R EFI System
    /// Partition (matched by deterministic Plan R partition GUID or explicit
    /// `Plan R ESP` / `planr-esp` label, never a foreign OS's ESP).
    #[must_use]
    pub fn is_planr_esp(&self) -> bool {
        if self.type_guid != Guid::ESP {
            return false;
        }
        if self.guid == Guid::derived("planr-amd64-esp") || self.guid == Guid::derived("planr-arm64-esp") {
            return true;
        }
        let lower = self.name.trim().to_ascii_lowercase();
        lower == "plan r esp" || lower == "planr-esp" || lower == "planresp"
    }

    /// Returns `true` for a Plan R gefs partition: the Plan 9 type GUID
    /// (`C91818F9-8025-47AF-89D2-F030D7000C2C`) **and** either Plan R's
    /// deterministic partition GUID or the `Plan R gefs` / `planr-gefs` label.
    /// The type GUID alone is not enough: 9front and other Plan 9 systems use
    /// it too, and their partitions are not ours to mount or write.
    #[must_use]
    pub fn is_planr_fs(&self) -> bool {
        if self.type_guid != Guid::PLAN9 {
            return false;
        }
        if self.guid == Guid::derived("planr-amd64-fs") || self.guid == Guid::derived("planr-arm64-fs") {
            return true;
        }
        let lower = self.name.trim().to_ascii_lowercase();
        lower == "plan r gefs" || lower == "planr-gefs"
    }

    /// Returns the Plan 9 short `#S` partition name for `disk/parts`
    /// (`esp`, `fs`, or a sanitized label / fallback `pN`).
    #[must_use]
    pub fn sd_name(&self, index: usize) -> String {
        if self.type_guid == Guid::ESP {
            return String::from("esp");
        }
        if self.is_planr_fs() {
            return String::from("fs");
        }
        self.clean_label_or_index(index)
    }

    fn clean_label_or_index(&self, index: usize) -> String {
        let clean: String = self
            .name
            .chars()
            .filter(|c| c.is_ascii_alphanumeric() || *c == '_' || *c == '-')
            .map(|c| c.to_ascii_lowercase())
            .take(16)
            .collect();
        // `fs` and `esp` name Plan R's own partitions; `data` and `ctl` are the
        // unit's files. A foreign partition must not take any of them.
        if !clean.is_empty() && !matches!(clean.as_str(), "data" | "ctl" | "fs" | "esp") {
            clean
        } else {
            format!("p{}", index + 1)
        }
    }
}

/// Assigns collision-free `#S` partition names across all partitions on a disk.
///
/// On dual-OS disks carrying both a foreign ESP (e.g. `abyssefi`) and a Plan R
/// ESP (`planr-esp`), Plan R's ESP receives the canonical name `"esp"` while
/// foreign ESPs keep their sanitized GPT labels so they never shadow Plan R's
/// ESP or collide with each other.
#[must_use]
pub fn assign_sd_names(parts: &[Partition]) -> Vec<String> {
    let has_planr_esp = parts.iter().any(Partition::is_planr_esp);
    let mut used: Vec<String> = Vec::with_capacity(parts.len());
    for (i, p) in parts.iter().enumerate() {
        let mut name = if p.type_guid == Guid::ESP && has_planr_esp && !p.is_planr_esp() {
            let lbl = p.clean_label_or_index(i);
            if lbl == "esp" { format!("esp{}", i + 1) } else { lbl }
        } else {
            p.sd_name(i)
        };
        if used.contains(&name) {
            name = format!("p{}", i + 1);
        }
        used.push(name);
    }
    used
}

/// Decoded GPT header.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Header {
    pub my_lba: u64,
    pub alt_lba: u64,
    pub first_usable_lba: u64,
    pub last_usable_lba: u64,
    pub disk_guid: Guid,
    pub entries_lba: u64,
    pub num_entries: u32,
    pub entry_size: u32,
    pub entries_crc32: u32,
}

/// Decoded GPT table (header + non-empty partition entries).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GptTable {
    pub header: Header,
    pub partitions: Vec<Partition>,
}

/// Errors returned while parsing or encoding a GPT.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum GptError {
    BadSignature,
    BadHeaderSize,
    BadHeaderCrc,
    BadEntriesCrc,
    TooManyPartitions,
    DiskTooSmall,
    OutOfRange(String),
}

impl fmt::Display for GptError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::BadSignature => f.write_str("missing EFI PART signature"),
            Self::BadHeaderSize => f.write_str("invalid GPT header size"),
            Self::BadHeaderCrc => f.write_str("GPT header CRC-32 mismatch"),
            Self::BadEntriesCrc => f.write_str("GPT entry array CRC-32 mismatch"),
            Self::TooManyPartitions => f.write_str("too many partitions"),
            Self::DiskTooSmall => f.write_str("disk too small for GPT"),
            Self::OutOfRange(msg) => f.write_str(msg),
        }
    }
}

/// The usable LBA range for partitions on a disk of `sectors` 512-byte sectors.
#[must_use]
pub const fn usable(sectors: u64) -> (u64, u64) {
    (2 + ENTRY_SECTORS, sectors.saturating_sub(2 + ENTRY_SECTORS))
}

fn le32(b: &[u8]) -> u32 {
    u32::from_le_bytes([b[0], b[1], b[2], b[3]])
}

fn le64(b: &[u8]) -> u64 {
    u64::from_le_bytes([b[0], b[1], b[2], b[3], b[4], b[5], b[6], b[7]])
}

/// Parses and validates a GPT header from a 512-byte sector.
pub fn parse_header(sec: &[u8]) -> Result<Header, GptError> {
    if sec.len() < 92 || &sec[0..8] != b"EFI PART" {
        return Err(GptError::BadSignature);
    }
    let hdr_size = le32(&sec[12..16]) as usize;
    if hdr_size < 92 || hdr_size > sec.len() {
        return Err(GptError::BadHeaderSize);
    }
    let stored_crc = le32(&sec[16..20]);
    let mut tmp = sec[..hdr_size].to_vec();
    tmp[16..20].fill(0);
    if crc32(0, &tmp) != stored_crc {
        return Err(GptError::BadHeaderCrc);
    }
    let disk_guid = Guid::from_bytes(sec[56..72].try_into().expect("16 bytes"));
    Ok(Header {
        my_lba: le64(&sec[24..32]),
        alt_lba: le64(&sec[32..40]),
        first_usable_lba: le64(&sec[40..48]),
        last_usable_lba: le64(&sec[48..56]),
        disk_guid,
        entries_lba: le64(&sec[72..80]),
        num_entries: le32(&sec[80..84]),
        entry_size: le32(&sec[84..88]),
        entries_crc32: le32(&sec[88..92]),
    })
}

/// Parses a GPT table given its already-read header sector and raw entry array.
pub fn parse(header_sec: &[u8], entries_buf: &[u8]) -> Result<GptTable, GptError> {
    let header = parse_header(header_sec)?;
    let esize = header.entry_size as usize;
    let count = header.num_entries as usize;
    if esize < 128 || count > 1024 {
        return Err(GptError::BadHeaderSize);
    }
    let total = esize.saturating_mul(count);
    if entries_buf.len() < total {
        return Err(GptError::BadEntriesCrc);
    }
    let array = &entries_buf[..total];
    if crc32(0, array) != header.entries_crc32 {
        return Err(GptError::BadEntriesCrc);
    }

    let mut partitions = Vec::new();
    for i in 0..count {
        let e = &array[i * esize..(i + 1) * esize];
        let type_guid = Guid::from_bytes(e[0..16].try_into().expect("16 bytes"));
        if type_guid.is_zero() {
            continue;
        }
        let guid = Guid::from_bytes(e[16..32].try_into().expect("16 bytes"));
        let first_lba = le64(&e[32..40]);
        let last_lba = le64(&e[40..48]);
        let attrs = le64(&e[48..56]);
        let mut units = Vec::with_capacity(36);
        for j in 0..36 {
            let u = u16::from_le_bytes([e[56 + 2 * j], e[57 + 2 * j]]);
            if u == 0 {
                break;
            }
            units.push(u);
        }
        let name = String::from_utf16_lossy(&units);
        partitions.push(Partition {
            type_guid,
            guid,
            first_lba,
            last_lba,
            attrs,
            name,
        });
    }
    Ok(GptTable { header, partitions })
}

/// Parses a GPT from a complete in-memory disk image (trying primary at LBA 1,
/// then falling back to backup at the last LBA).
pub fn parse_disk(disk: &[u8]) -> Result<GptTable, GptError> {
    let sectors = disk.len() as u64 / SECTOR;
    if sectors < 2 + ENTRY_SECTORS * 2 + 2 {
        return Err(GptError::DiskTooSmall);
    }
    let try_at = |hdr_lba: u64| -> Result<GptTable, GptError> {
        let off = usize::try_from(hdr_lba * SECTOR).map_err(|_| GptError::DiskTooSmall)?;
        let hdr = parse_header(&disk[off..off + 512])?;
        let eoff = usize::try_from(hdr.entries_lba * SECTOR).map_err(|_| GptError::DiskTooSmall)?;
        let elen = (hdr.num_entries as usize).saturating_mul(hdr.entry_size as usize);
        if eoff.checked_add(elen).is_none_or(|end| end > disk.len()) {
            return Err(GptError::BadEntriesCrc);
        }
        parse(&disk[off..off + 512], &disk[eoff..eoff + elen])
    };
    try_at(1).or_else(|_| try_at(sectors - 1))
}

/// Encoded GPT structures ready to be written to a block device.
#[derive(Debug, Clone)]
pub struct EncodedGpt {
    /// Sector 0: protective MBR (512 bytes).
    pub mbr: [u8; 512],
    /// Sector 1: primary GPT header (512 bytes).
    pub primary_header: [u8; 512],
    /// Backup GPT header at `backup_lba` (512 bytes).
    pub backup_header: [u8; 512],
    /// 16 KiB partition entry array (written at LBA 2 and `backup_entries_lba`).
    pub entries: Vec<u8>,
    pub backup_entries_lba: u64,
    pub backup_lba: u64,
}

/// Encodes protective MBR, primary GPT, and backup GPT for a disk of `sectors`
/// 512-byte sectors.
pub fn encode_tables(sectors: u64, disk_guid: Guid, parts: &[Partition]) -> Result<EncodedGpt, GptError> {
    if sectors < 2 + ENTRY_SECTORS * 2 + 2 {
        return Err(GptError::DiskTooSmall);
    }
    let (first, last) = usable(sectors);
    if parts.len() as u64 > ENTRIES {
        return Err(GptError::TooManyPartitions);
    }
    for p in parts {
        if p.first_lba < first || p.last_lba > last || p.first_lba > p.last_lba {
            return Err(GptError::OutOfRange(format!(
                "partition {:?} outside usable range {first}..={last}",
                p.name
            )));
        }
    }

    let mut mbr = [0u8; 512];
    mbr[446..462].copy_from_slice(&{
        let mut e = [0u8; 16];
        e[1..4].copy_from_slice(&[0x00, 0x02, 0x00]); // CHS of LBA 1
        e[4] = 0xee;
        e[5..8].copy_from_slice(&[0xff, 0xff, 0xff]);
        e[8..12].copy_from_slice(&1u32.to_le_bytes());
        e[12..16].copy_from_slice(&u32::try_from(sectors - 1).unwrap_or(u32::MAX).to_le_bytes());
        e
    });
    mbr[510] = 0x55;
    mbr[511] = 0xaa;

    let mut array = vec![0u8; usize::try_from(ENTRIES * ENTRY_SIZE).expect("small")];
    for (i, p) in parts.iter().enumerate() {
        let e = &mut array[i * 128..(i + 1) * 128];
        e[..16].copy_from_slice(&p.type_guid.to_bytes());
        e[16..32].copy_from_slice(&p.guid.to_bytes());
        e[32..40].copy_from_slice(&p.first_lba.to_le_bytes());
        e[40..48].copy_from_slice(&p.last_lba.to_le_bytes());
        e[48..56].copy_from_slice(&p.attrs.to_le_bytes());
        for (j, u) in p.name.encode_utf16().take(36).enumerate() {
            e[56 + 2 * j..58 + 2 * j].copy_from_slice(&u.to_le_bytes());
        }
    }
    let array_crc = crc32(0, &array);

    let make_header = |my_lba: u64, alt_lba: u64, entries_lba: u64| {
        let mut sec = [0u8; 512];
        let h = &mut sec[..92];
        h[..8].copy_from_slice(b"EFI PART");
        h[8..12].copy_from_slice(&0x0001_0000u32.to_le_bytes());
        h[12..16].copy_from_slice(&92u32.to_le_bytes());
        h[24..32].copy_from_slice(&my_lba.to_le_bytes());
        h[32..40].copy_from_slice(&alt_lba.to_le_bytes());
        h[40..48].copy_from_slice(&first.to_le_bytes());
        h[48..56].copy_from_slice(&last.to_le_bytes());
        h[56..72].copy_from_slice(&disk_guid.to_bytes());
        h[72..80].copy_from_slice(&entries_lba.to_le_bytes());
        #[allow(clippy::cast_possible_truncation)]
        h[80..84].copy_from_slice(&(ENTRIES as u32).to_le_bytes());
        #[allow(clippy::cast_possible_truncation)]
        h[84..88].copy_from_slice(&(ENTRY_SIZE as u32).to_le_bytes());
        h[88..92].copy_from_slice(&array_crc.to_le_bytes());
        let crc = crc32(0, h);
        h[16..20].copy_from_slice(&crc.to_le_bytes());
        sec
    };

    let backup_lba = sectors - 1;
    let backup_entries_lba = backup_lba - ENTRY_SECTORS;
    Ok(EncodedGpt {
        mbr,
        primary_header: make_header(1, backup_lba, 2),
        backup_header: make_header(backup_lba, 1, backup_entries_lba),
        entries: array,
        backup_entries_lba,
        backup_lba,
    })
}

/// Writes the protective MBR, primary, and backup GPT into `disk`.
pub fn write(disk: &mut [u8], disk_guid: Guid, parts: &[Partition]) -> Result<(), GptError> {
    let sectors = disk.len() as u64 / SECTOR;
    let enc = encode_tables(sectors, disk_guid, parts)?;
    let at = |lba: u64| usize::try_from(lba * SECTOR).expect("disk fits in memory");
    disk[..512].copy_from_slice(&enc.mbr);
    disk[at(1)..at(1) + 512].copy_from_slice(&enc.primary_header);
    disk[at(2)..at(2) + enc.entries.len()].copy_from_slice(&enc.entries);
    disk[at(enc.backup_entries_lba)..at(enc.backup_entries_lba) + enc.entries.len()].copy_from_slice(&enc.entries);
    disk[at(enc.backup_lba)..at(enc.backup_lba) + 512].copy_from_slice(&enc.backup_header);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use alloc::string::ToString as _;

    #[test]
    fn esp_and_plan9_guids() {
        assert_eq!(
            Guid::ESP.to_bytes(),
            [
                0x28, 0x73, 0x2a, 0xc1, 0x1f, 0xf8, 0xd2, 0x11, 0xba, 0x4b, 0x00, 0xa0, 0xc9, 0x3e, 0xc9, 0x3b
            ]
        );
        assert_eq!(Guid::from_bytes(&Guid::PLAN9.to_bytes()), Guid::PLAN9);
        assert_eq!(Guid::PLAN9.to_string(), "c91818f9-8025-47af-89d2-f030d7000c2c");
    }

    #[test]
    fn derived_guids_are_stable_and_distinct() {
        assert_eq!(Guid::derived("a"), Guid::derived("a"));
        assert_ne!(Guid::derived("a"), Guid::derived("b"));
        assert_eq!(Guid::derived("a").2 >> 12, 4);
    }

    #[test]
    fn write_and_parse_roundtrip_with_backup_fallback() {
        let sectors = 8192u64;
        let mut disk = vec![0u8; usize::try_from(sectors * SECTOR).unwrap()];
        let (first, last) = usable(sectors);
        let parts = vec![
            Partition {
                type_guid: Guid::ESP,
                guid: Guid::derived("esp"),
                first_lba: first,
                last_lba: first + 2047,
                attrs: 0,
                name: String::from("Plan R ESP"),
            },
            Partition {
                type_guid: Guid::PLAN9,
                guid: Guid::derived("gefs"),
                first_lba: first + 2048,
                last_lba: last,
                attrs: 0,
                name: String::from("Plan R gefs"),
            },
        ];
        write(&mut disk, Guid::derived("disk"), &parts).unwrap();

        let tbl = parse_disk(&disk).unwrap();
        assert_eq!(tbl.header.disk_guid, Guid::derived("disk"));
        assert_eq!(tbl.partitions, parts);
        assert_eq!(tbl.partitions[0].sd_name(0), "esp");
        assert_eq!(tbl.partitions[1].sd_name(1), "fs");

        // Corrupt primary header -> must fall back to backup GPT.
        disk[512] ^= 0xff;
        let tbl2 = parse_disk(&disk).unwrap();
        assert_eq!(tbl2.partitions, parts);
    }

    #[test]
    fn dual_os_nvme_assigns_non_colliding_esp_names() {
        let parts = vec![
            Partition {
                type_guid: Guid::ESP,
                guid: Guid::derived("abyssefi"),
                first_lba: 2048,
                last_lba: 100_000,
                attrs: 0,
                name: String::from("abyssefi"),
            },
            Partition {
                type_guid: Guid::derived("freebsd-ufs"),
                guid: Guid::derived("abyssroot"),
                first_lba: 100_001,
                last_lba: 500_000,
                attrs: 0,
                name: String::from("abyssroot"),
            },
            Partition {
                type_guid: Guid::ESP,
                guid: Guid::derived("planr-amd64-esp"),
                first_lba: 500_001,
                last_lba: 600_000,
                attrs: 0,
                name: String::from("planr-esp"),
            },
            Partition {
                type_guid: Guid::PLAN9,
                guid: Guid::derived("planr-amd64-fs"),
                first_lba: 600_001,
                last_lba: 900_000,
                attrs: 0,
                name: String::from("planr-gefs"),
            },
        ];
        assert!(!parts[0].is_planr_esp());
        assert!(!parts[1].is_planr_fs());
        assert!(parts[2].is_planr_esp());
        assert!(parts[3].is_planr_fs());
        assert_eq!(assign_sd_names(&parts), vec!["abyssefi", "abyssroot", "esp", "fs"]);
    }

    #[test]
    fn foreign_plan9_partitions_are_not_ours() {
        let mk = |name: &str, guid: Guid| Partition {
            type_guid: Guid::PLAN9,
            guid,
            first_lba: 2048,
            last_lba: 4095,
            attrs: 0,
            name: String::from(name),
        };
        for label in ["", "plan9", "9front", "fs", "gefs", "myfs"] {
            let p = mk(label, Guid::derived("someone-else"));
            assert!(!p.is_planr_fs(), "label {label:?}");
            assert_ne!(p.sd_name(0), "fs", "label {label:?}");
        }
        assert!(mk("Plan R gefs", Guid::derived("x")).is_planr_fs());
        assert!(mk("planr-gefs", Guid::derived("x")).is_planr_fs());
        assert!(mk("anything", Guid::derived("planr-arm64-fs")).is_planr_fs());
        // The right label on the wrong type GUID is still not ours.
        let mut p = mk("planr-gefs", Guid::derived("x"));
        p.type_guid = Guid::ESP;
        assert!(!p.is_planr_fs());
    }
}

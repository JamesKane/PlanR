//! The bootable disk image: GPT with a single FAT32 ESP.

use std::path::Path;

use fat::{Dir, Volume};
use gpt::{Guid, Partition, SECTOR};

use crate::arch::Arch;

/// Whole-disk size. Generous for an ESP; the file is mostly zeros.
const DISK_BYTES: u64 = 64 << 20;
/// First partition at 1 MiB, the usual alignment.
const ESP_FIRST_LBA: u64 = 2048;

/// What goes on the ESP.
#[derive(Debug)]
pub(crate) struct Contents<'a> {
    pub(crate) loader: &'a Path,
    pub(crate) kernel: &'a Path,
    /// `\planr\boot.arc`.
    pub(crate) archive: &'a Path,
    /// `\planr\plan9.ini`.
    pub(crate) config: &'a str,
}

pub(crate) fn write(arch: Arch, c: &Contents<'_>, out: &Path) -> Result<(), String> {
    let read = |p: &Path| std::fs::read(p).map_err(|e| format!("{}: {e}", p.display()));
    let mut root = Dir::default();
    root.insert(&format!("EFI/BOOT/{}", arch.boot_file()), read(c.loader)?)?;
    root.insert("PLANR/KERNEL", read(c.kernel)?)?;
    root.insert("PLANR/BOOT.ARC", read(c.archive)?)?;
    root.insert("PLANR/PLAN9.INI", c.config.as_bytes().to_vec())?;
    // Marks the volume as one 9boot may write: it saves the previous boot's
    // log ring here, and never creates the file itself.
    root.insert("PLANR/LAST.LOG", Vec::new())?;

    let sectors = DISK_BYTES / SECTOR;
    let (_, last) = gpt::usable(sectors);
    let esp = Partition {
        type_guid: Guid::ESP,
        guid: Guid::derived(&format!("planr-{arch}-esp")),
        first_lba: ESP_FIRST_LBA,
        last_lba: last,
        attrs: 0,
        name: String::from("Plan R ESP"),
    };
    let vol = Volume {
        sectors: u32::try_from(last - ESP_FIRST_LBA + 1).map_err(|_| "ESP too large")?,
        hidden: u32::try_from(ESP_FIRST_LBA).expect("small"),
        label: "PLANR ESP",
        serial: crate::crc32::crc32(format!("planr-{arch}").as_bytes()),
    };
    let fs = fat::build(&vol, &root)?;

    let mut disk = vec![0u8; usize::try_from(DISK_BYTES).expect("fits")];
    let off = usize::try_from(ESP_FIRST_LBA * SECTOR).expect("fits");
    disk[off..off + fs.len()].copy_from_slice(&fs);
    gpt::write(&mut disk, Guid::derived(&format!("planr-{arch}-disk")), &[esp]).map_err(|e| e.to_string())?;

    if let Some(dir) = out.parent() {
        std::fs::create_dir_all(dir).map_err(|e| format!("{}: {e}", dir.display()))?;
    }
    std::fs::write(out, &disk).map_err(|e| format!("{}: {e}", out.display()))
}

/// Persistent root disk image: 128 MiB GPT with a 64 MiB FAT32 ESP and a
/// populated `gefs` Plan 9 root partition, verified with `gefs::GefsStore::check`
/// on the host before writing.
pub(crate) fn write_gefs(
    arch: Arch,
    c: &Contents<'_>,
    files: &[(String, Vec<u8>, u32)],
    out: &Path,
) -> Result<(), String> {
    const GEFS_DISK_BYTES: u64 = 128 << 20;
    const ESP_SECTORS: u64 = 131_072; // 64 MiB
    const GEFS_FIRST_LBA: u64 = ESP_FIRST_LBA + ESP_SECTORS; // 65 MiB (16 KiB aligned)

    let read = |p: &Path| std::fs::read(p).map_err(|e| format!("{}: {e}", p.display()));
    let mut root = Dir::default();
    root.insert(&format!("EFI/BOOT/{}", arch.boot_file()), read(c.loader)?)?;
    root.insert("PLANR/KERNEL", read(c.kernel)?)?;
    root.insert("PLANR/BOOT.ARC", read(c.archive)?)?;
    root.insert("PLANR/PLAN9.INI", c.config.as_bytes().to_vec())?;
    root.insert("PLANR/LAST.LOG", Vec::new())?;

    let sectors = GEFS_DISK_BYTES / SECTOR;
    let (_, last_usable) = gpt::usable(sectors);
    let esp_last = ESP_FIRST_LBA + ESP_SECTORS - 1;
    // Align gefs partition length down to a 16 KiB block multiple.
    let gefs_sectors = ((last_usable - GEFS_FIRST_LBA + 1) / 32) * 32;
    let gefs_last = GEFS_FIRST_LBA + gefs_sectors - 1;

    let esp = Partition {
        type_guid: Guid::ESP,
        guid: Guid::derived(&format!("planr-{arch}-esp")),
        first_lba: ESP_FIRST_LBA,
        last_lba: esp_last,
        attrs: 0,
        name: String::from("Plan R ESP"),
    };
    let gefs_part = Partition {
        type_guid: Guid::PLAN9,
        guid: Guid::derived(&format!("planr-{arch}-fs")),
        first_lba: GEFS_FIRST_LBA,
        last_lba: gefs_last,
        attrs: 0,
        name: String::from("Plan R gefs"),
    };

    let vol = Volume {
        sectors: u32::try_from(ESP_SECTORS).expect("fits"),
        hidden: u32::try_from(ESP_FIRST_LBA).expect("fits"),
        label: "PLANR ESP",
        serial: crate::crc32::crc32(format!("planr-{arch}").as_bytes()),
    };
    let esp_fs = fat::build(&vol, &root)?;

    let gefs_bytes = usize::try_from(gefs_sectors * SECTOR).expect("fits");
    let mut gfs = gefs::GefsFs::ream(gefs::MemBlockIo::new(gefs_bytes), "eve").map_err(|e| e.to_string())?;
    let main_root = gfs.attach("main").map_err(|e| e.to_string())?;
    // Create standard Plan R mountpoint directories in the persistent root.
    for dir in ["dev", "fd", "env", "proc", "srv", "bin", "tmp", "n", "usr"] {
        if gfs.walk(&main_root, dir).is_err() {
            let _ = gfs.create(&main_root, dir, gefs::fs::DMDIR | 0o755, "eve");
        }
    }
    if let Ok(n_dir) = gfs.walk(&main_root, "n") {
        for sub in ["adm", "dump", "esp"] {
            let _ = gfs.create(&n_dir, sub, gefs::fs::DMDIR | 0o755, "eve");
        }
    }
    if let Ok(usr_dir) = gfs.walk(&main_root, "usr") {
        let eve_dir = gfs
            .walk(&usr_dir, "eve")
            .or_else(|_| gfs.create(&usr_dir, "eve", gefs::fs::DMDIR | 0o755, "eve"))
            .map_err(|e| e.to_string())?;
        let _ = gfs.create(&eve_dir, "tmp", gefs::fs::DMDIR | 0o775, "eve");
    }

    for (path, data, mode) in files {
        gfs.populate_file("main", path, *mode, data, "eve")
            .map_err(|e| format!("gefs populate {path}: {e}"))?;
    }
    gfs.store.sync().map_err(|e| format!("gefs sync: {e}"))?;
    gfs.store.check().map_err(|e| format!("gefs check: {e}"))?;
    let gefs_img = gfs.store.io.data;

    let mut disk = vec![0u8; usize::try_from(GEFS_DISK_BYTES).expect("fits")];
    let esp_off = usize::try_from(ESP_FIRST_LBA * SECTOR).expect("fits");
    disk[esp_off..esp_off + esp_fs.len()].copy_from_slice(&esp_fs);
    let gefs_off = usize::try_from(GEFS_FIRST_LBA * SECTOR).expect("fits");
    disk[gefs_off..gefs_off + gefs_img.len()].copy_from_slice(&gefs_img);
    gpt::write(
        &mut disk,
        Guid::derived(&format!("planr-{arch}-gefs")),
        &[esp, gefs_part],
    )
    .map_err(|e| e.to_string())?;

    if let Some(dir) = out.parent() {
        std::fs::create_dir_all(dir).map_err(|e| format!("{}: {e}", dir.display()))?;
    }
    std::fs::write(out, &disk).map_err(|e| format!("{}: {e}", out.display()))
}

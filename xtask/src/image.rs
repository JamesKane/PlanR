//! The bootable disk image: GPT with a single FAT32 ESP.

use std::path::Path;

use fat::{Dir, Volume};
use gpt::{Guid, Partition, SECTOR};

use crate::arch::Arch;

/// Whole-disk size. Generous for an ESP; the file is mostly zeros.
const DISK_BYTES: u64 = 128 << 20;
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
    const GEFS_DISK_BYTES: u64 = 192 << 20;
    const ESP_SECTORS: u64 = 196_608; // 96 MiB
    const GEFS_FIRST_LBA: u64 = ESP_FIRST_LBA + ESP_SECTORS; // 97 MiB (16 KiB aligned)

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
    for dir in [
        "dev", "fd", "env", "proc", "srv", "bin", "tmp", "n", "mnt", "net", "usr",
    ] {
        if gfs.walk(&main_root, dir).is_err() {
            let _ = gfs.create(&main_root, dir, gefs::fs::DMDIR | 0o755, "eve");
        }
    }
    if let Ok(n_dir) = gfs.walk(&main_root, "n") {
        for sub in ["adm", "dump", "esp"] {
            let _ = gfs.create(&n_dir, sub, gefs::fs::DMDIR | 0o755, "eve");
        }
    }
    if let Ok(mnt_dir) = gfs.walk(&main_root, "mnt") {
        for sub in ["term", "factotum", "keys", "plumb", "acme", "wsys"] {
            let _ = gfs.create(&mnt_dir, sub, gefs::fs::DMDIR | 0o755, "eve");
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

/// Builds standalone partition images (`planr-esp.img` FAT32 and
/// `planr-gefs.img` populated `gefs`) in `out_dir` for flashing into
/// pre-provisioned GPT partitions on a shared dual-OS physical `NVMe`.
pub(crate) fn write_split_parts(
    arch: Arch,
    c: &Contents<'_>,
    files: &[(String, Vec<u8>, u32)],
    out_dir: &Path,
) -> Result<(std::path::PathBuf, std::path::PathBuf), String> {
    const ESP_SECTORS: u64 = 196_608; // 96 MiB FAT32
    const GEFS_BYTES: usize = 96 << 20; // 96 MiB initial gefs image (16 KiB aligned)

    let read = |p: &Path| std::fs::read(p).map_err(|e| format!("{}: {e}", p.display()));
    let mut root = Dir::default();
    root.insert(&format!("EFI/BOOT/{}", arch.boot_file()), read(c.loader)?)?;
    root.insert("PLANR/KERNEL", read(c.kernel)?)?;
    root.insert("PLANR/BOOT.ARC", read(c.archive)?)?;
    root.insert("PLANR/PLAN9.INI", c.config.as_bytes().to_vec())?;
    root.insert("PLANR/LAST.LOG", Vec::new())?;

    let vol = Volume {
        sectors: u32::try_from(ESP_SECTORS).expect("fits"),
        hidden: 0,
        label: "PLANR ESP",
        serial: crate::crc32::crc32(format!("planr-{arch}-split").as_bytes()),
    };
    let esp_fs = fat::build(&vol, &root)?;

    let mut gfs = gefs::GefsFs::ream(gefs::MemBlockIo::new(GEFS_BYTES), "eve").map_err(|e| e.to_string())?;
    let main_root = gfs.attach("main").map_err(|e| e.to_string())?;
    for dir in [
        "dev", "fd", "env", "proc", "srv", "bin", "tmp", "n", "mnt", "net", "usr",
    ] {
        if gfs.walk(&main_root, dir).is_err() {
            let _ = gfs.create(&main_root, dir, gefs::fs::DMDIR | 0o755, "eve");
        }
    }
    if let Ok(n_dir) = gfs.walk(&main_root, "n") {
        for sub in ["adm", "dump", "esp"] {
            let _ = gfs.create(&n_dir, sub, gefs::fs::DMDIR | 0o755, "eve");
        }
    }
    if let Ok(mnt_dir) = gfs.walk(&main_root, "mnt") {
        for sub in ["term", "factotum", "keys", "plumb", "acme", "wsys"] {
            let _ = gfs.create(&mnt_dir, sub, gefs::fs::DMDIR | 0o755, "eve");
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

    std::fs::create_dir_all(out_dir).map_err(|e| format!("{}: {e}", out_dir.display()))?;
    let esp_path = out_dir.join("planr-esp.img");
    let gefs_path = out_dir.join("planr-gefs.img");
    std::fs::write(&esp_path, &esp_fs).map_err(|e| format!("{}: {e}", esp_path.display()))?;
    std::fs::write(&gefs_path, &gefs_img).map_err(|e| format!("{}: {e}", gefs_path.display()))?;
    Ok((esp_path, gefs_path))
}

/// Host-side consistency and content check on a persistent `gefs` root disk
/// image after a guest boot has written files, taken a snapshot, and halted.
pub(crate) fn verify_gefs_after_boot(img: &Path) -> Result<(), String> {
    let disk = std::fs::read(img).map_err(|e| format!("{}: {e}", img.display()))?;
    let hdr_start = usize::try_from(SECTOR).expect("fits");
    let entries_start = usize::try_from(2 * SECTOR).expect("fits");
    let entries_end = usize::try_from((2 + gpt::ENTRY_SECTORS) * SECTOR).expect("fits");
    let tbl = gpt::parse(&disk[hdr_start..entries_start], &disk[entries_start..entries_end])
        .map_err(|e| format!("{}: gpt: {e}", img.display()))?;
    let part = tbl
        .partitions
        .iter()
        .find(|p| p.type_guid == Guid::PLAN9)
        .ok_or_else(|| format!("{}: missing Plan 9 gefs partition", img.display()))?;
    let start = usize::try_from(part.first_lba * SECTOR).expect("fits");
    let end = usize::try_from((part.last_lba + 1) * SECTOR).expect("fits");
    let io = gefs::MemBlockIo {
        data: disk[start..end].to_vec(),
    };
    let store = gefs::GefsStore::load(io).map_err(|e| format!("host gefs load: {e}"))?;
    let mut gfs = gefs::GefsFs::new(store).map_err(|e| format!("host gefs fs: {e}"))?;
    let rep = gfs.store.check().map_err(|e| format!("host gefs check: {e}"))?;
    if rep.snapshots < 3 {
        return Err(format!(
            "host gefs check: expected >=3 snapshots, got {}",
            rep.snapshots
        ));
    }

    let read_path = |gfs: &mut gefs::GefsFs<gefs::MemBlockIo>, snap: &str, elems: &[&str]| -> Result<Vec<u8>, String> {
        let mut node = gfs.attach(snap).map_err(|e| format!("attach {snap}: {e}"))?;
        for &el in elems {
            node = gfs.walk(&node, el).map_err(|e| format!("walk {snap}/{el}: {e}"))?;
        }
        let mut buf = vec![0u8; 256];
        let n = gfs.read(&node, 0, &mut buf).map_err(|e| format!("read {snap}: {e}"))?;
        buf.truncate(n);
        Ok(buf)
    };

    let main_txt = read_path(&mut gfs, "main", &["usr", "eve", "persist.txt"])?;
    if main_txt != b"after-snap\n" {
        return Err(format!(
            "host gefs main:/usr/eve/persist.txt mismatch: {:?}",
            String::from_utf8_lossy(&main_txt)
        ));
    }
    let snap_txt = read_path(&mut gfs, "p4snap", &["usr", "eve", "persist.txt"])?;
    if snap_txt != b"survived-reboot\n" {
        return Err(format!(
            "host gefs p4snap:/usr/eve/persist.txt mismatch: {:?}",
            String::from_utf8_lossy(&snap_txt)
        ));
    }
    Ok(())
}

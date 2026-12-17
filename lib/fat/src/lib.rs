//! Read/write FAT32 file system library (`no_std` + `alloc`) and ESP image
//! builder, shared between `xtask` and `cmd/dossrv`.

#![no_std]

extern crate alloc;

pub mod fs;
pub mod mkfs;

pub use fs::{BlockIo, DirEntry, FatError, FatFs, MemBlock};
pub use mkfs::{Dir, Node, Volume, build};

#[cfg(test)]
mod tests {
    use alloc::string::String;
    use alloc::vec;
    use alloc::vec::Vec;

    use super::*;

    fn test_volume() -> Vec<u8> {
        let mut root = Dir::default();
        let big: Vec<u8> = (0..5000u32).map(|i| (i % 251) as u8).collect();
        root.insert("EFI/BOOT/BOOTX64.EFI", big).unwrap();
        root.insert("PLANR/PLAN9.INI", b"console=0\n".to_vec()).unwrap();
        root.insert("EMPTY", Vec::new()).unwrap();
        build(
            &Volume {
                sectors: 70_000,
                hidden: 2048,
                label: "PLANR ESP",
                serial: 1,
            },
            &root,
        )
        .unwrap()
    }

    #[test]
    fn read_existing_esp_image() {
        let img = test_volume();
        let mut fs = FatFs::open(MemBlock(img)).unwrap();
        let root = fs.root_cluster();

        let planr = fs.lookup(root, "planr").unwrap().unwrap();
        assert!(planr.is_dir());
        let ini = fs.lookup(planr.first_cluster, "PLAN9.INI").unwrap().unwrap();
        let mut buf = vec![0u8; ini.size as usize];
        let n = fs.read_file(&ini, 0, &mut buf).unwrap();
        assert_eq!(&buf[..n], b"console=0\n");

        let efi = fs.lookup(root, "efi").unwrap().unwrap();
        let boot = fs.lookup(efi.first_cluster, "boot").unwrap().unwrap();
        let loader = fs.lookup(boot.first_cluster, "bootx64.efi").unwrap().unwrap();
        let mut lbuf = vec![0u8; loader.size as usize];
        let ln = fs.read_file(&loader, 0, &mut lbuf).unwrap();
        assert_eq!(ln, 5000);
        let expect: Vec<u8> = (0..5000u32).map(|i| (i % 251) as u8).collect();
        assert_eq!(lbuf, expect);
    }

    #[test]
    fn rw_create_lfn_rename_truncate_remove_persist() {
        let img = test_volume();
        let mut fs = FatFs::open(MemBlock(img)).unwrap();
        let root = fs.root_cluster();

        // Create subdirectory + long-file-name file + write >2 clusters.
        let sub = fs.create(root, "notes", true).unwrap();
        let mut f = fs.create(sub.first_cluster, "Long File Name Test.txt", false).unwrap();
        let payload: Vec<u8> = (0..2500u32).map(|i| ((i * 13) & 0xff) as u8).collect();
        assert_eq!(fs.write_file(&mut f, 0, &payload).unwrap(), payload.len());
        fs.flush().unwrap();

        // Re-open raw volume to prove persistence across remount.
        let raw = fs.into_inner().0;
        let mut fs2 = FatFs::open(MemBlock(raw)).unwrap();
        let sub2 = fs2.lookup(fs2.root_cluster(), "notes").unwrap().unwrap();
        let mut f2 = fs2
            .lookup(sub2.first_cluster, "Long File Name Test.txt")
            .unwrap()
            .unwrap();
        let mut got = vec![0u8; payload.len()];
        assert_eq!(fs2.read_file(&f2, 0, &mut got).unwrap(), payload.len());
        assert_eq!(got, payload);

        // Truncate + rename + remove.
        fs2.truncate_file(&mut f2, 100).unwrap();
        let renamed = fs2
            .rename(sub2.first_cluster, "Long File Name Test.txt", "short.txt")
            .unwrap();
        assert_eq!(renamed.size, 100);
        assert!(
            fs2.lookup(sub2.first_cluster, "Long File Name Test.txt")
                .unwrap()
                .is_none()
        );
        fs2.remove(sub2.first_cluster, "short.txt").unwrap();
        fs2.remove(fs2.root_cluster(), "notes").unwrap();
        assert!(fs2.lookup(fs2.root_cluster(), "notes").unwrap().is_none());
        fs2.flush().unwrap();

        // Cross-check the mutated FAT32 volume with host fsck.vfat if installed.
        #[cfg(test)]
        {
            extern crate std;
            if std::path::Path::new("/usr/bin/fsck.vfat").exists() {
                let raw2 = fs2.into_inner().0;
                let path = std::env::temp_dir().join("planr-fat-fsck.img");
                std::fs::write(&path, &raw2).unwrap();
                let out = std::process::Command::new("/usr/bin/fsck.vfat")
                    .args(["-n", "-v"])
                    .arg(&path)
                    .output()
                    .unwrap();
                let _ = std::fs::remove_file(&path);
                assert!(
                    out.status.success(),
                    "fsck.vfat failed:\n{}\n{}",
                    String::from_utf8_lossy(&out.stdout),
                    String::from_utf8_lossy(&out.stderr)
                );
            }
        }
    }

    #[test]
    fn rejects_tiny_volume() {
        assert!(
            build(
                &Volume {
                    sectors: 1000,
                    hidden: 0,
                    label: "X",
                    serial: 0,
                },
                &Dir::default(),
            )
            .is_err()
        );
    }
}

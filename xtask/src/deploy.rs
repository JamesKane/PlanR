//! Safe physical-board deployment (`cargo xtask deploy --machine x870e|opi6p`).
//!
//! Never trusts `/dev/nvme*` numbering: every target disk is verified by
//! hardware serial number (`24413C804394` on X870E, `S7LANU0Y715456L` on Orange
//! Pi 6 Plus) and GPT partition label (`planr-esp` / `planr-gefs`) before any
//! write. Never modifies `BootOrder` (`efibootmgr -n` one-shot `BootNext` only).

use std::path::Path;
use std::process::Command;

use crate::arch::Arch;

/// A Tier 1 physical reference machine.
#[derive(Clone, Copy, Debug)]
pub(crate) struct Machine {
    pub(crate) name: &'static str,
    pub(crate) arch: Arch,
    /// Default LAN address (overridable via `--host` or `PLANR_<NAME>_HOST`).
    pub(crate) default_host: &'static str,
    /// Hardware serial number of the ONLY physical `NVMe` Plan R may touch.
    pub(crate) nvme_serial: &'static str,
    /// UEFI boot entry description (never modifies `BootOrder`).
    pub(crate) boot_label: &'static str,
}

pub(crate) const MACHINES: &[Machine] = &[
    Machine {
        name: "x870e",
        arch: Arch::Amd64,
        default_host: "192.168.0.16",
        // WD PC SN740 256 GB second NVMe (shared with AbyssBSD; Fedora NVMe and SATA RAID are untouchable).
        nvme_serial: "24413C804394",
        boot_label: "Plan R",
    },
    Machine {
        name: "opi6p",
        arch: Arch::Arm64,
        default_host: "192.168.0.19",
        // Samsung 990 PRO 1 TB second NVMe (shared with AbyssBSD; Crucial P3 Ubuntu/FreeBSD is untouchable).
        nvme_serial: "S7LANU0Y715456L",
        boot_label: "Plan R",
    },
];

pub(crate) fn lookup_machine(name: &str) -> Result<Machine, String> {
    MACHINES
        .iter()
        .copied()
        .find(|m| m.name == name)
        .ok_or_else(|| format!("unknown machine {name:?} (expected x870e or opi6p)"))
}

#[allow(clippy::struct_excessive_bools)]
#[derive(Debug, Clone)]
pub(crate) struct DeployOpts {
    pub(crate) host: Option<String>,
    pub(crate) one_shot: bool,
    pub(crate) flash_gefs: bool,
    pub(crate) dry_run: bool,
    pub(crate) reboot: bool,
}

/// Parses `lsblk -nrpo NAME,TYPE,SERIAL,PARTLABEL` output to verify that
/// `planr-esp` (and optionally `planr-gefs`) reside ONLY on the disk matching
/// `expected_serial`.
pub(crate) fn verify_lsblk_layout(lsblk_out: &str, expected_serial: &str) -> Result<(String, Option<String>), String> {
    let mut disk_name: Option<String> = None;
    let mut esp_part: Option<String> = None;
    let mut gefs_part: Option<String> = None;

    for line in lsblk_out.lines() {
        let cols: Vec<&str> = line.split_whitespace().collect();
        if cols.len() < 2 {
            continue;
        }
        let name = cols[0];
        let ty = cols[1];
        if ty == "disk" && cols.get(2).is_some_and(|s| *s == expected_serial) {
            disk_name = Some(name.to_string());
        }
    }
    let disk = disk_name.ok_or_else(|| {
        format!("designated NVMe with serial {expected_serial} not found; refusing to touch any disk")
    })?;

    for line in lsblk_out.lines() {
        let cols: Vec<&str> = line.split_whitespace().collect();
        if cols.len() < 3 {
            continue;
        }
        let name = cols[0];
        let ty = cols[1];
        if ty != "part" || !name.starts_with(&disk) {
            continue;
        }
        let label = cols.last().copied().unwrap_or("");
        if label.eq_ignore_ascii_case("planr-esp") {
            esp_part = Some(name.to_string());
        } else if label.eq_ignore_ascii_case("planr-gefs") {
            gefs_part = Some(name.to_string());
        }
    }
    let esp = esp_part.ok_or_else(|| {
        format!("partition PARTLABEL=planr-esp not found on {disk} (serial {expected_serial}); run scripts/provision-planr-nvme.sh first")
    })?;
    Ok((esp, gefs_part))
}

/// Parses `efibootmgr` output to find the 4-hex-digit boot number for `label`.
pub(crate) fn parse_bootnum(efibootmgr_out: &str, label: &str) -> Option<String> {
    for line in efibootmgr_out.lines() {
        if let Some(rest) = line.strip_prefix("Boot")
            && rest.len() >= 5
            && rest[..4].chars().all(|c| c.is_ascii_hexdigit())
            && rest[4..].contains(label)
        {
            return Some(rest[..4].to_string());
        }
    }
    None
}

fn ssh_out(host: &str, cmd: &str) -> Result<String, String> {
    let out = Command::new("ssh")
        .args(["-o", "BatchMode=yes", "-o", "ConnectTimeout=10", host, cmd])
        .output()
        .map_err(|e| format!("ssh {host}: {e}"))?;
    if !out.status.success() {
        return Err(format!(
            "ssh {host} `{cmd}` failed ({}): {}",
            out.status,
            String::from_utf8_lossy(&out.stderr).trim()
        ));
    }
    Ok(String::from_utf8_lossy(&out.stdout).into_owned())
}

fn scp_to(local: &Path, host: &str, remote: &str) -> Result<(), String> {
    let dest = format!("{host}:{remote}");
    let st = Command::new("scp")
        .args(["-o", "BatchMode=yes", "-o", "ConnectTimeout=10"])
        .arg(local)
        .arg(&dest)
        .status()
        .map_err(|e| format!("scp -> {dest}: {e}"))?;
    if !st.success() {
        return Err(format!("scp {} -> {dest} failed ({st})", local.display()));
    }
    Ok(())
}

/// Deploys built Plan R artifacts to `m` over SSH with strict serial + partition checks.
#[allow(clippy::too_many_arguments)]
pub(crate) fn run(
    dopts: &DeployOpts,
    m: Machine,
    loader: &Path,
    kernel: &Path,
    archive: &Path,
    config_text: &str,
    gefs_img: Option<&Path>,
) -> Result<(), String> {
    let env_key = format!("PLANR_{}_HOST", m.name.to_ascii_uppercase());
    let host = dopts
        .host
        .clone()
        .or_else(|| std::env::var(&env_key).ok())
        .unwrap_or_else(|| m.default_host.to_string());

    println!(
        "deploy: preflight {} ({}) at {host}, expecting NVMe serial {}",
        m.name, m.arch, m.nvme_serial
    );
    let lsblk = ssh_out(&host, "lsblk -nrpo NAME,TYPE,SERIAL,PARTLABEL")?;
    let (esp_part, gefs_part) = verify_lsblk_layout(&lsblk, m.nvme_serial)?;
    println!(
        "deploy: verified serial {} -> ESP {esp_part}, gefs {}",
        m.nvme_serial,
        gefs_part.as_deref().unwrap_or("(absent)")
    );
    if dopts.flash_gefs && gefs_part.is_none() {
        return Err(format!(
            "--gefs requested, but PARTLABEL=planr-gefs is missing on serial {}",
            m.nvme_serial
        ));
    }
    let efi_out = ssh_out(&host, "efibootmgr")?;
    let bootnum = parse_bootnum(&efi_out, m.boot_label);
    println!(
        "deploy: UEFI entry {:?} -> {}",
        m.boot_label,
        bootnum.as_deref().unwrap_or("(not yet created)")
    );

    if dopts.dry_run {
        println!("deploy: --dry-run complete; nothing written");
        return Ok(());
    }

    // Stage files in /tmp/planr-deploy on the target, then install onto planr-esp.
    let _ = ssh_out(&host, "rm -rf /tmp/planr-deploy && mkdir -p /tmp/planr-deploy")?;
    let local_cfg = std::env::temp_dir().join(format!("planr-deploy-{}.ini", m.name));
    std::fs::write(&local_cfg, config_text).map_err(|e| format!("write temp ini: {e}"))?;
    let ini_name = if dopts.one_shot { "nextboot.ini" } else { "plan9.ini" };

    scp_to(loader, &host, &format!("/tmp/planr-deploy/{}", m.arch.boot_file()))?;
    scp_to(kernel, &host, "/tmp/planr-deploy/kernel")?;
    scp_to(archive, &host, "/tmp/planr-deploy/boot.arc")?;
    scp_to(&local_cfg, &host, &format!("/tmp/planr-deploy/{ini_name}"))?;
    let _ = std::fs::remove_file(&local_cfg);

    let install_cmd = format!(
        "sudo sh -c '\
         set -eu; \
         mkdir -p /mnt/planr-esp; \
         mount {esp_part} /mnt/planr-esp; \
         trap \"umount /mnt/planr-esp || true\" EXIT; \
         mkdir -p /mnt/planr-esp/EFI/BOOT /mnt/planr-esp/planr; \
         cp /tmp/planr-deploy/{boot} /mnt/planr-esp/EFI/BOOT/{boot}; \
         cp /tmp/planr-deploy/kernel /mnt/planr-esp/planr/kernel; \
         cp /tmp/planr-deploy/boot.arc /mnt/planr-esp/planr/boot.arc; \
         cp /tmp/planr-deploy/{ini_name} /mnt/planr-esp/planr/{ini_name}; \
         touch /mnt/planr-esp/planr/last.log; \
         sync'",
        boot = m.arch.boot_file()
    );
    ssh_out(&host, &install_cmd)?;
    println!("deploy: updated {esp_part} ({ini_name})");

    if dopts.flash_gefs
        && let (Some(img), Some(gpart)) = (gefs_img, gefs_part)
    {
        scp_to(img, &host, "/tmp/planr-deploy/planr-gefs.img")?;
        let dd_cmd = format!("sudo dd if=/tmp/planr-deploy/planr-gefs.img of={gpart} bs=4M conv=fsync status=progress");
        ssh_out(&host, &dd_cmd)?;
        println!("deploy: flashed gefs root to {gpart}");
    }

    if let Some(num) = bootnum {
        ssh_out(&host, &format!("sudo efibootmgr -n {num}"))?;
        println!("deploy: set one-shot BootNext = Boot{num} (BootOrder untouched)");
    } else {
        println!(
            "deploy: warning: no UEFI entry {:?} found; run scripts/provision-planr-nvme.sh to create one",
            m.boot_label
        );
    }

    if dopts.reboot {
        println!("deploy: rebooting {host} into Plan R...");
        let _ = ssh_out(&host, "sudo systemctl reboot || sudo reboot");
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn verifies_x870e_and_refuses_foreign_disks() {
        let lsblk = "\
/dev/nvme0n1 disk S64GNF0R123456\n\
/dev/nvme0n1p1 part EFI System Partition\n\
/dev/nvme1n1 disk 24413C804394\n\
/dev/nvme1n1p1 part abyssefi\n\
/dev/nvme1n1p2 part abyssroot\n\
/dev/nvme1n1p3 part planr-esp\n\
/dev/nvme1n1p4 part planr-gefs\n";
        let (esp, gefs) = verify_lsblk_layout(lsblk, "24413C804394").unwrap();
        assert_eq!(esp, "/dev/nvme1n1p3");
        assert_eq!(gefs.as_deref(), Some("/dev/nvme1n1p4"));

        // Wrong serial must fail cleanly.
        assert!(verify_lsblk_layout(lsblk, "WRONG_SERIAL").is_err());
    }

    #[test]
    fn parses_efibootmgr_bootnum() {
        let out = "\
BootCurrent: 0001\n\
BootOrder: 0001,0002,0003\n\
Boot0001* Fedora\n\
Boot0003* AbyssBSD\n\
Boot0005* Plan R\tHD(3,GPT,...)\n";
        assert_eq!(parse_bootnum(out, "Plan R").as_deref(), Some("0005"));
        assert_eq!(parse_bootnum(out, "Missing"), None);
    }
}

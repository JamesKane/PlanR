//! Safe physical-board deployment (`cargo xtask deploy --machine x870e|opi6p`).
//!
//! Never trusts `/dev/nvme*` numbering: every target disk is verified by
//! hardware serial number (`24413C804394` on X870E, `S7LANU0Y715456L` on Orange
//! Pi 6 Plus) and GPT partition label (`planr-esp` / `planr-gefs`) before any
//! write. Never modifies `BootOrder` (`efibootmgr -n` one-shot `BootNext` only).

use std::fmt::Write as _;
use std::path::Path;
use std::process::Command;

use crate::arch::Arch;

/// The boot entry for Plan R on the board's own `NVMe`. It is not "Plan R", the
/// label `scripts/boot-once.sh` gives the USB stick's entry, so the two are
/// never mistaken for each other.
pub(crate) const BOOT_LABEL: &str = "Plan R NVMe";

/// What the target board is running.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum TargetOs {
    Linux,
    FreeBsd,
}

impl TargetOs {
    fn parse(uname_s: &str) -> Result<Self, String> {
        match uname_s.trim() {
            "Linux" => Ok(Self::Linux),
            "FreeBSD" => Ok(Self::FreeBsd),
            other => Err(format!("unsupported target OS {other:?} (expected Linux or FreeBSD)")),
        }
    }
}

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
        boot_label: BOOT_LABEL,
    },
    Machine {
        name: "opi6p",
        arch: Arch::Arm64,
        // DHCP: it moves (seen at .19, .27, .20); `--host` or `PLANR_OPI6P_HOST` overrides.
        default_host: "192.168.0.20",
        // Samsung 990 PRO 1 TB second NVMe (shared with AbyssBSD and others; the Crucial P3 is untouchable).
        nvme_serial: "S7LANU0Y715456L",
        boot_label: BOOT_LABEL,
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

/// The disk whose `ident` in `geom disk list` output is `serial`. Exactly one
/// must match; the device name is never trusted.
pub(crate) fn freebsd_disk_by_serial(geom_out: &str, serial: &str) -> Result<String, String> {
    let mut name = String::new();
    let mut found: Vec<String> = Vec::new();
    for line in geom_out.lines() {
        let cols: Vec<&str> = line.split_whitespace().collect();
        if cols.len() >= 3 && cols[0] == "Geom" && cols[1] == "name:" {
            name = cols[2].to_string();
        } else if cols.len() >= 2 && cols[0] == "ident:" && cols[1] == serial && !found.contains(&name) {
            found.push(name.clone());
        }
    }
    match found.as_slice() {
        [one] if !one.is_empty() && one.chars().all(|c| c.is_ascii_alphanumeric()) => Ok(one.clone()),
        [one] => Err(format!("unexpected disk name {one:?}")),
        [] => Err(format!(
            "designated NVMe with serial {serial} not found; refusing to touch any disk"
        )),
        many => Err(format!("several disks carry serial {serial}: {many:?}")),
    }
}

/// `(provider, label)` of every partition of `disk` in `gpart show -lp` output.
pub(crate) fn freebsd_partitions(gpart_out: &str, disk: &str) -> Vec<(String, String)> {
    gpart_out
        .lines()
        .filter_map(|line| {
            let cols: Vec<&str> = line.split_whitespace().collect();
            // start size provider label (size); free space has "-" for the provider.
            if cols.len() >= 5 && cols[2].starts_with(disk) && cols[2] != disk {
                Some((cols[2].to_string(), cols[3].to_string()))
            } else {
                None
            }
        })
        .collect()
}

/// `(esp, gefs)` provider names on the disk with `serial`, from `geom disk list`
/// output and `gpart show -lp <disk>` output for that disk.
pub(crate) fn verify_freebsd_layout(
    geom_out: &str,
    serial: &str,
    gpart_for: impl Fn(&str) -> Result<String, String>,
) -> Result<(String, String, Option<String>), String> {
    let disk = freebsd_disk_by_serial(geom_out, serial)?;
    let parts = freebsd_partitions(&gpart_for(&disk)?, &disk);
    let find = |label: &str| {
        parts
            .iter()
            .find(|(_, l)| l.eq_ignore_ascii_case(label))
            .map(|(p, _)| p.clone())
    };
    let esp = find("planr-esp").ok_or_else(|| {
        format!(
            "partition planr-esp not found on {disk} (serial {serial}); run scripts/provision-planr-nvme-freebsd.sh first"
        )
    })?;
    Ok((disk, esp, find("planr-gefs")))
}

/// The root script for a FreeBSD board, staged next to the files it installs.
/// The board has no sudo or doas, so the user runs it with `su`. It checks the
/// disk's serial and the partitions' labels again, installs onto the ESP, can
/// flash the gefs partition, and makes the "Plan R `NVMe`" entry and `BootNext`.
/// FreeBSD's `efibootmgr -c` puts a new entry first in `BootOrder`, so the
/// script puts the old order back and fails loudly if it can't.
pub(crate) fn freebsd_install_script(
    m: &Machine,
    esp: &str,
    gefs: Option<&str>,
    ini_name: &str,
    set_bootnext: bool,
    reboot: bool,
) -> String {
    let boot = m.arch.boot_file();
    let serial = m.nvme_serial;
    let label = m.boot_label;
    let gefs_part = gefs.unwrap_or("");
    let mut sh = format!(
        r#"#!/bin/sh
# Generated by `cargo xtask deploy` for {name}. Run on the board as root:
#   su -m root -c 'sh /tmp/planr-deploy/install.sh'
set -eu
die() {{ echo "install: $*" >&2; exit 1; }}
[ "$(id -u)" -eq 0 ] || die "run as root"
STAGE=/tmp/planr-deploy
SERIAL={serial}
ESP={esp}
GEFS={gefs_part}
LABEL='{label}'

# The partitions must be on the disk with the serial and carry their labels.
disk_of() {{ echo "$1" | sed 's/p[0-9][0-9]*$//'; }}
check() {{ # provider label
	d=$(disk_of "$1")
	geom disk list "$d" | awk '$1 == "ident:" {{ print $2 }}' | grep -qx "$SERIAL" ||
		die "$d is not the disk with serial $SERIAL"
	gpart show -lp "$d" | awk -v p="$1" '$3 == p {{ print $4 }}' | grep -qx "$2" ||
		die "$1 is not labelled $2"
}}
check "$ESP" planr-esp
[ -z "$GEFS" ] || check "$GEFS" planr-gefs

# -v: entries outside BootOrder (the ones we make) are listed only with it.
bootnum() {{
	efibootmgr -v | awk -v l="* $LABEL" '{{ s = $0; sub(/^[+ ]*/, "", s) }}
		s ~ /^Boot[0-9A-Fa-f][0-9A-Fa-f][0-9A-Fa-f][0-9A-Fa-f]/ && index(s, l) {{ print substr(s, 5, 4); exit }}'
}}
bootorder() {{ efibootmgr | sed -n 's/^BootOrder *: *//p' | tr -d ' '; }}

mkdir -p /mnt/planr-esp
mount -t msdosfs "/dev/$ESP" /mnt/planr-esp
trap 'umount /mnt/planr-esp || true' EXIT
mkdir -p /mnt/planr-esp/EFI/BOOT /mnt/planr-esp/planr
cp "$STAGE/{boot}" /mnt/planr-esp/EFI/BOOT/{boot}
cp "$STAGE/kernel" /mnt/planr-esp/planr/kernel
cp "$STAGE/boot.arc" /mnt/planr-esp/planr/boot.arc
cp "$STAGE/{ini_name}" /mnt/planr-esp/planr/{ini_name}
touch /mnt/planr-esp/planr/last.log
sync
echo "install: updated $ESP ({ini_name})"
"#,
        name = m.name,
    );
    if gefs.is_some() {
        sh.push_str(
            r#"
img="$STAGE/planr-gefs.img"
[ -f "$img" ] || die "no $img staged"
imgsz=$(stat -f %z "$img")
partsz=$(diskinfo "/dev/$GEFS" | awk '{ print $3 }')
[ "$imgsz" -le "$partsz" ] || die "$img ($imgsz bytes) is bigger than $GEFS ($partsz bytes)"
dd if="$img" of="/dev/$GEFS" bs=1m
sync
echo "install: flashed gefs root to $GEFS"
"#,
        );
    }
    if set_bootnext {
        let _ = write!(
            sh,
            r#"
num=$(bootnum)
if [ -z "$num" ]; then
	old=$(bootorder)
	# -c puts the new entry first in BootOrder and inactive; -a activates it.
	efibootmgr -a -c -l /mnt/planr-esp/EFI/BOOT/{boot} -L "$LABEL" >/dev/null
	num=$(bootnum)
	[ -n "$num" ] || die "efibootmgr did not create \"$LABEL\""
	if [ -n "$old" ]; then
		efibootmgr -o "$old" >/dev/null
	fi
	now=$(bootorder)
	if [ "$now" != "$old" ]; then
		echo "install: BootOrder is now $now, was $old: restore it with efibootmgr -o $old" >&2
		exit 1
	fi
	echo "install: created Boot$num \"$LABEL\"; BootOrder is as it was ($now)"
fi
efibootmgr -n -b "$num" >/dev/null
echo "install: BootNext = Boot$num (BootOrder untouched: $(bootorder))"
"#
        );
    }
    if reboot {
        sh.push_str("\necho \"install: rebooting into Plan R\"\nshutdown -r now\n");
    }
    sh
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
    let os = TargetOs::parse(&ssh_out(&host, "uname -s")?)?;
    if os == TargetOs::FreeBsd {
        return run_freebsd(dopts, &m, &host, [loader, kernel, archive], config_text, gefs_img);
    }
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

/// A FreeBSD board: preflight and staging as the ordinary user, then the root
/// script (the board has no sudo or doas) is left for the user to run.
fn run_freebsd(
    dopts: &DeployOpts,
    m: &Machine,
    host: &str,
    [loader, kernel, archive]: [&Path; 3],
    config_text: &str,
    gefs_img: Option<&Path>,
) -> Result<(), String> {
    println!("deploy: {host} runs FreeBSD");
    let geom = ssh_out(host, "geom disk list")?;
    let (disk, esp, gefs) =
        verify_freebsd_layout(&geom, m.nvme_serial, |d| ssh_out(host, &format!("gpart show -lp {d}")))?;
    println!(
        "deploy: verified serial {} -> {disk}: ESP {esp}, gefs {}",
        m.nvme_serial,
        gefs.as_deref().unwrap_or("(absent)")
    );
    if dopts.flash_gefs && gefs.is_none() {
        return Err(format!(
            "--gefs requested, but planr-gefs is missing on serial {}",
            m.nvme_serial
        ));
    }
    let ini_name = if dopts.one_shot { "nextboot.ini" } else { "plan9.ini" };
    let flash = dopts.flash_gefs.then_some(()).and(gefs.as_deref());
    let script = freebsd_install_script(m, &esp, flash, ini_name, true, dopts.reboot);

    if dopts.dry_run {
        println!(
            "deploy: --dry-run complete; nothing written. It would stage the loader, kernel, boot.arc, {ini_name}{} \
             and install.sh in /tmp/planr-deploy on the board.",
            if flash.is_some() { ", planr-gefs.img" } else { "" }
        );
        return Ok(());
    }

    let _ = ssh_out(host, "rm -rf /tmp/planr-deploy && mkdir -p /tmp/planr-deploy")?;
    let tmp = std::env::temp_dir();
    let local_cfg = tmp.join(format!("planr-deploy-{}.ini", m.name));
    let local_sh = tmp.join(format!("planr-deploy-{}.sh", m.name));
    std::fs::write(&local_cfg, config_text).map_err(|e| format!("write temp ini: {e}"))?;
    std::fs::write(&local_sh, script).map_err(|e| format!("write temp script: {e}"))?;
    scp_to(loader, host, &format!("/tmp/planr-deploy/{}", m.arch.boot_file()))?;
    scp_to(kernel, host, "/tmp/planr-deploy/kernel")?;
    scp_to(archive, host, "/tmp/planr-deploy/boot.arc")?;
    scp_to(&local_cfg, host, &format!("/tmp/planr-deploy/{ini_name}"))?;
    scp_to(&local_sh, host, "/tmp/planr-deploy/install.sh")?;
    if let (Some(img), Some(_)) = (gefs_img, flash) {
        scp_to(img, host, "/tmp/planr-deploy/planr-gefs.img")?;
    }
    let _ = std::fs::remove_file(&local_cfg);
    let _ = std::fs::remove_file(&local_sh);
    println!("deploy: staged in /tmp/planr-deploy on {host}. Nothing is written to a disk yet.");
    println!("deploy: as root on the board, run:");
    println!("    su -m root -c 'sh /tmp/planr-deploy/install.sh'");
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

    const GEOM: &str = "\
Geom name: nda0\n\
Providers:\n\
1. Name: nda0\n\
   Mediasize: 500107862016 (466G)\n\
   descr: CT500P3SSD8\n\
   ident: 241247C0D85A\n\
\n\
Geom name: nda1\n\
Providers:\n\
1. Name: nda1\n\
   Mediasize: 1000204886016 (932G)\n\
   descr: Samsung SSD 990 PRO 1TB\n\
   ident: S7LANU0Y715456L\n";

    const GPART: &str = "\
=>        40  1953525088    nda1  GPT  (932G)\n\
          40        2008          - free -  (1004K)\n\
        2048     1048576  nda1p1  abyssefi  (512M)\n\
     1050624   534773760  nda1p2  abyssroot  (255G)\n\
   844615680     1048576  nda1p10  planr-esp  (512M)\n\
   845664256    33554432  nda1p11  planr-gefs  (16G)\n\
   879218688   100000000          - free -  (47G)\n";

    #[test]
    fn freebsd_finds_the_disk_by_serial_only() {
        assert_eq!(freebsd_disk_by_serial(GEOM, "S7LANU0Y715456L").unwrap(), "nda1");
        assert_eq!(freebsd_disk_by_serial(GEOM, "241247C0D85A").unwrap(), "nda0");
        assert!(freebsd_disk_by_serial(GEOM, "WRONG").is_err());
        let twice = format!("{GEOM}{GEOM}");
        // The same disk listed twice is still one disk; two disks with one serial are refused.
        assert_eq!(freebsd_disk_by_serial(&twice, "S7LANU0Y715456L").unwrap(), "nda1");
        let clash = GEOM.replace("241247C0D85A", "S7LANU0Y715456L");
        assert!(freebsd_disk_by_serial(&clash, "S7LANU0Y715456L").is_err());
    }

    #[test]
    fn freebsd_layout_finds_planr_partitions_on_that_disk_only() {
        let (disk, esp, gefs) = verify_freebsd_layout(GEOM, "S7LANU0Y715456L", |d| {
            assert_eq!(d, "nda1");
            Ok(GPART.to_string())
        })
        .unwrap();
        assert_eq!((disk.as_str(), esp.as_str()), ("nda1", "nda1p10"));
        assert_eq!(gefs.as_deref(), Some("nda1p11"));

        // A planr-esp on another disk's table is not found.
        let other = GPART.replace("planr-esp", "somethingelse");
        let err = verify_freebsd_layout(GEOM, "S7LANU0Y715456L", |_| Ok(other.clone())).unwrap_err();
        assert!(err.contains("planr-esp not found"), "{err}");
        assert!(verify_freebsd_layout(GEOM, "NOPE", |_| Ok(GPART.to_string())).is_err());
    }

    #[test]
    fn freebsd_partitions_skip_free_space_and_headers() {
        let parts = freebsd_partitions(GPART, "nda1");
        assert_eq!(parts.len(), 4);
        assert_eq!(parts[0], ("nda1p1".to_string(), "abyssefi".to_string()));
    }

    #[test]
    fn freebsd_install_script_is_valid_sh_and_restores_bootorder() {
        let m = lookup_machine("opi6p").unwrap();
        for (gefs, boot, reboot) in [(None, true, false), (Some("nda1p11"), true, true), (None, false, false)] {
            let sh = freebsd_install_script(&m, "nda1p10", gefs, "plan9.ini", boot, reboot);
            let path = std::env::temp_dir().join(format!("planr-install-test-{}-{}.sh", std::process::id(), sh.len()));
            std::fs::write(&path, &sh).unwrap();
            let st = Command::new("sh").arg("-n").arg(&path).status().unwrap();
            let _ = std::fs::remove_file(&path);
            assert!(st.success(), "sh -n failed on:\n{sh}");
            assert!(sh.contains("SERIAL=S7LANU0Y715456L"));
            assert!(
                sh.contains("efibootmgr -v | awk"),
                "bootnum must list unreferenced entries"
            );
            assert!(sh.contains("check \"$ESP\" planr-esp"));
            assert_eq!(sh.contains("efibootmgr -o \"$old\""), boot);
            assert_eq!(sh.contains("bs=1m"), gefs.is_some());
            assert_eq!(sh.contains("shutdown -r now"), reboot);
            // BootOrder is never set to anything but what it was.
            assert!(!sh.contains("efibootmgr -o 0"));
        }
        assert_eq!(m.boot_label, "Plan R NVMe");
    }

    #[test]
    fn nvme_entry_is_not_the_sticks_entry() {
        let out = "\
Boot0000* Plan R\tHD(1,GPT,stick)\n\
Boot0009* Plan R NVMe\tHD(10,GPT,nvme)\n";
        assert_eq!(parse_bootnum(out, BOOT_LABEL).as_deref(), Some("0009"));
        assert_eq!(parse_bootnum("Boot0000* Plan R\tHD(1,GPT,stick)\n", BOOT_LABEL), None);
    }

    #[test]
    fn target_os_parses_uname() {
        assert_eq!(TargetOs::parse("FreeBSD\n").unwrap(), TargetOs::FreeBsd);
        assert_eq!(TargetOs::parse("Linux").unwrap(), TargetOs::Linux);
        assert!(TargetOs::parse("Darwin").is_err());
    }
}

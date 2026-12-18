#!/usr/bin/env bash
# Safely appends Plan R GPT partitions (`planr-esp` 512 MiB FAT32 + `planr-gefs`
# 16 GiB Plan 9 GPT) into the unallocated tail of a designated reference board's
# second NVMe, NEVER touching existing partitions (`abyssefi`, `abyssroot`) or
# foreign disks (Fedora NVMe, Ubuntu/FreeBSD Crucial P3, SATA RAID disks).
#
# Usage:
#   scripts/provision-planr-nvme.sh --machine x870e|opi6p [--apply] [--bootnext]
#
# Defaults to --dry-run unless --apply is explicitly passed.

set -euo pipefail

MACHINE=""
APPLY=0
SET_BOOTNEXT=0

while [[ $# -gt 0 ]]; do
    case "$1" in
        --machine) MACHINE="${2:-}"; shift 2 ;;
        --apply) APPLY=1; shift ;;
        --dry-run) APPLY=0; shift ;;
        --bootnext) SET_BOOTNEXT=1; shift ;;
        *) echo "usage: $0 --machine x870e|opi6p [--apply] [--bootnext]" >&2; exit 2 ;;
    esac
done

case "$MACHINE" in
    x870e)
        TARGET_SERIAL="24413C804394"
        EFI_LOADER='\EFI\BOOT\BOOTX64.EFI'
        ;;
    opi6p)
        TARGET_SERIAL="S7LANU0Y715456L"
        EFI_LOADER='\EFI\BOOT\BOOTAA64.EFI'
        ;;
    *)
        echo "error: --machine must be x870e or opi6p" >&2
        exit 2
        ;;
esac

# Plan 9 / 9front GPT partition type GUID.
PLAN9_GUID="C91818F9-8025-47AF-89D2-F030D7000C2C"

# Locate disk STRICTLY by hardware serial number (never by /dev/nvme* guess).
DISK=""
while read -r name type serial; do
    if [[ "$type" == "disk" && "$serial" == "$TARGET_SERIAL" ]]; then
        DISK="$name"
        break
    fi
done < <(lsblk -nrpo NAME,TYPE,SERIAL)

if [[ -z "$DISK" ]]; then
    echo "error: NVMe with serial $TARGET_SERIAL not found on this host; aborting" >&2
    exit 1
fi

echo "Verified target disk: $DISK (serial $TARGET_SERIAL, machine $MACHINE)"

# Refuse if any partition on DISK is mounted as /, /boot, or /boot/efi.
if lsblk -nrpo MOUNTPOINT "$DISK" | grep -Eq '^(/|/boot|/boot/efi)$'; then
    echo "error: $DISK holds a live OS mountpoint (/, /boot, or /boot/efi); aborting" >&2
    exit 1
fi

run() {
    if [[ "$APPLY" -eq 1 ]]; then
        echo "+ $*"
        "$@"
    else
        echo "[dry-run] $*"
    fi
}

ESP_PART="$(lsblk -nrpo NAME,PARTLABEL "$DISK" | awk '$2=="planr-esp"{print $1; exit}')"
GEFS_PART="$(lsblk -nrpo NAME,PARTLABEL "$DISK" | awk '$2=="planr-gefs"{print $1; exit}')"

if [[ -z "$ESP_PART" ]]; then
    echo "Creating 512 MiB FAT32 partition planr-esp in unallocated tail of $DISK..."
    run sgdisk -n 0:0:+512M -t 0:EF00 -c 0:planr-esp "$DISK"
else
    echo "Existing planr-esp found: $ESP_PART (preserving)"
fi

if [[ -z "$GEFS_PART" ]]; then
    echo "Creating 16 GiB Plan 9 partition planr-gefs in unallocated tail of $DISK..."
    run sgdisk -n 0:0:+16G -t "0:$PLAN9_GUID" -c 0:planr-gefs "$DISK"
else
    echo "Existing planr-gefs found: $GEFS_PART (preserving)"
fi

if [[ "$APPLY" -eq 1 ]]; then
    partprobe "$DISK" || true
    udevadm settle || true
    ESP_PART="$(lsblk -nrpo NAME,PARTLABEL "$DISK" | awk '$2=="planr-esp"{print $1; exit}')"
    GEFS_PART="$(lsblk -nrpo NAME,PARTLABEL "$DISK" | awk '$2=="planr-gefs"{print $1; exit}')"
fi

if [[ -n "$ESP_PART" ]]; then
    if ! blkid -o value -s TYPE "$ESP_PART" 2>/dev/null | grep -qi '^vfat$'; then
        run mkfs.vfat -F 32 -n "PLANR ESP" "$ESP_PART"
    else
        echo "planr-esp ($ESP_PART) already formatted as FAT32"
    fi
fi

# Register UEFI entry with --create-only (NEVER modifies BootOrder!).
if ! efibootmgr | grep -q 'Plan R NVMe'; then
    PART_NUM=""
    if [[ -n "$ESP_PART" ]]; then
        PART_NUM="$(echo "$ESP_PART" | sed -E 's/.*p([0-9]+)$/\1/')"
    fi
    run efibootmgr --create-only --disk "$DISK" --part "${PART_NUM:-3}" --label "Plan R NVMe" --loader "$EFI_LOADER"
else
    echo "UEFI boot entry 'Plan R NVMe' already exists"
fi

if [[ "$SET_BOOTNEXT" -eq 1 ]]; then
    BOOTNUM="$(efibootmgr | awk '/Plan R NVMe/{sub(/^Boot/,"",$1); sub(/\*$/,"",$1); print $1; exit}')"
    if [[ -n "$BOOTNUM" ]]; then
        run efibootmgr -n "$BOOTNUM"
    fi
fi

if [[ "$APPLY" -eq 0 ]]; then
    echo "Dry run complete. Re-run with --apply as root to execute."
else
    echo "Provisioning complete on $DISK (serial $TARGET_SERIAL)."
fi

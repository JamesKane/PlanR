#!/bin/sh
# FreeBSD counterpart of provision-planr-nvme.sh: appends the Plan R GPT
# partitions (`planr-esp` 512 MiB FAT32 + `planr-gefs` 16 GiB Plan 9 GPT) in
# the largest unallocated region of a designated reference board's NVMe,
# NEVER touching an existing partition or any other disk.
#
#   scripts/provision-planr-nvme-freebsd.sh --machine opi6p [--apply]
#
# Dry run unless --apply, which needs root (`su`, as the board has no sudo).
# The disk is found by hardware serial (`ident` in `geom disk list`), never
# by device name, and new partitions are addressed by the names gpart prints,
# never by label (other disks may carry the same label).
#
# It does not make the boot entry: FreeBSD's efibootmgr needs the loader
# file on a mounted ESP and puts a new entry first in BootOrder, so
# `cargo xtask deploy` does that (and restores BootOrder) when it installs.
set -eu

MACHINE=
APPLY=0
while [ $# -gt 0 ]; do
	case $1 in
	--machine) MACHINE=${2:-}; shift 2 ;;
	--apply) APPLY=1; shift ;;
	--dry-run) APPLY=0; shift ;;
	*) echo "usage: $0 --machine x870e|opi6p [--apply]" >&2; exit 2 ;;
	esac
done

case $MACHINE in
x870e) SERIAL=24413C804394 ;;
opi6p) SERIAL=S7LANU0Y715456L ;;
*) echo "error: --machine must be x870e or opi6p" >&2; exit 2 ;;
esac

die() { echo "error: $*" >&2; exit 1; }

[ "$(uname -s)" = FreeBSD ] || die "this is for FreeBSD; use scripts/provision-planr-nvme.sh on Linux"
if [ "$APPLY" -eq 1 ] && [ "$(id -u)" -ne 0 ]; then
	die "--apply needs root"
fi

# Plan 9 / 9front GPT partition type GUID.
PLAN9_GUID='!C91818F9-8025-47AF-89D2-F030D7000C2C'

# The disk, by serial: exactly one `geom disk list` provider must carry it.
DISKS=$(geom disk list | awk -v want="$SERIAL" '
	/^Geom name:/ { name = $3 }
	$1 == "ident:" && $2 == want { print name }')
[ -n "$DISKS" ] || die "no disk with serial $SERIAL; refusing to touch any disk"
[ "$(echo "$DISKS" | wc -l)" -eq 1 ] || die "several disks carry serial $SERIAL: $DISKS"
DISK=$DISKS
echo "Verified target disk: $DISK (serial $SERIAL, machine $MACHINE)"

gpart show -l "$DISK" >/dev/null 2>&1 || die "$DISK has no GPT"

# Provider name of the partition labelled $1 on $DISK, if any.
part_by_label() {
	gpart show -lp "$DISK" | awk -v l="$1" '$4 == l { print $3; exit }'
}

run() {
	if [ "$APPLY" -eq 1 ]; then
		echo "+ $*"
		"$@"
	else
		echo "[dry-run] $*"
	fi
}

ESP=$(part_by_label planr-esp)
GEFS=$(part_by_label planr-gefs)

# The largest free region (start and size in sectors), aligned up to 1 MiB.
# Both partitions go into it explicitly, so neither lands in some earlier gap.
NEED=$(( (512 + 16 * 1024) * 2048 + 4096 ))
FREE=$(gpart show "$DISK" | awk '$3 == "-" && $4 == "free" && $2 + 0 > best { best = $2 + 0; start = $1 } END { if (best) print start, best }')
if [ -z "$ESP" ] || [ -z "$GEFS" ]; then
	[ -n "$FREE" ] || die "$DISK has no unallocated space"
	set -- $FREE
	FSTART=$1 FSIZE=$2
	echo "Largest free region on $DISK: start $FSTART, $FSIZE sectors ($(( FSIZE / 2048 )) MiB)"
	[ "$FSIZE" -ge "$NEED" ] || die "need $(( NEED / 2048 )) MiB free in one region; the largest is $(( FSIZE / 2048 )) MiB"
	NEXT=$(( (FSTART + 2047) / 2048 * 2048 ))
fi

new_part() { # label type size
	if [ "$APPLY" -eq 1 ]; then
		out=$(gpart add -b "$NEXT" -a 1m -s "$3" -t "$2" -l "$1" "$DISK")
		echo "+ gpart add -b $NEXT -a 1m -s $3 -t $2 -l $1 $DISK  ->  $out"
		NEWPART=${out%% *}
		# Where the next one starts: after the one just made.
		NEXT=$(gpart show -p "$DISK" | awk -v p="$NEWPART" '$3 == p { print $1 + $2; exit }')
		NEXT=$(( (NEXT + 2047) / 2048 * 2048 ))
	else
		echo "[dry-run] gpart add -b $NEXT -a 1m -s $3 -t $2 -l $1 $DISK"
		NEWPART="<$1>"
		NEXT=$(( NEXT + $(echo "$3" | awk '/g$/ { print $1 * 2097152 } /m$/ { print $1 * 2048 }') ))
	fi
}

if [ -z "$ESP" ]; then
	echo "Creating 512 MiB EFI partition planr-esp on $DISK..."
	new_part planr-esp efi 512m
	ESP=$NEWPART
else
	echo "Existing planr-esp found: $ESP (preserving)"
fi
if [ -z "$GEFS" ]; then
	echo "Creating 16 GiB Plan 9 partition planr-gefs on $DISK..."
	new_part planr-gefs "$PLAN9_GUID" 16g
	GEFS=$NEWPART
else
	echo "Existing planr-gefs found: $GEFS (preserving)"
fi

# Format the ESP only if it holds no file system yet.
if [ "$APPLY" -eq 1 ]; then
	if [ "$(fstyp "/dev/$ESP" 2>/dev/null || true)" = msdosfs ]; then
		echo "planr-esp ($ESP) already formatted as FAT32"
	else
		run newfs_msdos -F 32 -c 8 -L PLANRESP "/dev/$ESP"
	fi
else
	echo "[dry-run] newfs_msdos -F 32 -c 8 -L PLANRESP /dev/$ESP   (if it holds no file system)"
fi

if [ "$APPLY" -eq 0 ]; then
	echo "Dry run complete. Re-run with --apply as root to execute."
else
	echo "Provisioning complete on $DISK (serial $SERIAL): ESP $ESP, gefs $GEFS."
	echo "Next: cargo xtask deploy --machine $MACHINE --host <address> --config scripts/hw-desktop.ini"
fi

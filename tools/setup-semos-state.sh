#!/usr/bin/env bash
# One-time setup for a bounded GPT SEMOS_STATE persistence partition.
#
# SemOS prefers a GPT partition named exactly SEMOS_STATE on sata0, nvme0,
# usb0, or virtio0. All journal, slot-record, A/B slot, drop-zone, and panic
# anchor LBAs are relative to that partition. The complete layout requires
# 512 MiB; this tool does not initialize any of that metadata.
#
# Safety:
# - refuses non-GPT disks (no MBR conversion);
# - refuses disks with mounted partitions;
# - refuses occupied GPT slots;
# - by default uses the last free contiguous range, at least 512 MiB;
# - creates one Linux data partition named SEMOS_STATE and does not format it.
#
# Usage:
#   bash tools/setup-semos-state.sh /dev/nvme0n1
#
# Add --dry-run to inspect the proposed partition before writing.
set -euo pipefail

if [[ ! -b "${1:-}" ]]; then
  echo "usage: bash $0 <whole-disk-device> [--dry-run]" >&2
  exit 2
fi

DISK="$1"
DRY_RUN="${2:-}"
if [[ -n "${3:-}" || ( -n "$DRY_RUN" && "$DRY_RUN" != "--dry-run" ) ]]; then
  echo "usage: bash $0 <whole-disk-device> [--dry-run]" >&2
  exit 2
fi

require() {
  command -v "$1" >/dev/null 2>&1 || {
    echo "missing required command: $1" >&2
    exit 1
  }
}
require partx
require sgdisk

if [[ "$DISK" == *[0-9] ]]; then
  echo "refusing partition device $DISK; pass the whole disk" >&2
  exit 1
fi

if lsblk -nr "$DISK" >/dev/null 2>&1 && findmnt -rn -S "$DISK*" | grep -q .; then
  echo "refusing disk with a mounted partition: $DISK" >&2
  exit 1
fi

TYPE="$(partx -s -o TYPE --noheadings "$DISK" 2>/dev/null | head -n1 || true)"
if [[ -z "$TYPE" || "${TYPE%%,*}" != "gpt" ]]; then
  echo "$DISK is not GPT; refusing to convert the partition table" >&2
  exit 1
fi

NEXT=$(( $(sgdisk -s "$DISK" 2>/dev/null | awk '{print $1}') + 1 ))
if [[ "$NEXT" -gt 128 ]]; then
  echo "GPT has no free partition slot (next: $NEXT)" >&2
  exit 1
fi

LAST_SECTOR="$(blockdev --getsize64 "$DISK" 2>/dev/null | awk '{print int($1/512)-1}')"
readarray -t last_parts < <(partx -s -o START,END --noheadings "$DISK" 2>/dev/null | awk '$1+0 > 0 {print}')
LAST_USED=34
for range in "${last_parts[@]}"; do
  START="$(cut -d' ' -f1 <<<"$range")"
  END="$(cut -d' ' -f2 <<<"$range")"
  if (( END > LAST_USED )); then
    LAST_USED=$END
  fi
done
if (( LAST_SECTOR - LAST_USED < 1048576 )); then
  echo "insufficient free space: ${LAST_SECTOR} - ${LAST_USED} < 1048576 sectors (512 MiB)" >&2
  exit 1
fi

START=$(( LAST_USED + 1 ))
END=$(( LAST_SECTOR - 33 ))
if grep -q "^$START$" <(printf '%s\n' "$START"); then
  true
fi
END=$(( START + 1048576 - 1 ))
if (( END > LAST_SECTOR )); then
  END=$LAST_SECTOR
fi
if (( END - START + 1 < 1048576 )); then
  echo "insufficient contiguous free space: $(( END - START + 1 )) sectors, need 1048576" >&2
  exit 1
fi

echo "Proposed GPT partition $NEXT on $DISK:"
echo "  name:    SEMOS_STATE"
echo "  range:   sectors $START-$END (512 MiB)"
echo "  action:  create partition only; no filesystem, no data initialization"
[[ "$DRY_RUN" == "--dry-run" ]] && { echo "dry run: no changes"; exit 0; }

sgdisk -n "$NEXT:$START:+512M" -c "$NEXT:SEMOS_STATE" "$DISK"
partx -u "$DISK"
echo "Created SEMOS_STATE. SemOS will initialize its metadata on next boot."

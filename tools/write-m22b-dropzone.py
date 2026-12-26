#!/usr/bin/env python3
"""Write a kernel ELF into the SemOS media drop zone without touching other LBAs."""

import argparse
import os
import stat
import struct

SECTOR = 512
DROP_ZONE_LBA = 786432
REGISTRY_LBA = 16
SLOT_CAPACITY = 262144 * SECTOR
DROP_ZONE_CAPACITY = (1048446 - DROP_ZONE_LBA - 1) * SECTOR


def find_state_partition(fd):
    header = os.pread(fd, SECTOR, SECTOR)
    if len(header) != SECTOR or header[:8] != b"EFI PART":
        return None
    entries_lba = struct.unpack_from("<Q", header, 72)[0]
    count = struct.unpack_from("<I", header, 80)[0]
    entry_size = struct.unpack_from("<I", header, 84)[0]
    if count == 0 or count > 4096 or entry_size < 128 or entry_size > 4096:
        raise SystemExit("invalid GPT entry layout")
    for index in range(count):
        offset = entries_lba * SECTOR + index * entry_size
        entry = os.pread(fd, entry_size, offset)
        if len(entry) != entry_size:
            raise SystemExit("short GPT entry read")
        if not any(entry[:16]):
            continue
        name = entry[56:128].decode("utf-16-le", errors="strict").split("\0", 1)[0]
        if name == "SEMOS_STATE":
            first, last = struct.unpack_from("<QQ", entry, 32)
            if last < first:
                raise SystemExit("invalid SEMOS_STATE partition bounds")
            return first, last - first + 1
    return None


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("device", help="whole SemOS media device, e.g. /dev/sdc (never a partition)")
    parser.add_argument("candidate", help="kernel ELF to deliver")
    parser.add_argument("tag", help="candidate build tag, at most 16 bytes")
    parser.add_argument("--yes", action="store_true", help="confirm the raw-device write")
    parser.add_argument("--dry-run", action="store_true", help="validate only; do not write")
    parser.add_argument(
        "--fat-allowed",
        action="store_true",
        help="bypass the SEMREG01 guard for a disposable FAT staging stick",
    )
    args = parser.parse_args()

    payload = open(args.candidate, "rb").read()
    if not payload.startswith(b"\x7fELF"):
        raise SystemExit("candidate is not an ELF")
    if not payload or len(payload) > min(SLOT_CAPACITY, DROP_ZONE_CAPACITY):
        raise SystemExit("candidate exceeds the slot/drop-zone capacity")
    tag = args.tag.encode()[:16].ljust(16, b"\0")
    mode = os.stat(args.device).st_mode
    if not stat.S_ISBLK(mode):
        raise SystemExit("target is not a whole block device")

    fd = os.open(args.device, os.O_RDONLY)
    try:
        registry = os.pread(fd, SECTOR, REGISTRY_LBA * SECTOR)
        state = find_state_partition(fd)
    finally:
        os.close(fd)

    base_lba = 0
    if state is not None:
        base_lba, state_sectors = state
        if state_sectors < 1048576:
            raise SystemExit(
                f"SEMOS_STATE is too small: {state_sectors} sectors; need 1048576"
            )
        print(
            f"validated SEMOS_STATE: first LBA {base_lba}, {state_sectors} sectors"
        )
    elif registry[:8] != b"SEMREG01" and not args.fat_allowed:
        raise SystemExit(
            "target has no SEMOS_STATE GPT partition or SEMREG01 registry — refusing wrong media"
        )
    elif args.fat_allowed:
        print(f"FAT staging target accepted with explicit override: {args.device}")
    else:
        print(f"validated legacy raw SemOS media: {args.device}")
    print(f"candidate: {args.candidate} ({len(payload)} bytes, tag {args.tag})")
    print(
        f"drop zone: relative LBA {DROP_ZONE_LBA}, absolute LBA {base_lba + DROP_ZONE_LBA}; all other regions unchanged"
    )
    if args.dry_run:
        print("dry run: no writes")
        return 0
    if not args.yes:
        raise SystemExit("raw-device write requires --yes (or use --dry-run first)")

    header = b"SRBI" + b"\0" * 4 + struct.pack("<Q", len(payload)) + tag
    fd = os.open(args.device, os.O_WRONLY)
    try:
        written = os.pwrite(fd, header, (base_lba + DROP_ZONE_LBA) * SECTOR)
        if written != len(header):
            raise OSError("short drop-zone header write")
        offset = (base_lba + DROP_ZONE_LBA + 1) * SECTOR
        done = 0
        while done < len(payload):
            n = os.pwrite(fd, payload[done:done + 1024 * 1024], offset + done)
            if n <= 0:
                raise OSError("short candidate write")
            done += n
        os.fsync(fd)
    finally:
        os.close(fd)
    print("drop-zone write complete")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())

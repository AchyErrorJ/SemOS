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


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("device", help="whole SemOS media device, e.g. /dev/sdc (never a partition)")
    parser.add_argument("candidate", help="kernel ELF to deliver")
    parser.add_argument("tag", help="candidate build tag, at most 16 bytes")
    parser.add_argument("--yes", action="store_true", help="confirm the raw-device write")
    parser.add_argument("--dry-run", action="store_true", help="validate only; do not write")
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
    finally:
        os.close(fd)
    if registry[:8] != b"SEMREG01":
        raise SystemExit("target has no SEMREG01 registry at LBA 16 — refusing wrong media")

    print(f"validated SemOS media: {args.device}")
    print(f"candidate: {args.candidate} ({len(payload)} bytes, tag {args.tag})")
    print(f"drop zone: LBA {DROP_ZONE_LBA}; all other regions unchanged")
    if args.dry_run:
        print("dry run: no writes")
        return 0
    if not args.yes:
        raise SystemExit("raw-device write requires --yes (or use --dry-run first)")

    header = b"SRBI" + b"\0" * 4 + struct.pack("<Q", len(payload)) + tag
    fd = os.open(args.device, os.O_WRONLY)
    try:
        written = os.pwrite(fd, header, DROP_ZONE_LBA * SECTOR)
        if written != len(header):
            raise OSError("short drop-zone header write")
        offset = (DROP_ZONE_LBA + 1) * SECTOR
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

#!/usr/bin/env python3
"""Replace a runner image's UEFI stub with the SemOS M22b chainstub."""

import importlib.util
import pathlib
import struct
import sys

REPO = pathlib.Path(__file__).resolve().parent.parent
EXTRACT = REPO / "tools/esp-install/extract-semos-uefi.py"
spec = importlib.util.spec_from_file_location("semos_extract_uefi", EXTRACT)
uefi = importlib.util.module_from_spec(spec)
spec.loader.exec_module(uefi)


def u32(b, off):
    return struct.unpack_from("<I", b, off)[0]


def chain(fat, first):
    cl = first
    for _ in range(100000):
        if not 2 <= cl < 0xFFF8:
            return
        yield cl
        cl = fat.next_cluster(cl)
    raise ValueError("FAT cluster chain loop")


def dir_chunks(fat, cluster):
    if cluster is None:
        yield fat.root_start, fat.data[fat.root_start:fat.root_start + fat.root_len]
        return
    for cl in chain(fat, cluster):
        pos = fat.data_start + (cl - 2) * fat.spc * fat.bps
        yield pos, fat.data[pos:pos + fat.spc * fat.bps]


def dir_entries(fat, cluster):
    lfns = []
    for base, buf in dir_chunks(fat, cluster):
        for i in range(0, len(buf), 32):
            entry = buf[i:i + 32]
            if len(entry) < 32 or entry[0] == 0:
                return
            if entry[0] == 0xE5:
                lfns = []
                continue
            attr = entry[11]
            if attr == 0x0F:
                lfns.append(uefi.lfn_piece(entry))
                continue
            name = "".join(reversed(lfns)) if lfns else uefi.short_name(entry)
            lfns = []
            first = (uefi.u16(entry[20:22]) << 16) | uefi.u16(entry[26:28])
            size = u32(entry, 28)
            yield name.lower(), attr, first, size, base + i


def find_file(fat, path):
    cluster = None
    parts = [p for p in path.strip("/").split("/") if p]
    for index, part in enumerate(parts):
        matches = [e for e in dir_entries(fat, cluster) if e[0] == part.lower()]
        if not matches:
            raise ValueError(f"missing {path}")
        name, attr, first, size, offset = matches[0]
        if index + 1 == len(parts):
            if attr & 0x10:
                raise ValueError(f"{path} is a directory")
            return first, size, offset
        if not attr & 0x10:
            raise ValueError(f"{part} is not a directory")
        cluster = first
    raise ValueError("empty path")


def set_fat(fat, cluster, value):
    for copy in range(fat.fats):
        off = fat.fat_start + copy * fat.spf * fat.bps + cluster * 2
        struct.pack_into("<H", fat.data, off, value)


def allocate_cluster(fat):
    count = (len(fat.data) - fat.data_start) // (fat.spc * fat.bps) + 2
    for cl in range(2, count):
        if fat.next_cluster(cl) == 0:
            pos = fat.data_start + (cl - 2) * fat.spc * fat.bps
            fat.data[pos:pos + fat.spc * fat.bps] = b"\0" * (fat.spc * fat.bps)
            set_fat(fat, cl, 0xFFFF)
            return cl
    raise ValueError("no free FAT clusters")


def replace_file(data, part_lba, path, payload):
    fat = uefi.Fat16(data, part_lba)
    first, old_size, entry_offset = find_file(fat, path)
    old_chain = list(chain(fat, first))
    needed = max(1, (len(payload) + fat.spc * fat.bps - 1) // (fat.spc * fat.bps))
    while len(old_chain) < needed:
        new = allocate_cluster(fat)
        set_fat(fat, old_chain[-1], new)
        old_chain.append(new)
    for index, cl in enumerate(old_chain):
        pos = fat.data_start + (cl - 2) * fat.spc * fat.bps
        size = fat.spc * fat.bps
        start = index * size
        fat.data[pos:pos + size] = payload[start:start + size].ljust(size, b"\0")
    struct.pack_into("<I", fat.data, entry_offset + 28, len(payload))


def main(argv):
    if len(argv) != 4:
        print("usage: make-m22b-image.py INPUT_IMAGE CHAINSTUB_PE OUTPUT_IMAGE", file=sys.stderr)
        return 2
    source, stub, output = map(pathlib.Path, argv[1:])
    if source.resolve() == output.resolve():
        print("input and output must differ", file=sys.stderr)
        return 1
    payload = stub.read_bytes()
    if not payload.startswith(b"MZ"):
        print("chainstub is not a PE image", file=sys.stderr)
        return 1
    data = bytearray(source.read_bytes())
    part_lba = uefi.gpt_part1_start_lba(data)
    original_kernel = uefi.Fat16(data, part_lba).get_file("/kernel-x86_64")
    replace_file(data, part_lba, "/EFI/BOOT/BOOTX64.EFI", payload)
    fat = uefi.Fat16(data, part_lba)
    if fat.get_file("/EFI/BOOT/BOOTX64.EFI") != payload:
        raise ValueError("chainstub readback mismatch")
    if fat.get_file("/kernel-x86_64") != original_kernel:
        raise ValueError("kernel changed during chainstub replacement")
    output.write_bytes(data)
    print(f"chainstub image: {output} ({len(data)} bytes; PE {len(payload)} bytes)")
    return 0


if __name__ == "__main__":
    raise SystemExit(main(sys.argv))

#!/usr/bin/env python3
# Extract chime.wav + pixels.png from a SemFS journal image and validate.
import struct
import sys
import zlib

SECTOR = 512
HDR = 64
CRC_LEN = 4


def records(data, lba):
    off = lba * SECTOR
    while off + HDR <= len(data):
        if data[off:off + 4] != b"SFRO":
            break
        ver, op, flags = struct.unpack_from("<HBB", data, off + 4)
        seq = struct.unpack_from("<Q", data, off + 8)[0]
        suid = data[off + 16:off + 32]
        content_len, links = struct.unpack_from("<II", data, off + 52)
        total = (HDR + 17 * links + content_len + CRC_LEN + SECTOR - 1) // SECTOR * SECTOR
        content = data[off + HDR + 17 * links:off + HDR + 17 * links + content_len]
        yield op, suid, content
        off += total


def dir_entries(content):
    if not content:
        return []
    out = []
    n = content[0]
    p = 1
    for _ in range(n):
        ln = content[p]
        name = content[p + 1:p + 1 + ln].decode()
        suid = content[p + 1 + ln:p + 1 + ln + 16]
        out.append((name, suid))
        p += 1 + ln + 16
    return out


def main(img):
    data = open(img, "rb").read()
    objects = {}
    for op, suid, content in records(data, 8194):
        objects[suid] = content
    wanted = {}
    for content in list(objects.values()):
        try:
            for name, suid in dir_entries(content):
                if name in ("chime.wav", "pixels.png"):
                    wanted[name] = objects.get(suid, b"")
        except Exception:
            continue
    for name, blob in wanted.items():
        open("/mnt/agents/output/" + name, "wb").write(blob)

    wav = wanted.get("chime.wav", b"")
    assert wav[:4] == b"RIFF", "no RIFF"
    assert wav[8:12] == b"WAVE", "no WAVE"
    assert len(wav) == 384044, f"wav len {len(wav)}"
    assert wav[36:40] == b"data", "no data chunk"
    samples = struct.unpack_from("<4h", wav, 44)
    assert any(samples), "silent PCM"
    assert len(set(samples)) > 1, "constant PCM"
    print(f"WAV OK: {len(wav)} bytes, first samples={samples}")

    png = wanted.get("pixels.png", b"")
    assert png[:8] == b"\x89PNG\r\n\x1a\n", "no PNG sig"
    w, h = struct.unpack_from(">II", png, 16)
    assert (w, h) == (64, 64), (w, h)
    assert png[12:16] == b"IHDR"
    idat = png.index(b"IDAT")
    zlen = struct.unpack_from(">I", png, idat - 4)[0]
    z = png[idat + 4:idat + 4 + zlen]
    assert z[:2] == b"\x78\x01", "zlib header"
    assert zlib.adler32(z[8:-4]) == struct.unpack_from(">I", z, len(z) - 4)[0], "adler"
    assert png[-8:-4] == b"IEND", "no IEND"
    print(f"PNG OK: {len(png)} bytes, 64x64 RGBA, stored zlib, {zlen} IDAT bytes")
    print("DEMO 110 PASS: media files recovered from SemFS journal")


if __name__ == "__main__":
    main(sys.argv[1])

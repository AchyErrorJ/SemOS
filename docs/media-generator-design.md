# Media generator (DEMO 110) — design

Status: implemented, QEMU-verified. 2026-12-16.

The third north-star pillar: SemOS as a media generator. The demo is also
the standard harness story: an agent writes media packages, semos-pkg
compiles and verifies them in isolation, a human approves installation,
the packages run fenced and produce real media files, and the SemFS
journal proves the bytes survived a hard power cut.

## Pipeline

1. `semos update` clones the mirror (registry v1.1, LBA 16 on virtio0).
2. `semos install chime` and `semos install pixels` resolve, compile
   on-device with semos-rustc, byte-exact selftest, serial-approved
   staging install to `/apps/<name>`, bare-name tier-0 smoke.
3. The feeder runs `chime` and `pixels`. Each guest writes one file:
   - `/apps/out/chime.wav` — RIFF/WAVE, PCM s16le stereo 48 kHz, a 440 Hz
     tone with an amplitude envelope.
   - `/apps/out/pixels.png` — PNG with IHDR/IDAT/IEND, a 64x64 RGBA
     gradient, zlib stored blocks and correct CRC32s.
4. Hard kill mid-session. Host parses the SemFS journal on the disk,
   extracts both files, and validates magic bytes, sizes, chunk CRCs,
   and the first 16 PCM samples.

Verification step 4 is the point: the journal is the product of the
pipeline, not an implementation detail. If the generator only printed
"PASS" we would have learned nothing about the output.

## Guest constraints

Same as wc.rs/greet.rs: no_std/no_main, only sys_open/sys_write/sys_exit,
raw pointer arithmetic, no `/` or `%`, no dynamic array or range indexing
(cg_clif can't link the bounds-check/panic shims). WAV/PNG are assembled
byte-by-byte; CRC32 uses the same const-table idea as SemFS.

## What v1 deliberately does NOT build

- No resampling, mixing, effects, or real-time audio out.
- No compressed PNG filters or deflate. Stored blocks keep the encoder
  tiny and the correctness signal strong.
- No display/UI: media is files in the namespace, ready for the hub or a
  future cloud package.

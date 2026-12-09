# M22b — the physical chainloader (design, 2026-11-02)

Status: IMPLEMENTED, DEMO 102 QEMU-verified 2026-11-05 and T540p metal-verified
2026-11-10 (METAL-B promoted; METAL-SAB automatically reverted to METAL-B).
GPT `SEMOS_STATE` support was added 2026-12-03: all LBAs below are relative to
that partition when present; the chainstub and kernel apply the same base and
bounds. Legacy whole-disk SemOS media remains supported. QEMU verification
staged B from ESP A, chainloaded trial B from the GPT partition, and promoted it.
A `rebuild fetch <http-url> <tag> <sha256-prefix>` delivery path was added 2026-12-05:
HTTP 200 and Content-Length are required, the drop-zone header is invalidated
before transfer, and ELF + the supplied 12–64 character SHA-256 prefix must
verify before the header commits.
QEMU validation downloaded a 108.7 MB candidate, staged and armed it, then
chainloaded and promoted it (DEMO 94/102a). Bulk TCP uses 32-frame bursts,
256 virtio RX buffers, and a 256 KiB receive window.
M22a machinery (slot state machine,
hash-bound vouch, trial/health/keep/auto-revert) is shipped and QEMU-verified
(DEMO 94/95/96/100). M22b makes the boot switch in self-rebuild-design.md §3
real: instead of a harness — or firmware NVRAM, which SemOS cannot write
post-ExitBootServices — a SemOS-managed **chainstub** (the UEFI PE that
firmware boots) reads the slot record off the SemOS media disk and loads that
kernel. The boot switch becomes identical on QEMU and the T540p.

## 0. Verified boot-chain facts (2026-11-02, read from the actual bits)

1. Firmware (OVMF in QEMU, real UEFI on the T540p) boots one fixed UEFI PE
   from the boot ESP. Today that PE is the `bootloader` 0.11 stub. Its kernel
   discovery is exactly `load_file_from_disk("kernel-x86_64")` — a
   **hardcoded filename on the stub's own ESP** — then
   `Kernel::parse` (xmas-elf) and `load_and_switch_to_kernel`
   (`bootloader-x86_64-common`), which does paging + `BootInfo` + long mode +
   jump. There is no slot awareness anywhere in it.
2. On the T540p the same chain is physical: `tools/esp-install/` installs the
   stub to `/boot/efi` (loader + efibootmgr entry) and the kernel ELF to
   `/boot/efi/kernel-x86_64`; `build-and-flash.sh` default mode is a
   kernel-only ESP update.
3. The kernel consumes from `BootInfo`: `framebuffer` (`main.rs:173`),
   `memory_regions` (`main.rs:195`, `memory.rs:184`), `rsdp_addr`
   (`main.rs:247`), `physical_memory_offset` (`paging.rs:1135`). All four are
   produced by `set_up_mappings`/`create_boot_info` — the same common-crate
   functions the stub calls. A first stage that replicates the stub's stage-2
   setup hands the kernel an environment it already accepts; boot-time
   behavior (framebuffer, memory layout, 512 KiB early stack — see the
   `BOOTLOADER_CONFIG` comment in `main.rs`) is unchanged by construction.
4. The SRBL slot record (media-disk LBAs 8190/8191, two copies, higher
   generation wins, CRC32, unknown version read-only) exists precisely so a
   stage that reads **no filesystem** can decide which kernel to load
   (self-rebuild-design.md §2).
5. The slot regions are in the **SemOS persistence region** — a bounded GPT
   `SEMOS_STATE` partition when present, otherwise legacy raw virtio/USB media.
   `persist_disk()` selects that region; the record and slots use fixed
   compile-time LBAs relative to it (`rebuild.rs:30-35`): record 8190/8191,
   slot A 262144, slot B 524288, drop zone 786432. The drop zone is bounded
   before LBA 1048446; the final 130 sectors of the persistence region hold a
   PANICLOG panic/trial-health snapshot readable from SemOS with `paniclog`.
   The chainstub discovers the same GPT partition through whole-disk UEFI
   handles. Nothing in the boot ESP is involved, and M22b adds no new
   inner-layout LBAs.

The missing pieces are exactly three:

- a **chainstub** PE that is the decision (replaces the stub on
  self-rebuild-enabled machines; superset of it — see §3);
- kernels delivered into the slot regions as **kernel ELFs** (not full boot
  images — the regions are on the media disk, firmware never touches them);
- kernel-side `rebuild stage-kernel` (M22a's `do_stage` already implements
  exactly the required streaming path; the delta is small, §5).

## 1. Boot decision (what the chainstub computes)

The chainstub scans UEFI block-device handles for the SemOS media: read
LBAs 8190/8191, keep the valid record, higher generation wins (the
`load_record()` logic in `rebuild.rs:142`, ported to the stub). Then:

| record state | boots |
|---|---|
| *(no media disk, or no valid record)* | ESP `kernel-x86_64` file — today's behavior |
| EMPTY (or STAGED) | slot A region if non-empty, else ESP fallback |
| TRIAL, `trial_count == 0` | trial slot's region *(the vouched candidate)* |
| TRIAL, `trial_count >= 1` | **auto-revert**: record → REVERTED, boot LKG slot / ESP fallback |
| HEALTHY | trial slot's *(awaiting `rebuild keep` / next revert)* |
| PROMOTED | trial slot's *(now LKG)* |
| REVERTED | 1 − `trial_slot` if non-empty, else ESP fallback |

A region counts "non-empty" only when its own recorded length and SHA-256
match the bytes on disk. SRBL v2 keeps the candidate descriptor at bytes
34..74, the other slot's descriptor at bytes 75..115, `trial_count` at byte
74, and CRC-32 at bytes 115..119. Thus a candidate and its LKG always have
independent hashes; v1 migration leaves the other descriptor empty and falls
back to the ESP rather than trusting unknown bytes.

Invariants:

- **Auto-revert is the default direction** (design doc §3): every
  fail-closed path — no record, empty region, hash mismatch, dead trial
  kernel — lands on last-known-good, and last-known-good falls back to the
  ESP kernel file, which falls back to a 5-minute USB reflash (the threat
  model's stated worst case).
- **The chainstub has exactly two mutations**: stamping a trial attempt and
  TRIAL → REVERTED. A failed trial never appears in any fallback chain,
  even when its bytes still hash-check.
- The kernel-side stale-TRIAL flip (`boot_check()`) stays — belt and braces,
  and it covers harness/env drift.

### The new state field: `trial_count` (SRBL v2)

M22a's auto-revert worked because the **harness** chose to boot A after a
failed trial. Physically, a failed trial only leaves `state = TRIAL` on disk
— and "TRIAL" means "boot the trial slot", so vector 5 (a wedged kernel is
never un-selected) would loop. The one-boot watchdog works as follows:

- boot N: TRIAL, count 0 → chainstub first persists count 1 in both record
  copies, then boots the candidate. If that write fails, the candidate is
  not booted: only the independently verified LKG or ESP is eligible.
- candidate runs, health gate fails (or it wedges/panics): never writes
  HEALTHY; the attempt was already persisted before it could execute.
- boot N+1: TRIAL, count ≥ 1 → chainstub REVERTS and boots LKG.

The kernel's `boot_check()` increment remains a belt-and-braces M22a path, so
physical trials may show a count greater than one. `stage-kernel` resets the
count to zero. v1 records decode with count zero and `store_record()` writes
v2 from the first write onward under generation-wins/CRC discipline. No new
magic or LBAs are introduced.

## 2. The chainstub

New host-built crate `tools/chainstub/` (not part of the kernel tree, like
`x86_64-runner`): `no_std`, `x86_64-uefi` target via nightly build-std (the
x86_64-runner proves this toolchain PE path; `uefi` 0.20 is already in the
cargo cache as the stub's dependency).

`#[entry] fn efi_main(image: Handle, st: SystemTable<Boot>)`:

1. **Serial** 16550 @ 0x3F8, 115200 (the kernel's config) — early diagnostics
   for the brick vectors that hit the chain stage.
2. **Block scan**: walk handles for `BlockIo`; for each, read LBAs 8190/8191
   (4 sectors) and test SRBL decode+CRC. Exactly one disk is expected to have
   a valid record; none → ESP fallback (§3).
3. **Decision** per §1.
4. **Load the chosen kernel ELF**: raw read from the media disk's fixed
   `slot_base + LBA` (streaming, ≤ 128 MiB, into `AllocatePages`
   LOADER_DATA — the pattern the stub's `load_file_from_disk` uses for the
   ESP file) with length/hash verified against the record **before** loading
   anything. On failure: the fallback row of §1 (never a silent pick).
5. **Stage 2 — identical to the stub's**: GOP framebuffer →
   `RawFrameBufferInfo` for `SystemInfo`; ExitBootServices → UEFI memory map
   → `LegacyFrameAllocator` → shared page tables; then
   `load_and_switch_to_kernel(Kernel::parse(bytes), boot_config, ...)` with
   `boot_config` = the runner's (1920×1080 minimum, per
   `x86_64-runner/src/main.rs:35-40`) + the kernel's 512 KiB early stack
   (`main.rs:130-133` — the comment records the 80 KiB overflow that caused
   "hang at IDT init").

The stub's stage-2 code (`bootloader-x86_64-uefi/src/main.rs`
`main_inner` + `bootloader_x86_64_common`) is the reference for every stage-1
decision; the chainstub keeps it, because a divergent stage-1 is exactly
where brick vectors live. Shared code (record decode, SHA-256) gets a small
`tools/semos-srbl/` host crate both the kernel (`rebuild.rs`, via
`#[path]`-style include or a no_std dep) and the chainstub use, so the two
code paths can't drift apart.

**Shipping:** the chainstub SUPERSETS the stub — no record anywhere ⇒ boot
the ESP `kernel-x86_64` file, byte-for-byte today's behavior. So the
chainstub can replace the stub on every machine, and any self-rebuild defect
is strictly better than, never worse than, the status quo.

**Not part of M22b:** chainstub self-update (~200 KB; ships with the image
build / `build-and-flash.sh --full`; recovery = ESP reflash). No signed
images (hash-bound human vouch is the control, design doc §0). No rollback
history (one previous slot, phone-A/B model). No on-device kernel compile
(unchanged: candidate ELFs are delivered off-device, the machinery is
identical either way).

## 3. ESP / disk layout — no new footprint

- **Boot ESP** (QEMU: the runner image's ESP; T540p: `/boot/efi`):
  `BOOTx64.EFI` = chainstub (replaces the stub), plus `kernel-x86_64` =
  today's LKG/cold-spare kernel (unchanged name/path; it is the fallback
  kernel and the repair-reflash target).
- **SemOS media disk**: unchanged from M22a — record 8190/8191 (SRBL, now
  v2), slot A/B regions 262144/524288 (128 MiB each; the slot now holds one
  **kernel ELF** — stripped, ~2–20 MiB — instead of a full boot image; the
  128 MiB capacity stays, which also tolerates the unstripped debug ELF:
  18 MiB as of the Oct 29 build), drop zone 786432 (SRBI header + payload,
  unchanged). The media disk is raw+SemFS; M22b writes **no filesystem
  metadata** — slot regions and the record are fixed-LBA, exactly the
  "no write-target arithmetic" rule that closed vector 4.

Note what this is NOT: the "slot images" of M22a's QEMU harness (the 110 MiB
`out/image-*.img` full boot disks) are a harness convenience for choosing
which kernel boots — M22b replaces that convenience. `image-a.img`'s ESP
kernel file is the "A source" (fallback + factory default) in DEMO 102.

## 4. Kernel-side deltas (`rebuild.rs`)

- **`srbl` v2 decode/encode**: `trial_count` plus independent descriptors
  for both slots, v1→v2 migration on first write, shared with the chainstub
  via `tools/semos-srbl/`.
- **`stage-kernel`** (REBUILD_OP_STAGE_KERNEL): strict M22b entry point —
  reject non-ELF input, reset `trial_count`, preserve the running slot's
  descriptor, and stream drop-zone payload → inactive slot with readback
  verification. Legacy `stage` remains for M22a's whole-disk harness only.
  VirtIO uses per-page DMA descriptors, since virtually contiguous BSS is
  not necessarily physically contiguous.
- **`boot_check()`**: retains the kernel-side watchdog increment and the
  stale-TRIAL revert path. Normal interactive builds spawn a production
  health task that proves a journaled `/tmp` write/read/delete, a fenced shell
  spawn, syscall spot-checks, a UDP netlog marker, optional RNG, and a
  persistent PANICLOG health snapshot before marking the trial HEALTHY.
  Trial builds therefore set `SEMOS_NETLOG_TARGET`; the health result goes to
  both netlog and the snapshot readable after fallback. The user still runs
  `rebuild keep` explicitly. The QEMU feeder uses the same health helper.
- **`status`**: print `trial_count` and the shared `semos-srbl` decision
  table's next boot source.
- `boot-next`, `keep`, `revert`, the vouch prompt, and audit lines:
  **unchanged**.

## 5. T540p metal integration

- `build-and-flash.sh`: `--full` installs the chainstub (instead of the stub)
  + efibootmgr entry — loader swap is first-time only; the default
  kernel-only ESP update stays as-is and remains the **repair** path
  (a broken record region? reflash the ESP kernel, 5 minutes, threat model's
  worst case).
- **Adopting self-rebuild on an existing metal boot** (record absent, LKG =
  ESP kernel = "slot A" by convention): `rebuild stage-kernel` (ELF via
  semos-pkg/USB into the drop zone) writes slot **B** (inactive — never the
  running slot) → `rebuild boot-next` (hash-bound vouch on the TTY) →
  reboot: chainstub takes over, trials B → health gate → `rebuild keep` →
  B is LKG, on the stick. From then on the **slot regions are the boot
  source**; updating LKG is `stage-kernel + boot-next + keep`, and the ESP
  `kernel-x86_64` file becomes the cold spare. (Document this explicitly at
  install time — the ESP update path no longer changes what boots.)
- Metal DEMO: `rebuild stage-kernel` from a USB-delivered ELF → vouch on the
  TTY → power cycle → trial kernel boots → keep → power cycle → LKG boots.
  This is what makes the design doc's "phone-OTA model — feels like an app
  update, never bricks the machine" claim true on hardware.

Guarded delivery uses `tools/write-m22b-dropzone.py`: it requires an ELF,
a whole block device, and a valid `SEMREG01` registry at LBA 16 before any
write. Substitute the confirmed Kingston device for `/dev/sdX`:

```
sudo python3 tools/write-m22b-dropzone.py /dev/sdX out/metal-b.elf METAL-B --dry-run
sudo python3 tools/write-m22b-dropzone.py /dev/sdX out/metal-b.elf METAL-B --yes
```

The normal interactive health path is also covered by
`tools/run-production-health-qemu.sh`: two chainstub boots, with the
production task (not the test feeder) marking the candidate HEALTHY before
`rebuild keep` promotes it. It asserts the expanded checks and receives the
live UDP health marker. `tools/run-postmortem-qemu.sh` separately boots a
deliberately panicking trial, proves automatic chainstub fallback, and reads
the saved reason from the known-good kernel through tier-0 `paniclog`.

## 6. Anti-brick fixtures (the open review tail)

File-level fixtures — the host fabricates the disk bytes (record + regions,
any combination), **no kernel build, no QEMU required**, runnable in CI:

| # | fixture | expected chainstub decision (asserted) |
|---|---|---|
| a | no media disk / no record | ESP `kernel-x86_64` |
| b | PROMOTED slot A / slot B | slot A's ELF |
| c | PROMOTED slot B / slot A | slot B's ELF |
| d | TRIAL slot B, count 0 | slot B's ELF (the trial) |
| e | TRIAL slot B, count ≥ 1 | record written REVERTED; slot A / ESP |
| f | selected region's bytes ≠ record sha256 | fallback (other slot / ESP), no pick of the corrupt ELF |
| g | both region candidates corrupt, record present | ESP fallback (last resort short of reset) |
| h | `format_version` unknown (≥ 3) | read-only rule: ESP fallback, record untouched |
| i | record only half-written (copy A valid, copy B torn) | higher-generation valid copy wins |

Layered on top, a QEMU pass boots fixtures b/d/e/h for the boot assertion.

## 7. QEMU validation — DEMO 102 (the harness stops choosing the boot image)

`tools/run-m22b-qemu.sh`. One QEMU command line for all boots:

```
qemu -drive image-a.img (ESP now holds the CHAINSTUB + REBUILD-A kernel file)
     -drive rebuild-disk.img (media disk: record + slots + drop zone)
     -drive sysroot.img (SATA, unchanged)
```

The harness fabricates the disk host-side and answers gates; it **never
selects** which kernel boots — that is the whole point of M22b:

1. **boot 1** (no record → ESP REBUILD-A): feeder runs
   `rebuild stage-kernel` for REBUILD-B and `rebuild boot-next` (host
   answers 'y'), proving the empty-record ESP fallback.
2. **boot 2** (TRIAL count 0): chainstub persists the attempt and boots
   slot-B REBUILD-B — **[DEMO 102a] PASS**. Health gate → HEALTHY →
   `rebuild keep` → PROMOTED.
3. **boot 3** (PROMOTED B): feeder stages REBUILD-SAB into slot A and arms
   its trial.
4. **boot 4** (TRIAL count 0): chainstub stamps and boots REBUILD-SAB; its
   health gate deliberately FAILS.
5. **boot 5** (TRIAL count ≥ 1): chainstub writes REVERTED and boots the
   independently hash-verified LKG slot B — **[DEMO 102b] PASS**, with no
   harness image selection or human intervention.
6. **boot 6** (both record copies changed to unknown format v3): chainstub
   chooses the ESP kernel and the harness stops before the kernel feeder;
   both on-disk records must be byte-identical to their pre-boot contents.

DEMO 94/95/96 remain as M22a's machine-validation; DEMO 102 supersedes them
as the boot-switch proof: the OS picked its own next kernel off the wire,
and when the kernel was broken, the OS picked the good one back.

## 8. Order of work

1. `tools/semos-srbl/` — record v2 decode/encode + decision table, host
   crate; kernel side includes it (or mirrors with a diff-checked copy).
2. `rebuild.rs` deltas (§4) — stage ELF guard, `trial_count` increment,
   `status` next-slot line.
3. `tools/chainstub/` — the PE (§2): serial, block scan, decision, ELF load,
   stub stage-2.
4. `tools/make-m22b-image.py` — runner UEFI img with the ESP stub PE swapped
   for the chainstub, `kernel-x86_64` file = the A source kernel.
5. DEMO 102 harness (`run-m22b-qemu.sh`, six boots) → PASS. This also
   regression-proves per-page VirtIO DMA on the new boot chain.
6. CI file fixtures (§6) + QEMU fixture boots.
7. Metal: `build-and-flash.sh --full` chainstub install + adoption flow (§5);
   on-hardware DEMO with the stick.
8. Docs: flip M22b `[✅]` in `docs/roadmap/map - self-extension.md` and
   MASTER_ROADMAP's "M22b physical chainloader for the self-rebuild
   capstone" line; update this file's Status.
# Roadmap — Self-Extension (the thesis core)

> Part of the [Master Roadmap](../MASTER_ROADMAP.md). Sibling themes:
> [networking](map%20-%20networking.md) · [phone](map%20-%20phone.md) · [gpu](map%20-%20gpu.md) ·
> [platform](map%20-%20platform.md). Historical log: [ROADMAP.md](../ROADMAP.md).
>
> **2026-10-01 — reorientation:** self-extension is demoted from thesis to
> demonstrated capability (M27, DEMO 80, M1–M4, DEMO 93 all stand). The governing
> thesis is now the [Governance Thesis](../GOVERNANCE_THESIS.md): machine-written
> code is untrusted by default; the OS survives it through bounded authority,
> attribution, detection, and reversibility. This file remains the technical
> detail for everything self-extension owns.

The headline: **an LLM agent writes its own modules, compiles them on the machine,
and loads them into the running system — with the security tiers as the capability
fence on agent-written code.** This theme owns on-device compilation, the module
loader, the package manager, and the self-rebuild capstone.

**Essential reading for any agent-authored code:**
[`semos-security-thesis.md`](../semos-security-thesis.md) (the security posture)
and [`provenance-commitment.md`](../provenance-commitment.md) (how authorship /
trust is tracked). Every new milestone answers the four surface questions before
work starts: new syscall? smallest shape? capability check? blast radius?

---

## M27 — rustc on SemOS (self-hosting) — ~80%, compile+run WORKS

The full upstream `rustc` (incl. the **Cranelift codegen backend**, ported to
`no_std`/the SemOS target) builds for SemOS and runs in Ring 3. On bare metal
(2026-06-15, DEMO 80) it took `hello.rs` through the **entire** pipeline — parse →
expand → typeck/borrowck → Cranelift codegen → ELF, reading `*.rlib` from a
disk-staged sysroot blob via `SYS_SYSROOT_READ` — and the program ran, `[exit]
code=0`, **control returned to sem-sh** (the post-compile freeze is resolved).

**Remaining:** sysroot/`.rlib` polish; the 86 MB `semos-rustc` `include_bytes!` is
**re-stubbed** because the 102 MB kernel it produced never boots (see the
kernel-size memory) — DEMO 80 needs the disk/ramdisk load path, not a baked-in
blob. Design notes: [`SELF_HOSTING_PLAN.md`](../SELF_HOSTING_PLAN.md),
[`M27_DISK_SYSROOT_DESIGN.md`](../M27_DISK_SYSROOT_DESIGN.md).

`semos-std` surface: `#[global_allocator]`, `io::{Read,Write,Seek}`,
`fs::{File,rename}`, `env`, `sync::{Mutex,Once}`, `thread::spawn + JoinHandle<T>`,
`process::Command`, `net::TcpStream`, `time::{Instant,Duration}`,
`path::{Path,PathBuf}`. **Build at opt-level=0 only** — any optimization
miscompiles the syscall path (underlying codegen bug still open).

---

## Module / Loader keystone — DONE 2026-06-15

The hardcoded `/bin` spawn table is **removed** → any ramfs/namespace ELF runs by
name (`spawn_namespace_elf` + `$PATH`), tier-scoped. The command "table" is **data,
not code**, so it updates live AND survives a kernel rebuild for free.

**M1 hello loop — DONE 2026-08-19 (QEMU):** `--features autocompile` boots to `demo80_autocompile`, which compiles `/hello.rs` with on-device semos-rustc (disk-blob sysroot, .rlib), spawns the ELF via `sem-sh -c` **fenced at tier 0**, and verifies its captured stdout byte-for-byte (`[DEMO 80] PASS: M1 hello loop`).

**M2 bug fix — DONE 2026-08-19 (QEMU):** same `autocompile` boot now runs `demo83_bugfix` after DEMO 80: seeds `/tmp/agentgen/m2/` with a bug report + buggy `calc.rs`, reproduces the failing selftest, writes the fix, recompiles, verifies byte-exact, then asks the human on serial (`Install /apps/calc? [y/N]`, fail-fast on n/timeout) before an atomic `/apps/.staging` rename install and a bare-name tier-0 smoke run. Approve and deny paths both PASS.

**M3 feature add — DONE 2026-08-21 (QEMU):** `demo87_featureadd` runs after DEMO 83 in the same `autocompile` boot: seeds `/tmp/agentgen/m3/` with a feature spec, `wc.rs`, and sample data; compiles `wc` on-device; verifies it in isolation (byte-exact `3 15 79` against kernel-computed counts — the first guest program to read a namespace file, via new `sys_open`/`sys_fread`/`sys_close` stubs in aot_semos's built-in stub table); then the serial approval gate (`Install /apps/wc? [y/N]`, fail-fast) and the same atomic `/apps/.staging` install + bare-name tier-0 smoke as M2. Approve and deny paths both PASS. Getting there surfaced two real bugs, both fixed: (1) `syscall_entry` destroyed the guest's callee-saved `r15` on EVERY syscall — it stashed the user RSP in r15 before saving it, so every syscall returned r15 = user RSP (cg_clif guests keep live values in r15; LLVM std-shim binaries rarely did, which is why it hid for months); fix stashes user RSP in a memory scratch slot instead. (2) the hand-assembled `sys_fread` stub was 7 bytes — one missing imm32 zero turned `mov eax, 12` into `mov eax, 0x0F00000C`.

**M4 self-repair — DONE 2026-08-21 (QEMU):** `demo88_selfrepair` runs after DEMO 87 in the same `autocompile` boot: seeds a "previously approved" `/apps/head1` v1 that traps when its data file is empty, then truncates `/apps/data/motd.txt` to zero bytes — the data change that starts the crashes. The health check sees the kernel fault sentinel `0xFA01FA17` from `kill_current_task` (the crash signal), the agent writes a `crash.log` panic log, reads it back plus the tool source, writes v2 (empty input exits 0 quietly), recompiles on-device, and verifies in isolation: empty input exits 0, live input prints the first line byte-exact, and the installed v1 re-run still crashes (so the repair demonstrably replaces something broken). Then the same fail-fast serial gate as M2/M3 (`Install /apps/head1 (repaired v2)? [y/N]`) — the only human step — and the atomic `/apps/.staging` rename repair + post-repair health check. Approve and deny paths both PASS. Trap engineering: a deliberately-crashing test guest cannot use any raw pointer deref (`read_volatile` or bare `*ptr` pull `panic_fmt`/`panic_null_pointer_dereference` via ub/precondition checks — unlinkable in aot_semos); the working trap is `transmute(1usize)` to `fn()` + call — an indirect call has no instrumentation, so the instruction-fetch #PF kills the task with the sentinel. Also learned: sem-sh propagates the child exit status through an i32, so a 32-bit sentinel comes back sign-extended — compare the low 32 bits.



**Headline demo — DONE 2026-09-05 (QEMU):** `demo93_greet` + the `greet93-test`
two-boot feeder deliver "ask the agent to add a `greet` command, it works seconds
later, the kernel never rebuilt" — with the SemFS persistence beat: the
agent-added command **survives a hard power cycle**. Boot 1: the feeder types
`greet` at sem-sh (`command not found` — the unknown-command beat), then
`selfdev 93`; the demo seeds `/tmp/agentgen/m93/` (feature spec + `greet.rs`),
compiles on-device, verifies byte-exact in isolation, waits at the same fail-fast
serial/TTY approval gate (`Install /apps/greet? [y/N]`), then installs via the
atomic `/apps/.staging` rename and smokes bare `greet` fenced at tier 0. Because
the SemFS journal is write-through, the install is durable the moment the rename
returns; the harness then **hard-kills QEMU mid-session** (no clean shutdown).
Boot 2: the journal replays, `/apps/greet` resolves, the feeder runs it by bare
name and byte-exact checks the greeting (`[DEMO 93] PASS: greet persisted across
hard-kill reboot`), then types `selfdev 80` as a coexistence smoke (`[DEMO 80]
PASS`). Harness: `run-greet93-qemu.sh` (answers the approval gate 'y' over the
serial pipe). Guest source: `user-programs/semos-rustc/test-sources/greet.rs` —
fixed greeting compiled in (no argv: cg_clif lacks the rsp-grab trampoline);
`GREET_EXPECTED` in main.rs must stay byte-identical to its `GREETING`. sem-sh's
`selfdev` builtin now accepts 93.

The tier-0 fence + `SYS_VOUCH`/`SYS_VOUCHES` (console-only elevation, bytes-bound)
are already in the kernel. See `project_semos_module_loader`,
[`VOUCH_MECHANISM_DESIGN_2026-06-15.md`](../VOUCH_MECHANISM_DESIGN_2026-06-15.md).

---

## Package Manager + Ecosystem (Phase 22 of the expansion)

`semos install` tools without manual ELF copying. From-scratch: the package
manager is yours; vendored deps are patched + audited.

### M43 — Package manager (`semos-pkg`) — DONE 2026-09-05 (QEMU)
- [x] `install <pkg>` → resolve from the local mirror, compile on-device, install to `/apps/` — as the `semos` sem-sh builtin over SYS_SEMOSPKG (142): `update | list | fetch | install | remove`
- [x] `remove` / `update`; DAG dependency resolution (topo order, cycle-detect; no version solver in v1)
- [x] DEMO 89: `semos install motd` → resolves `fortune → motd`, concatenates lib+bin behind a shared sys_* prelude, compiles on-device, byte-exact selftest, serial-approved, `/apps/motd` via staging rename, bare-name tier-0 smoke — `[DEMO 89] PASS`
- Scope note: the roadmap's literal `semos install ripgrep` needs std + ~40 deps + LLVM-grade codegen; v1 packages are SemOS-format no_std guests (docs/semos-pkg-design.md §0). The machinery — index, DAG, cache, approval-gated install — is the deliverable.

### M44 — crates.io mirror / cache — DONE 2026-09-05 (QEMU)
- [x] local registry index clone (`/var/lib/semos-pkg/registry.sem`); tarball cache (`/var/cache/crates/`) — both SemFS-journaled, so offline state survives hard kills; mirror = raw `SEMREG01` blob at virtio0 LBA 16 (legacy snapshot region, below the journal at LBA 8192), host-built by `tools/make-registry-image.py`
- [x] DEMO 90: mirror region host-wiped between boots → `semos install cowsay` resolves from clone+cache only → `[DEMO 90] PASS: offline install from local cache`; bonus beat: boot-1's `motd` re-runs byte-exact after the hard kill (journaled install)
- Harness: `run-semos-pkg-qemu.sh` (feature `pkg-test`; answers approval gates 'y' over serial). v1.1 candidates: HTTPS fetch via the existing TLS stack, index hash-pinning.

**Bare-metal validation — DONE 2026-10-28 (T540):** M43/M44 + DEMO 89 now run on
real silicon. The Kingston stick is the SemOS-media disk (SEMREG01 mirror at LBA
16, SemFS journal at LBA 8192): `semos install cowsay` compiled on-device with
the disk-staged sysroot (own `SEMOS_SYSROOT` GPT partition, distinct from the
`SEMOS_LOG` FAT partition), passed the byte-exact selftest, was approved by a
human **on the TTY** (LSR=0xFF "no UART" fix — a phantom serial byte used to
instant-deny), installed to `/apps`, and **survives reboots** via journal replay.
QEMU 3-boot journal test: format → replay → untouched-zeroed-stick, PASS.
Remaining on this thread is governance work (vouch → prompt/session
provenance), not more package features.

---

## CAPSTONE — Phase 22: SELF-REBUILD `[  ]`

The whole project points here: an OS that codes, modifies, rebuilds, and reboots
*itself* — safely. **The key split:** live userland extension = no reboot (done,
above); kernel self-rebuild = rebuild image → reboot, made to *feel* live by being
fast + stateful (phone-OTA model), done **without bricking the machine**.

**Design: [`self-rebuild-design.md`](../self-rebuild-design.md) (2026-09-05)** —
brick-vector threat model, SRBL slot record at LBA 8190/8191 (SemFS superblock
pattern), EMPTY→STAGED→PENDING→TRIAL→HEALTHY→PROMOTED/REVERTED state machine,
P-3 hash-bound vouch, auto-revert as the default failure direction, DEMO 94/95/96
QEMU plan. M22a = the machinery (harness plays the loader); M22b = the chainloader
that makes the boot switch physical.

### M22a — Self-host the full kernel build on-device `[~]`
- [x] on-device rustc compiles and runs a `no_std` binary using `alloc`: the QEMU
  `Vec`/`Box` smoke allocates, prints `alloc smoke: PASS`, and exits successfully.
  The native static linker selected 32 objects from the root crate and disk
  sysroot, producing a 695280-byte ELF; `tools/run-alloc-qemu.sh` reports PASS.
- [x] sysroot static linking works for real Rust programs: dependency search and
  enumeration, selective ar-member extraction, cross-object symbols/relocations,
  allocator shims, and host-identical SipHash-1-3-128 symbol hashing.
- [x] on-device rlib emission and consumption: `semos-srbl` builds into a real
  rlib on SemOS; both SemOS and the host compiler consume its metadata, and the
  SemOS-linked consumer prints `rlib smoke: PASS`. The encoder now writes real
  ODHT def-path maps and repeated-span offsets. `tools/run-rlib-qemu.sh` passes.
- [x] on-device rustc compiles `kernel-core` to a `.rlib` on the machine:
  the clean, non-prefilled 58-crate QEMU harness passed on 2026-12-19 in
  11,528 seconds. On-box metadata consumption, a 64-object SemOS Git export,
  real `git fsck`, and host metadata consumption all passed. The guest-built
  `libkernel_core-selfdev.rlib` SHA-256 is
  `85f8f1e1ffd98af29097c8d41d0ccefec13024f5b429bfb5f2a38f63ede23811`.
- [ ] full kernel image rebuilt on-device from its own source tree
- [x] deterministic host builds: two independent clean target directories produce
  byte-identical ELF and normalized GPT image hashes; clean builds took 51 and
  52 seconds. The normalized image boots to the SemOS shell.
- [ ] rebuilt image byte-reproducible vs the host-built one (or diff understood)

**Build-harness checkpoint (2026-12-14):** `tools/make-kernel-core-plan.py`
captures a clean Cargo build plan for 58 non-sysroot crates, emits a 16.5 MB
source archive, and generates strict `sem-sh -f` commands. Serial curve25519
avoids the only host proc-macro; `polyval_force_soft` avoids the unavailable
on-box assembler. Build-script cfg flags and generated files are preserved.
`sem-sh` supports strict script files, `env KEY=VALUE`, and binary-safe `cp`.
`tools/run-kernel-core-host-plan.sh` verifies the complete host plan and a
metadata consumer. `tools/run-kernel-core-qemu.sh` is the RAM-only guest
acceptance harness; it exports the rlib through SemOS Git for host verification.

**Harness follow-up (2026-12-17):** the final `kernel_core` invocation uses the
stable `libkernel_core-selfdev.rlib` filename instead of making both harnesses
track Cargo's changing `extra-filename` hash. Dependency artifact hashes are
unchanged. A clean Linux baseline passes all 144 kernel-core tests and
regenerates all 58 invocations with matching producer/consumer paths.

Resolved failures with evidence:
- SemFS stopped the 275-file import at registry capacity and then at 64 Git
  fanout directories. The registry now grows on demand and directories support
  all 256 prefixes; source import and the on-box commit pass.
- On-box rlibs initially failed `ModChild` symbol decoding. Real ODHT maps and
  repeated-span offsets fixed the encoder; the SemOS consumer prints
  `rlib smoke: PASS`, and the host consumes the same rlib.
- Dependency builds lacked unqualified core macros (`write!`, `assert_eq!`, etc.).
  The compiler's standard-library injection now adds `#[macro_use]` to core,
  which passes the macro smoke and original Rust-2015 `hash32` without source
  patches or edition changes.
- `polyval` initially caused recursive rustc invocation: global assembly asked
  for LLVM, but rustc-host always supplies Cranelift. The host now uses GNU `as`
  and maps `rust-lld` to `as` correctly. The complete 58-crate host plan passes.
- Cranelift embedded the kernel heap's zero-filled arena in the kernel-core
  rlib: a 1 GiB arena produced a 1.1 GiB artifact. The arena now belongs to the
  platform kernels (1 GiB x86_64, 128 MiB AArch64), reducing the rlib to 7.9 MiB.
  The file ceiling is 192 MiB and large positional writes avoid one full copy.
  All 144 kernel-core tests and both architecture checks pass.

### M22b — A/B boot slots + watchdog rollback — MACHINERY DONE 2026-09-08 (QEMU)
The non-negotiable safety net — a self-modifying OS *will* produce a broken kernel.
- [x] two slots (A/B) as fixed-LBA disk regions; new image → INACTIVE slot only (`rebuild stage` from the drop zone, streaming + sha256 + readback verify)
- [x] watchdog-equivalent: the trial kernel must run the health gate and set HEALTHY *from within the trial*; a stale TRIAL at next boot auto-reverts to last-known-good (no timer needed — the record IS the watchdog)
- [x] DEMO 94: candidate staged → hash-bound human vouch → trial boot → health gate → `rebuild keep` → PROMOTED
- [x] DEMO 95: sabotage candidate (health gate deliberately fails) → next boot of the previous kernel sees the stale TRIAL → auto-REVERTED — the anti-brick proof
- [x] DEMO 96: host-corrupted staged image → hash mismatch at `boot-next` → refused before any reboot
- [x] physical chainloader implemented: `tools/chainstub` (UEFI PE), SRBL v2 independent A/B descriptors, pre-boot trial-attempt stamp, dead-trial exclusion, ESP fallback — **DEMO 102 six-boot QEMU PASS 2026-11-05** ([design](../self-rebuild-chainloader.md)); the harness never chooses the trial/LKG boot image
- [x] T540p metal adoption VERIFIED 2026-11-10: `METAL-B` staged, trialed, marked HEALTHY by the production gate, human-promoted, and booted as LKG; `METAL-SAB` then failed its trial and the chainstub auto-REVERTED to slot-B `METAL-B` on the Kingston media
- Harnesses: `tools/run-rebuild-qemu.sh` (M22a, DEMO 94/95/96), `tools/run-m22b-qemu.sh` (DEMO 102), and `tools/run-production-health-qemu.sh` (normal interactive health/promotion path). `tools/semos-srbl` host fixtures cover the decision table and record migration. `tools/write-m22b-dropzone.py` guards metal candidate delivery with an ELF check + SEMREG01 media validation. SemFS journal log is bounded (32768 sectors) so slot regions are never journal traffic.

### M22c — Versioned state-migration blob + ABI versioning `[  ]`
- [ ] versioned `system-state` blob the old kernel writes / new kernel migrates
- [ ] **syscall ABI versioned** — adding a syscall bumps the version; older-ABI userland still runs (or is flagged)
- [ ] per-item persistence decided: vouch grants likely RESET on kernel change; `/apps` tools persist

### M22d — Human-vouched kernel promotion `[  ]`
A self-rebuilt kernel is the ultimate "tool the agent made" — same deny-by-default.
- [ ] agent-built kernel boots only provisionally (one-shot / B slot)
- [ ] promotion to default requires an explicit human vouch (review the diff)
- [ ] the agent has NO path to self-promote (mirrors `SYS_VOUCH`'s console-only authority)

### M22e — Postmortem + on-box provenance `[~]`
- [x] P15 DEV-A51/A52 (2026-12-06): continuous UDP netlog from boot, nonblocking
  panic-time flush, bounded PANICLOG snapshots, expanded production health
  (disk R/W + spawn + syscalls + netlog + snapshot), automatic panic fallback,
  and tier-0 `paniclog` recovery on the promoted A51 kernel.
- [x] `sem-git`/`sem-git-core`: SHA-1 + zlib-compatible loose blob/tree/commit
  objects, recursive snapshots, one-parent history, durable outgoing queue,
  batched fast-forward-only push. QEMU two-boot PASS: offline commit queues,
  second commit pushes six objects in 1032 ms, history and `outgoing 0` persist;
  host `git fsck` and `git log` are clean. `tools/run-git-qemu.sh` is the harness.
- [x] On-box source import: all 275 files in the kernel source archive pass
  SHA-256 verification and commit as `d2839219676159f99f5fbcc7ef2d1117f07cd744`.
  The object registry grows on demand and directories support all 256 Git fanout
  prefixes; `tools/run-source-qemu.sh` passes.
- [x] P15 native commit/push and bare-mirror verification: commit `2ac06784`,
  three objects in 354 ms, `outgoing 0`, clean host `git fsck`, expected file
  contents visible through real `git log`/`cat-file`.
- [ ] Diverse double-compiling: scheduled Linux rebuild of the same commit,
  compared with the deterministic on-box image hash (depends on M22a).

**Why this is the capstone:** after M22 the loop closes — live userland extension
(done) + safe, stateful, human-gated kernel rebuild = the agent-native
self-extending sovereign OS, fully realized.

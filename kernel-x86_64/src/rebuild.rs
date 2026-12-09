//! M22a self-rebuild machinery (docs/self-rebuild-design.md) + the M22b
//! record format / chainloader decision (docs/self-rebuild-chainloader.md):
//! SRBL slot record, candidate staging, hash-bound human vouch, and the
//! trial/health/keep/revert state machine. Auto-revert is the default
//! failure direction; promotion is the only transition that requires a human.
//!
//! ## The shared crate
//!
//! The on-disk record — layout, the fixed LBAs, the v1/v2 encode/decode with
//! CRC, and the "higher generation wins" copy pick — lives in the shared
//! no_std crate `semos-srbl`, and so does the chainloader [decide] table. The
//! M22b chainstub reads the *same bytes* at boot; keeping the record and the
//! decision in one crate is what stops the two code paths from drifting. This
//! module is the kernel-side state machine on top of it: it reads/writes the
//! record through `persist_disk()`, drives the `rebuild` command surface, and
//! stamps `trial_count` (the one-boot watchdog the chainstub consumes at the
//! next boot — chainloader §1/§4).
//!
//! Record format: M22a wrote **v1** (CRC over `b[0..74]` at 74..78). Every
//! write this module makes is **v2** (`trial_count` at byte 74, independent
//! descriptors for both slots, CRC over `b[0..115]` at 115..119). v1 records
//! still decode with `trial_count = 0` and an empty other-slot descriptor, so
//! disks written by an M22a kernel keep working until their first rewrite.
//! Unknown format versions decode to `None` — read-only,
//! never "repaired" (chainloader §6 fixture h).
//!
//! `SRBL_*` state constants re-export the crate values under the M22a names
//! main.rs and the harness logs already speak; `JOURNAL_LOG_CAP` the same.
//!
//! ## Layout in the selected persistence region
//! (`persist_disk()` chooses a bounded GPT SEMOS_STATE partition or legacy raw
//! media; all LBAs below are relative to that region — no unbounded write-target
//! arithmetic anywhere, closing threat vector 4):
//!
//! ```text
//!   LBA 16              semos-pkg registry mirror (SEMREG01, M43/M44)
//!   LBA 8190/8191       SRBL slot record, copies A/B (generation wins)
//!   LBA 8192..40960     SemFS journal (log bounded at 32768 sectors so the
//!                       regions above are never journal traffic)
//!   LBA 262144..524288  slot A image region (128 MiB)
//!   LBA 524288..786432  slot B image region (128 MiB)
//!   LBA 786432..1048446 drop zone: [4B "SRBI"][4B pad][u64 len][16B tag]
//!                       (a drop zone between journal and slots once overran
//!                       into slot A; keep the big regions disjoint)
//!   final 130 sectors   PANICLOG snapshot (legacy raw media: 1048446..1048576;
//!                       GPT SEMOS_STATE: relative to the partition end)
//! ```

// Re-exported for main.rs / the rebuild-test feeder's existing vocabulary.
pub use semos_srbl::JOURNAL_LOG_CAP;
use semos_srbl::{
    decide, pick_record, slot_base, state_name, BootSource, RegionRead, Sha256, SlotRecord,
    STATE_EMPTY, STATE_HEALTHY, STATE_PROMOTED, STATE_REVERTED, STATE_STAGED, STATE_TRIAL,
    DROP_ZONE_CAPACITY_BYTES, DROP_ZONE_LBA, SECTOR, SLOT_CAPACITY_SECTORS,
    SLOT_RECORD_LBA_A, SLOT_RECORD_LBA_B,
};

// M22a log/feeder vocabulary — the same bytes, the established names.
pub const SRBL_EMPTY: u8 = STATE_EMPTY;
pub const SRBL_STAGED: u8 = STATE_STAGED;
pub const SRBL_TRIAL: u8 = STATE_TRIAL;
pub const SRBL_HEALTHY: u8 = STATE_HEALTHY;
pub const SRBL_PROMOTED: u8 = STATE_PROMOTED;
pub const SRBL_REVERTED: u8 = STATE_REVERTED;

/// Stage streaming chunk; virtio-blk splits it into per-page DMA descriptors.
const CHUNK: usize = 1024 * 1024;
/// Drop-zone header magic (`make-rebuild-disk.py` writes it).
const SRBI_MAGIC: &[u8; 4] = b"SRBI";
/// ELF magic — M22b slot payloads are kernel ELFs (chainloader §4).
const ELF_MAGIC: [u8; 4] = *b"\x7FELF";

/// Status-time liveness stub: assume every recorded region is live. A full
/// liveness check (re-read + re-hash, up to 128 MiB) belongs at
/// stage/boot-next, not at a `rebuild status`; this only feeds the shared
/// chainloader table so `status` can predict which boot source the next boot
/// targets (decide is pure — it never writes the record).
struct RegionsAssumedLive;
impl RegionRead for RegionsAssumedLive {
    fn region_ready(&mut self, _slot: u8, _image: semos_srbl::SlotImage) -> bool {
        true
    }
}

// ---------------------------------------------------------------------------
// Record I/O (write-through, both copies, generation wins — SemFS pattern)
// ---------------------------------------------------------------------------

fn dev() -> Option<&'static dyn kernel_core::drivers::BlockDevice> {
    crate::persist_disk()
}

/// Decode one LBA's copy; `None` on read error or a bad/unknown record.
fn read_copy(d: &dyn kernel_core::drivers::BlockDevice, lba: u64) -> Option<SlotRecord> {
    let mut sec = [0u8; SECTOR];
    d.read_blocks(lba, &mut sec).ok()?;
    SlotRecord::decode(&sec)
}

/// Read both SRBL copies; the valid one with the higher generation wins.
/// `None` when both are absent / corrupt / unknown-version (never
/// auto-format: a missing record just means "no self-rebuild in progress").
pub fn load_record() -> Option<SlotRecord> {
    let d = dev()?;
    pick_record(read_copy(d, SLOT_RECORD_LBA_A), read_copy(d, SLOT_RECORD_LBA_B))
}

/// Persist a record: bump the generation, write copy A then copy B. A power
/// cut between the two leaves the older copy intact — generation decides.
/// Emits format **v2** (the crate's `encode`), migrating any v1 record in
/// place on its first rewrite.
fn store_record(rec: &SlotRecord) -> bool {
    let Some(d) = dev() else { return false };
    let mut next = *rec;
    next.generation = next.generation.wrapping_add(1);
    let sec = next.encode();
    if d.write_blocks(SLOT_RECORD_LBA_A, &sec).is_err() {
        return false;
    }
    if d.write_blocks(SLOT_RECORD_LBA_B, &sec).is_err() {
        return false;
    }
    true
}

// ---------------------------------------------------------------------------
// Boot-time trial detection (runs unconditionally — cheap when no record)
// ---------------------------------------------------------------------------

static TRIAL_ACTIVE: core::sync::atomic::AtomicBool =
    core::sync::atomic::AtomicBool::new(false);

pub fn trial_active() -> bool {
    TRIAL_ACTIVE.load(core::sync::atomic::Ordering::Relaxed)
}

/// Called from boot after the SemFS journal mount. If the record says a trial
/// is armed: when OUR build tag matches, we are the candidate — arm the health
/// gate **and stamp the one-boot watchdog** (`trial_count += 1`, chainloader
/// §4); the chainstub sees `trial_count >= 1` at the next boot and auto-reverts
/// if we never reached HEALTHY. When the tag does NOT match, the previous
/// trial never reached HEALTHY on this machine, so last-known-good is running
/// and the record flips to REVERTED (belt-and-braces next to the chainstub's
/// rule — this path also covers harness / env drift). Auto-revert is the
/// default direction.
pub fn boot_check() {
    let Some(rec) = load_record() else { return };
    if rec.state != SRBL_TRIAL {
        return;
    }
    let my_tag = crate::SEMOS_BUILD_TAG.as_bytes();
    let tag_len = my_tag.len().min(16);
    if rec.trial_tag[..tag_len] == my_tag[..tag_len]
        && (tag_len == 16 || rec.trial_tag[tag_len] == 0)
    {
        // I am the candidate. Stamp the watchdog BEFORE the health gate, while
        // serial + journal are alive — the wedge this guards against happens
        // later. Best-effort persist (journal-disciplined, as every write here):
        // a failed stamp is logged; the chainstub remains the primary revert
        // path and the stale-TRIAL path below still catches a tag mismatch.
        let mut r = rec.clone();
        r.trial_count = r.trial_count.wrapping_add(1);
        let stamped = store_record(&r);
        TRIAL_ACTIVE.store(true, core::sync::atomic::Ordering::Relaxed);
        crate::println!(
            "[rebuild] TRIAL boot: I am the candidate (slot {}, tag {}, trial_count now {})",
            rec.trial_slot,
            crate::SEMOS_BUILD_TAG,
            r.trial_count
        );
        if !stamped {
            crate::println!("[rebuild] WARN: trial_count stamp failed to persist");
        }
    } else {
        let mut r = rec.clone();
        r.state = SRBL_REVERTED;
        let _ = store_record(&r);
        crate::println!(
            "[rebuild] stale TRIAL (tag never proved healthy) — last-known-good is running; record -> REVERTED"
        );
        crate::println!("[DEMO 95] PASS: stale TRIAL reverted to last-known-good");
    }
}

/// Current record state (for the test feeder). `None` = no record / no disk.
pub fn current_state() -> Option<u8> {
    load_record().map(|r| r.state)
}

/// Health gate passed: TRIAL -> HEALTHY. Internal (kernel task) path — not a
/// syscall; only the trial kernel itself can mark itself healthy.
/// `trial_count` is left untouched (it is the watchdog's clock, not a state).
pub fn mark_healthy() {
    let Some(mut rec) = load_record() else { return };
    if rec.state != SRBL_TRIAL {
        return;
    }
    rec.state = SRBL_HEALTHY;
    if store_record(&rec) {
        crate::println!("[rebuild] health gate PASS — record -> HEALTHY");
    }
}

// ---------------------------------------------------------------------------
// Staging
// ---------------------------------------------------------------------------

/// Which slot we are running from, inferred from the record (see design §3:
/// the initial image is conventionally slot A; the trial/promoted slot is
/// `trial_slot`; a stale TRIAL means we're the OTHER slot).
fn running_slot(rec: Option<&SlotRecord>) -> u8 {
    match rec {
        Some(r) => match r.state {
            SRBL_TRIAL => {
                if trial_active() { r.trial_slot } else { 1 - r.trial_slot }
            }
            SRBL_HEALTHY | SRBL_PROMOTED => r.trial_slot,
            SRBL_REVERTED => 1 - r.trial_slot,
            _ => 0, // EMPTY/STAGED: initial image is slot A by convention
        },
        None => 0,
    }
}

/// Hash `bytes` bytes starting at `lba`, streaming in CHUNK pieces.
fn hash_region(lba: u64, bytes: u64) -> Option<[u8; 32]> {
    let d = dev()?;
    let mut h = Sha256::new();
    let mut buf = alloc::vec![0u8; CHUNK];
    let mut done = 0u64;
    while done < bytes {
        let want = core::cmp::min(CHUNK as u64, bytes - done);
        let padded = (want as usize).div_ceil(SECTOR) * SECTOR;
        d.read_blocks(lba + done / SECTOR as u64, &mut buf[..padded]).ok()?;
        h.update(&buf[..want as usize]);
        done += want;
    }
    Some(h.finalize())
}

// ---------------------------------------------------------------------------
// Command surface (SYS_REBUILD backing)
// ---------------------------------------------------------------------------

pub const REBUILD_OP_STATUS: u64 = 1;
pub const REBUILD_OP_STAGE: u64 = 2;
pub const REBUILD_OP_BOOT_NEXT: u64 = 3;
pub const REBUILD_OP_KEEP: u64 = 4;
pub const REBUILD_OP_REVERT: u64 = 5;
pub const REBUILD_OP_STAGE_KERNEL: u64 = 6;
pub const REBUILD_OP_FETCH: u64 = 7;

fn print_status() {
    match load_record() {
        None => crate::println!("rebuild: no slot record (no self-rebuild in progress)"),
        Some(r) => {
            crate::println!(
                "rebuild: state={} generation={} trial_slot={} trial_count={} image_len={}",
                state_name(r.state),
                r.generation,
                r.trial_slot,
                r.trial_count,
                r.image_len
            );
            crate::print!("rebuild: candidate sha256 = ");
            for b in &r.image_sha256[..8] {
                crate::print!("{:02x}", b);
            }
            crate::println!("…");
            crate::println!(
                "rebuild: running slot {} ({})",
                running_slot(Some(&r)),
                if trial_active() { "TRIAL candidate" } else { "last-known-good" }
            );
            // M22b: predict the next boot via the shared chainloader table.
            // Regions are assumed live at status time (decide never writes).
            let d = decide(Some(&r), &mut RegionsAssumedLive);
            match d.source {
                BootSource::Slot(s) => {
                    crate::println!("rebuild: next boot -> slot {} ({})", s, d.why)
                }
                BootSource::Esp => {
                    crate::println!("rebuild: next boot -> ESP kernel file ({})", d.why)
                }
            }
        }
    }
}

/// Stage the drop-zone payload into the inactive slot region, hashing as we
/// go; record -> STAGED with the hash bound and the watchdog reset
/// (`trial_count = 0`, chainloader §4 — a fresh candidate gets its own
/// one-boot budget). Streaming, no giant buffers.
fn do_stage(kernel_only: bool) -> u64 {
    let Some(d) = dev() else {
        crate::println!("rebuild: stage: no persistence disk (virtio0/usb0)");
        return u64::MAX;
    };
    // Drop-zone header.
    let mut head = [0u8; SECTOR];
    if d.read_blocks(DROP_ZONE_LBA, &mut head).is_err() || &head[0..4] != SRBI_MAGIC {
        crate::println!("rebuild: stage: no candidate in the drop zone (SRBI missing)");
        return u64::MAX;
    }
    let len = u64::from_le_bytes(head[8..16].try_into().unwrap());
    let mut tag = [0u8; 16];
    tag.copy_from_slice(&head[16..32]);
    let slot_capacity = SLOT_CAPACITY_SECTORS * SECTOR as u64;
    let drop_capacity = DROP_ZONE_CAPACITY_BYTES;
    let capacity = core::cmp::min(slot_capacity, drop_capacity);
    if len == 0 || len > capacity {
        crate::println!(
            "rebuild: stage: candidate {} bytes exceeds bounded drop-zone capacity {} — refused before sector 1",
            len,
            capacity
        );
        return u64::MAX;
    }

    let mut payload_head = [0u8; SECTOR];
    let elf = len >= 4
        && d.read_blocks(DROP_ZONE_LBA + 1, &mut payload_head).is_ok()
        && payload_head[0..4] == ELF_MAGIC;
    if kernel_only && !elf {
        crate::println!("rebuild: stage-kernel: payload is not a kernel ELF — refused");
        return u64::MAX;
    }
    if !kernel_only && !elf {
        crate::println!("rebuild: stage: NOTE: legacy whole-image payload (not an ELF)");
    }

    let rec = load_record();
    let running = running_slot(rec.as_ref());
    let target = 1 - running;
    let previous = rec
        .as_ref()
        .and_then(|r| r.slot_image(running))
        .unwrap_or_else(semos_srbl::SlotImage::empty);
    crate::println!(
        "rebuild: staging {} bytes from drop zone -> slot {} …",
        len,
        target
    );

    // Stream: drop zone -> slot region, hashing the logical stream. The
    // payload starts at the sector after the drop-zone header.
    let mut h = Sha256::new();
    let mut buf = alloc::vec![0u8; CHUNK];
    let mut done = 0u64;
    let payload_base = DROP_ZONE_LBA + 1;
    while done < len {
        let want = core::cmp::min(CHUNK as u64, len - done);
        let padded = (want as usize).div_ceil(SECTOR) * SECTOR;
        let sector_off = done / SECTOR as u64;
        if d
            .read_blocks(payload_base + sector_off, &mut buf[..padded])
            .is_err()
        {
            crate::println!("rebuild: stage: drop-zone read failed at byte {}", done);
            return u64::MAX;
        }
        if d
            .write_blocks(slot_base(target) + sector_off, &buf[..padded])
            .is_err()
        {
            crate::println!("rebuild: stage: slot write failed at byte {}", done);
            return u64::MAX;
        }
        h.update(&buf[..want as usize]);
        done += want;
        if done % (16 * CHUNK as u64) == 0 || done == len {
            crate::println!("rebuild: stage: {} / {} bytes", done, len);
        }
    }
    let hash = h.finalize();

    // Verify what actually landed on the disk (torn write detection).
    let Some(readback) = hash_region(slot_base(target), len) else {
        crate::println!("rebuild: stage: readback hash failed");
        return u64::MAX;
    };
    if readback != hash {
        crate::println!("rebuild: stage: readback hash MISMATCH — not staged");
        return u64::MAX;
    }

    let mut next = rec.unwrap_or_else(SlotRecord::empty);
    next.state = SRBL_STAGED;
    next.trial_slot = target;
    next.trial_tag = tag;
    next.image_len = len;
    next.image_sha256 = hash;
    next.other_image_len = previous.len;
    next.other_image_sha256 = previous.sha256;
    next.trial_count = 0; // chainloader §4: a fresh candidate restarts the watchdog
    if !store_record(&next) {
        crate::println!("rebuild: stage: slot record write failed");
        return u64::MAX;
    }
    crate::print!("rebuild: staged slot {} ({} bytes, sha256 ", target, len);
    for b in &hash[..8] {
        crate::print!("{:02x}", b);
    }
    crate::println!("…) — `rebuild boot-next` to arm a trial");
    0
}

/// Arm the trial: re-verify the staged image byte-for-byte (a torn/corrupted
/// slot is caught HERE, before any reboot), then the hash-bound human gate,
/// then record -> TRIAL. `trial_count` is 0 (reset by stage) — the watchdog
/// is armed for the candidate's first boot.
fn do_boot_next() -> u64 {
    let Some(rec) = load_record() else {
        crate::println!("rebuild: boot-next: no slot record");
        return u64::MAX;
    };
    if rec.state != SRBL_STAGED {
        crate::println!(
            "rebuild: boot-next: state is {}, need STAGED",
            state_name(rec.state)
        );
        return u64::MAX;
    }
    crate::println!(
        "rebuild: re-verifying staged image ({} bytes)…",
        rec.image_len
    );
    let Some(hash) = hash_region(slot_base(rec.trial_slot), rec.image_len) else {
        crate::println!("rebuild: boot-next: re-verify read failed");
        return u64::MAX;
    };
    if hash != rec.image_sha256 {
        crate::println!("rebuild: boot-next: staged image hash MISMATCH — refusing to arm");
        crate::println!("[DEMO 96] PASS: torn candidate rejected at vouch");
        return u64::MAX;
    }
    let mut prompt = alloc::string::String::from("  Boot trial kernel slot ");
    prompt.push_str(if rec.trial_slot == 0 { "A" } else { "B" });
    prompt.push_str(" sha256=");
    for b in &rec.image_sha256[..8] {
        prompt.push_str(&alloc::format!("{:02x}", b));
    }
    prompt.push_str("…? [y/N] ");
    let (approved, tty) = crate::demo_approval_prompt(&prompt, 18600);
    if !approved {
        crate::println!("[AUDIT] DENY trial boot reason=denied_or_timeout (fail-fast)");
        return u64::MAX;
    }
    crate::println!(
        "[AUDIT] APPROVE trial boot slot={} sha256bound=yes by=human tty={}",
        rec.trial_slot,
        tty
    );
    let mut next = rec.clone();
    next.state = SRBL_TRIAL;
    // trial_count stays 0 (stage reset it); the candidate's boot_check stamps 1.
    if !store_record(&next) {
        crate::println!("rebuild: boot-next: slot record write failed");
        return u64::MAX;
    }
    crate::println!("rebuild: boot-next armed — next boot trials slot {}", rec.trial_slot);
    0
}

/// Human keep: HEALTHY -> PROMOTED (console + gate).
fn do_keep() -> u64 {
    let Some(rec) = load_record() else {
        crate::println!("rebuild: keep: no slot record");
        return u64::MAX;
    };
    if rec.state != SRBL_HEALTHY {
        crate::println!(
            "rebuild: keep: state is {}, need HEALTHY (trial must prove itself first)",
            state_name(rec.state)
        );
        return u64::MAX;
    }
    let (approved, tty) =
        crate::demo_approval_prompt("  Keep trial kernel as last-known-good? [y/N] ", 18600);
    if !approved {
        crate::println!("[AUDIT] DENY keep reason=denied_or_timeout (fail-fast)");
        return u64::MAX;
    }
    crate::println!("[AUDIT] APPROVE keep slot={} by=human tty={}", rec.trial_slot, tty);
    let mut next = rec.clone();
    next.state = SRBL_PROMOTED;
    if !store_record(&next) {
        return u64::MAX;
    }
    crate::println!("rebuild: PROMOTED — slot {} is the new last-known-good", rec.trial_slot);
    crate::println!("[DEMO 94] PASS: candidate staged, trialed, healthy, human-promoted");
    0
}

/// Human revert: any in-progress state -> REVERTED.
fn do_revert() -> u64 {
    let Some(rec) = load_record() else {
        crate::println!("rebuild: revert: no slot record");
        return u64::MAX;
    };
    let mut next = rec.clone();
    next.state = SRBL_REVERTED;
    if !store_record(&next) {
        return u64::MAX;
    }
    crate::println!("rebuild: REVERTED — next boot selects last-known-good");
    0
}

/// SYS_REBUILD backing. Console gate for mutations is at the dispatcher.
pub fn run_rebuild(op: u64, spec: Option<&str>) -> u64 {
    match op {
        REBUILD_OP_STATUS => {
            print_status();
            0
        }
        REBUILD_OP_STAGE => do_stage(false),
        REBUILD_OP_STAGE_KERNEL => do_stage(true),
        REBUILD_OP_BOOT_NEXT => do_boot_next(),
        REBUILD_OP_KEEP => do_keep(),
        REBUILD_OP_REVERT => do_revert(),
        REBUILD_OP_FETCH => match (dev(), spec) {
            (Some(disk), Some(spec)) => match crate::rebuild_fetch::fetch(disk, spec) {
                Ok(()) => 0,
                Err(error) => {
                    crate::println!("rebuild: fetch: {}", error);
                    u64::MAX
                }
            },
            (None, _) => {
                crate::println!("rebuild: fetch: no persistence disk");
                u64::MAX
            }
            (_, None) => {
                crate::println!("rebuild: usage: rebuild fetch <http-url> <tag> <sha256-prefix>");
                u64::MAX
            }
        },
        _ => {
            crate::println!("rebuild: unknown op {}", op);
            u64::MAX
        }
    }
}
//! semos-srbl — the SemOS self-rebuild slot record (SRBL) shared crate.
//!
//! One byte contract, three consumers that MUST not drift apart:
//!
//! - the kernel (`kernel-x86_64/src/rebuild.rs`) reads/writes the record and
//!   holds the trial/health/keep/revert state machine;
//! - the M22b chainstub (`tools/chainstub/`) reads the record at boot and
//!   makes the [decision] (trial-attempt stamp and TRIAL -> REVERTED only);
//! - the host harness / CI fixtures, which synthesize records and regions
//!   without a kernel build or QEMU to brute-force the decision table.
//!
//! Layout, geometry, and the anti-brick invariants are specified in
//! `docs/self-rebuild-chainloader.md` (and `docs/self-rebuild-design.md`
//! for M22a's state machine). No alloc, no std — compiles for the kernel
//! targets and the host alike.

#![no_std]

pub mod crc32;
pub mod decision;
pub mod record;
pub mod sha256;

pub use decision::{
    decide, fallback_after_trial_stamp_failure, BootSource, Decision, RecordWrite, RegionRead,
};
pub use record::{
    pick_record, slot_base, state_name, SlotImage, SlotRecord, STATE_EMPTY, STATE_HEALTHY,
    STATE_PROMOTED, STATE_REVERTED, STATE_STAGED, STATE_TRIAL, CHUNK,
    DROP_ZONE_CAPACITY_BYTES, DROP_ZONE_END_LBA, DROP_ZONE_LBA, JOURNAL_LOG_CAP,
    LEGACY_REGION_SECTORS, PANIC_DUMP_SECTORS, SECTOR, SLOT_A_BASE, SLOT_B_BASE,
    SLOT_CAPACITY_SECTORS, SLOT_RECORD_LBA_A, SLOT_RECORD_LBA_B,
};
pub use sha256::Sha256;

/// IEEE CRC-32 of `data` (the record header's integrity check).
pub use crc32::crc32;
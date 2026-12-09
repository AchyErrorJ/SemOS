//! The SRBL slot record: fixed geometry, encode/decode, v1→v2 format, and
//! the two-copy "generation wins" pick.
//!
//! This is the on-disk contract between the kernel (`kernel-x86_64/src/
//! rebuild.rs`) and the M22b chainstub — both MUST read/write exactly these
//! bytes, which is why the core lives in the shared crate instead of being
//! mirrored (see docs/self-rebuild-chainloader.md §1, §2).
//!
//! On-disk layout (one 512-byte sector, two copies, A then B):
//!
//! ```text
//!   off  size  field
//!   0    4     magic "SRBL"
//!   4    4     format_version (u32 LE): 1 (M22a) | 2 (M22b)
//!   8    8     generation (u64 LE)
//!   16   1     state (STATE_*)
//!   17   1     trial_slot (0 = A, 1 = B)
//!   18   16    trial_tag (zero-padded build tag)
//!   34   8     trial image_len (u64 LE, bytes)
//!   42   32    trial image_sha256
//!   74   (v1) 4     crc32 of b[0..74]
//!   74   (v2) 1     trial_count — the one-boot watchdog (chainloader §1)
//!   75   (v2) 8     other-slot image_len (u64 LE, bytes)
//!   83   (v2) 32    other-slot image_sha256
//!   115  (v2) 4     crc32 of b[0..115]
//!   119/78        zero / unwritten to 512
//! ```
//!
//! v2 is the ONLY writer: every `encode()` emits v2, migrating a v1 record
//! in place on its first rewrite under the usual generation-wins/CRC
//! discipline. v1 records decode with `trial_count = 0`. Unknown format
//! versions decode to `None` — read-only, never "repair" (chainloader §6
//! fixture h: an unversioned record must not be booted off or re-written).

pub const SECTOR: usize = 512;
pub const CHUNK: u64 = 1024 * 1024; // streaming chunk, 1 MiB

// ---------------------------------------------------------------------------
// Fixed LBAs on the SemOS media disk (M22a layout, unchanged). Shared with
// the chainstub so neither code path re-derives the geometry.
// ---------------------------------------------------------------------------

/// SRBL record copies A/B.
pub const SLOT_RECORD_LBA_A: u64 = 8190;
pub const SLOT_RECORD_LBA_B: u64 = 8191;
/// Slot A image region base (128 MiB).
pub const SLOT_A_BASE: u64 = 262144;
/// Slot B image region base (128 MiB).
pub const SLOT_B_BASE: u64 = 524288;
/// One slot's capacity in sectors (128 MiB).
pub const SLOT_CAPACITY_SECTORS: u64 = 262144;
/// Drop zone base: [4B "SRBI"][4B pad][u64 len][16B tag][payload].
pub const DROP_ZONE_LBA: u64 = 786432;
/// Reserved panic/trial-health snapshot length at the persistence-region end.
pub const PANIC_DUMP_SECTORS: u64 = 130;
/// Legacy raw SemOS media size. GPT regions may be larger, but retain this
/// conservative drop-zone bound so both layouts accept the same candidates.
pub const LEGACY_REGION_SECTORS: u64 = 1_048_576;
/// Exclusive drop-zone end; the following sectors are never candidate data.
pub const DROP_ZONE_END_LBA: u64 = LEGACY_REGION_SECTORS - PANIC_DUMP_SECTORS;
/// Maximum payload between the drop-zone header and the panic reserve.
pub const DROP_ZONE_CAPACITY_BYTES: u64 =
    (DROP_ZONE_END_LBA - DROP_ZONE_LBA - 1) * SECTOR as u64;
/// SemFS journal log cap (sectors) — must stay below the drop zone.
pub const JOURNAL_LOG_CAP: u64 = 32768;

// ---------------------------------------------------------------------------
// States (byte values on the wire — never renumbered; add, don't move)
// ---------------------------------------------------------------------------

pub const STATE_EMPTY: u8 = 0;
pub const STATE_STAGED: u8 = 1;
pub const STATE_TRIAL: u8 = 2;
pub const STATE_HEALTHY: u8 = 3;
pub const STATE_PROMOTED: u8 = 4;
pub const STATE_REVERTED: u8 = 5;

pub fn state_name(s: u8) -> &'static str {
    match s {
        STATE_EMPTY => "EMPTY",
        STATE_STAGED => "STAGED",
        STATE_TRIAL => "TRIAL",
        STATE_HEALTHY => "HEALTHY",
        STATE_PROMOTED => "PROMOTED",
        STATE_REVERTED => "REVERTED",
        _ => "?",
    }
}

const SRBL_MAGIC: &[u8; 4] = b"SRBL";
const FORMAT_V1: u32 = 1;
const FORMAT_V2: u32 = 2;

/// Parsed slot record. `trial_count` is 0 for every v1 record.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct SlotRecord {
    pub generation: u64,
    pub state: u8,
    /// Which slot region holds the candidate (0 = A, 1 = B).
    pub trial_slot: u8,
    /// Build tag of the candidate (16 bytes, zero-padded).
    pub trial_tag: [u8; 16],
    /// Candidate image length in bytes (≤ `SLOT_CAPACITY_SECTORS * SECTOR`).
    pub image_len: u64,
    pub image_sha256: [u8; 32],
    /// v2: boots since the trial was armed (kernel increments, chainstub
    /// reads; ≥1 ⇒ auto-revert, the one-boot watchdog).
    pub trial_count: u8,
    /// Descriptor for the non-trial slot, allowing independent LKG validation.
    pub other_image_len: u64,
    pub other_image_sha256: [u8; 32],
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct SlotImage {
    pub len: u64,
    pub sha256: [u8; 32],
}

impl SlotImage {
    pub const fn empty() -> Self {
        SlotImage { len: 0, sha256: [0; 32] }
    }

    pub fn is_valid(&self) -> bool {
        self.len > 0 && self.len <= SLOT_CAPACITY_SECTORS * SECTOR as u64
    }
}

impl SlotRecord {
    /// The "no restart in progress" record — what the kernel seeds and what
    /// a factory-fresh disk's records should decode to.
    pub fn empty() -> Self {
        SlotRecord {
            generation: 0,
            state: STATE_EMPTY,
            trial_slot: 0,
            trial_tag: [0; 16],
            image_len: 0,
            image_sha256: [0; 32],
            trial_count: 0,
            other_image_len: 0,
            other_image_sha256: [0; 32],
        }
    }

    pub fn slot_image(&self, slot: u8) -> Option<SlotImage> {
        if slot > 1 || self.trial_slot > 1 {
            return None;
        }
        if slot == self.trial_slot {
            Some(SlotImage { len: self.image_len, sha256: self.image_sha256 })
        } else {
            Some(SlotImage { len: self.other_image_len, sha256: self.other_image_sha256 })
        }
    }

    /// Encode as format v2 (the only format ever written).
    pub fn encode(&self) -> [u8; SECTOR] {
        let mut b = [0u8; SECTOR];
        b[0..4].copy_from_slice(SRBL_MAGIC);
        b[4..8].copy_from_slice(&FORMAT_V2.to_le_bytes());
        b[8..16].copy_from_slice(&self.generation.to_le_bytes());
        b[16] = self.state;
        b[17] = self.trial_slot;
        b[18..34].copy_from_slice(&self.trial_tag);
        b[34..42].copy_from_slice(&self.image_len.to_le_bytes());
        b[42..74].copy_from_slice(&self.image_sha256);
        b[74] = self.trial_count;
        b[75..83].copy_from_slice(&self.other_image_len.to_le_bytes());
        b[83..115].copy_from_slice(&self.other_image_sha256);
        let c = crate::crc32(&b[0..115]);
        b[115..119].copy_from_slice(&c.to_le_bytes());
        b
    }

    /// Encode as format v1 — test vectors and migration checks only.
    /// Production writes are v2.
    pub fn encode_v1(&self) -> [u8; SECTOR] {
        let mut b = [0u8; SECTOR];
        b[0..4].copy_from_slice(SRBL_MAGIC);
        b[4..8].copy_from_slice(&FORMAT_V1.to_le_bytes());
        b[8..16].copy_from_slice(&self.generation.to_le_bytes());
        b[16] = self.state;
        b[17] = self.trial_slot;
        b[18..34].copy_from_slice(&self.trial_tag);
        b[34..42].copy_from_slice(&self.image_len.to_le_bytes());
        b[42..74].copy_from_slice(&self.image_sha256);
        let c = crate::crc32(&b[0..74]);
        b[74..78].copy_from_slice(&c.to_le_bytes());
        b
    }

    /// Decode one 512-byte copy. `None` on: bad magic, unknown version,
    /// invalid geometry, or CRC mismatch (torn/partial write).
    pub fn decode(b: &[u8; SECTOR]) -> Option<Self> {
        if &b[0..4] != SRBL_MAGIC {
            return None;
        }
        let ver = u32::from_le_bytes(b[4..8].try_into().ok()?);
        let rec = match ver {
            FORMAT_V1 => {
                let stored = u32::from_le_bytes(b[74..78].try_into().ok()?);
                if crate::crc32(&b[0..74]) != stored {
                    return None;
                }
                decode_fields(b, 0, 0, [0; 32])
            }
            FORMAT_V2 => {
                let stored = u32::from_le_bytes(b[115..119].try_into().ok()?);
                if crate::crc32(&b[0..115]) != stored {
                    return None;
                }
                let other_len = u64::from_le_bytes(b[75..83].try_into().ok()?);
                let mut other_hash = [0u8; 32];
                other_hash.copy_from_slice(&b[83..115]);
                decode_fields(b, b[74], other_len, other_hash)
            }
            _ => return None,
        };
        let capacity = SLOT_CAPACITY_SECTORS * SECTOR as u64;
        if rec.trial_slot > 1 || rec.image_len > capacity || rec.other_image_len > capacity {
            return None;
        }
        Some(rec)
    }
}

fn decode_fields(
    b: &[u8; SECTOR],
    trial_count: u8,
    other_image_len: u64,
    other_image_sha256: [u8; 32],
) -> SlotRecord {
    let mut tag = [0u8; 16];
    tag.copy_from_slice(&b[18..34]);
    let mut hash = [0u8; 32];
    hash.copy_from_slice(&b[42..74]);
    SlotRecord {
        generation: u64::from_le_bytes(<[u8; 8]>::try_from(&b[8..16]).unwrap()),
        state: b[16],
        trial_slot: b[17],
        trial_tag: tag,
        image_len: u64::from_le_bytes(<[u8; 8]>::try_from(&b[34..42]).unwrap()),
        image_sha256: hash,
        trial_count,
        other_image_len,
        other_image_sha256,
    }
}

/// Pick the winner between the two on-disk copies: the higher-generation
/// valid copy wins (SemFS pattern). `None` when both are absent/corrupt.
/// On a generation tie (shouldn't happen: copies are written back-to-back
/// with identical content) copy A wins.
pub fn pick_record(a: Option<SlotRecord>, b: Option<SlotRecord>) -> Option<SlotRecord> {
    match (a, b) {
        (Some(x), Some(y)) => Some(if y.generation > x.generation { y } else { x }),
        (Some(x), None) | (None, Some(x)) => Some(x),
        (None, None) => None,
    }
}

/// Per-slot (LBA, base) geometry.
pub fn slot_base(slot: u8) -> u64 {
    if slot == 0 {
        SLOT_A_BASE
    } else {
        SLOT_B_BASE
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample() -> SlotRecord {
        let mut r = SlotRecord::empty();
        r.generation = 7;
        r.state = STATE_TRIAL;
        r.trial_slot = 1;
        r.trial_tag = *b"REBUILD-B\0\0\0\0\0\0\0";
        r.image_len = 123456;
        r.image_sha256 = [9u8; 32];
        r.trial_count = 3;
        r.other_image_len = 654321;
        r.other_image_sha256 = [3u8; 32];
        r
    }

    #[test]
    fn v2_roundtrip() {
        let r = sample();
        let b = r.encode();
        assert_eq!(SlotRecord::decode(&b).unwrap(), r);
    }

    #[test]
    fn v1_decode_gets_zero_trial_count_and_empty_other_slot() {
        let r = sample();
        let mut plain = r;
        plain.trial_count = 0;
        plain.other_image_len = 0;
        plain.other_image_sha256 = [0; 32];
        let b = r.encode_v1();
        assert_eq!(&b[4..8], &FORMAT_V1.to_le_bytes());
        assert_eq!(SlotRecord::decode(&b).unwrap(), plain);
    }

    #[test]
    fn v2_offsets_not_shifted() {
        let mut r = sample();
        r.trial_count = 0;
        let v1 = r.encode_v1();
        let v2 = r.encode();
        assert_eq!(&v1[0..4], &v2[0..4]);
        assert_ne!(&v1[4..8], &v2[4..8]);
        assert_eq!(&v1[8..74], &v2[8..74]);
        assert_eq!(v2[74], 0);
        assert_eq!(&v2[75..83], &r.other_image_len.to_le_bytes());
        assert_eq!(&v2[83..115], &r.other_image_sha256);
        let c = crate::crc32(&v2[0..115]);
        assert_eq!(&v2[115..119], &c.to_le_bytes());
    }

    #[test]
    fn slot_images_are_independent() {
        let r = sample();
        assert_eq!(r.slot_image(1).unwrap().sha256, [9; 32]);
        assert_eq!(r.slot_image(0).unwrap().sha256, [3; 32]);
        assert_eq!(r.slot_image(2), None);
    }

    #[test]
    fn crc_mismatch_is_rejected() {
        let b = sample().encode();
        let mut torn = b;
        torn[74] ^= 0xFF;
        assert_eq!(SlotRecord::decode(&torn), None);
        let mut torn_other = b;
        torn_other[83] ^= 0xFF;
        assert_eq!(SlotRecord::decode(&torn_other), None);
        let mut torn_v1 = sample().encode_v1();
        torn_v1[16] ^= 1;
        assert_eq!(SlotRecord::decode(&torn_v1), None);
    }

    #[test]
    fn invalid_slot_and_lengths_are_rejected() {
        let mut invalid = sample();
        invalid.trial_slot = 2;
        assert_eq!(SlotRecord::decode(&invalid.encode()), None);
        let mut too_long = sample();
        too_long.other_image_len = SLOT_CAPACITY_SECTORS * SECTOR as u64 + 1;
        assert_eq!(SlotRecord::decode(&too_long.encode()), None);
    }

    #[test]
    fn drop_zone_never_overlaps_panic_snapshot() {
        assert_eq!(LEGACY_REGION_SECTORS, 1_048_576);
        assert_eq!(PANIC_DUMP_SECTORS, 130);
        assert_eq!(DROP_ZONE_END_LBA, 1_048_446);
        assert!(DROP_ZONE_LBA < DROP_ZONE_END_LBA);
        assert!(DROP_ZONE_CAPACITY_BYTES < SLOT_CAPACITY_SECTORS * SECTOR as u64);
        assert_eq!(DROP_ZONE_CAPACITY_BYTES % SECTOR as u64, 0);
    }

    #[test]
    fn unknown_version_is_read_only_reject() {
        let mut b = sample().encode();
        b[5] = 3;
        let c = crate::crc32(&b[0..115]);
        b[115..119].copy_from_slice(&c.to_le_bytes());
        assert_eq!(SlotRecord::decode(&b), None);
    }

    #[test]
    fn zeroed_sector_is_not_a_record() {
        let z = [0u8; SECTOR];
        assert_eq!(SlotRecord::decode(&z), None);
    }

    #[test]
    fn higher_generation_wins_on_tie_goes_to_a() {
        let mut lo = sample();
        lo.generation = 2;
        let mut hi = sample();
        hi.generation = 9;
        assert_eq!(pick_record(Some(lo), Some(hi)).unwrap().generation, 9);
        assert_eq!(pick_record(Some(hi), Some(lo)).unwrap().generation, 9);
        assert_eq!(pick_record(Some(lo), Some(lo)).unwrap().generation, 2);
        assert_eq!(pick_record(None, Some(hi)).unwrap().generation, 9);
        assert_eq!(pick_record(None, None), None);
    }

    #[test]
    fn slot_bases() {
        assert_eq!(slot_base(0), SLOT_A_BASE);
        assert_eq!(slot_base(1), SLOT_B_BASE);
    }
}
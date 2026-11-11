//! The M22b boot decision (chainloader doc §1) — the pure half of the
//! chainstub, host-testable with no QEMU and shared by the kernel's
//! `status` printout so both code paths never diverge.
//!
//! The record is the only input; region liveness is an oracle (the caller
//! re-reads + re-hashes — the chainstub at boot, the kernel at test time).
//! Every row fails closed to last-known-good and then to the ESP
//! `kernel-x86_64` file. The chainstub has exactly two legal mutations:
//! stamp a trial attempt before booting it, and revert a consumed trial.
//!
//! Fallback chain is state-dependent on purpose: only a slot that was
//! *booted* before the current selection is a legitimate fallback target.
//! A dead trial slot (REVERTED's inverse) or an un-vouched staged candidate
//! (STAGED's inverse) are NEVER booted by this table, even if their bytes
//! still hash-check — booting them would defeat the health gate / the vouch.

use crate::record::{
    SlotImage, SlotRecord, STATE_EMPTY, STATE_HEALTHY, STATE_PROMOTED, STATE_REVERTED,
    STATE_STAGED, STATE_TRIAL,
};

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum BootSource {
    Slot(u8),
    Esp,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum RecordWrite {
    TrialAttempt(SlotRecord),
    Revert(SlotRecord),
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Decision {
    pub source: BootSource,
    pub persist: Option<RecordWrite>,
    pub why: &'static str,
}

pub trait RegionRead {
    fn region_ready(&mut self, slot: u8, image: SlotImage) -> bool;
}

fn ready(slot: u8, rec: &SlotRecord, regions: &mut dyn RegionRead) -> bool {
    let Some(image) = rec.slot_image(slot) else { return false };
    image.is_valid() && regions.region_ready(slot, image)
}

fn lkg_source(rec: &SlotRecord, regions: &mut dyn RegionRead) -> BootSource {
    if rec.trial_slot <= 1 && ready(1 - rec.trial_slot, rec, regions) {
        BootSource::Slot(1 - rec.trial_slot)
    } else {
        BootSource::Esp
    }
}

/// Fallback after a trial-attempt record write fails. The unwritten trial is
/// never an option: only the independently validated LKG or the ESP is safe.
pub fn fallback_after_trial_stamp_failure(
    rec: &SlotRecord,
    regions: &mut dyn RegionRead,
) -> BootSource {
    lkg_source(rec, regions)
}

pub fn decide(rec: Option<&SlotRecord>, regions: &mut dyn RegionRead) -> Decision {
    let rec = match rec {
        Some(r) => *r,
        None => {
            return Decision {
                source: BootSource::Esp,
                persist: None,
                why: "no SRBL record — ESP kernel file (factory behavior)",
            }
        }
    };
    if rec.trial_slot > 1 {
        return Decision {
            source: BootSource::Esp,
            persist: None,
            why: "invalid slot in record — ESP fallback (record untouched)",
        };
    }

    if rec.state == STATE_TRIAL && rec.trial_count >= 1 {
        let mut r = rec;
        r.state = STATE_REVERTED;
        return Decision {
            source: lkg_source(&r, regions),
            persist: Some(RecordWrite::Revert(r)),
            why: "TRIAL dead (count >= 1) — auto-revert, record -> REVERTED",
        };
    }

    let (preferred, inverse_is_lkg) = match rec.state {
        STATE_TRIAL | STATE_HEALTHY | STATE_PROMOTED => (rec.trial_slot, true),
        STATE_REVERTED => (1 - rec.trial_slot, false),
        STATE_EMPTY | STATE_STAGED => (0, false),
        _ => {
            return Decision {
                source: BootSource::Esp,
                persist: None,
                why: "unknown record state — ESP fallback (record untouched)",
            }
        }
    };

    let (source, persist) = if ready(preferred, &rec, regions) {
        let persist = if rec.state == STATE_TRIAL {
            let mut attempted = rec;
            attempted.trial_count = 1;
            Some(RecordWrite::TrialAttempt(attempted))
        } else {
            None
        };
        (BootSource::Slot(preferred), persist)
    } else if inverse_is_lkg {
        (lkg_source(&rec, regions), None)
    } else {
        (BootSource::Esp, None)
    };
    let why = match (source, rec.state) {
        (BootSource::Slot(s), STATE_TRIAL) if s == rec.trial_slot => {
            "TRIAL (count 0) — stamp attempt and boot the vouched candidate"
        }
        (BootSource::Slot(_), STATE_TRIAL) => "TRIAL slot corrupt — booting last-known-good",
        (BootSource::Slot(s), STATE_HEALTHY) if s == rec.trial_slot => {
            "HEALTHY — awaiting keep/boot-next, booting trial slot"
        }
        (BootSource::Slot(_), STATE_HEALTHY) => {
            "HEALTHY trial slot corrupt — booting last-known-good"
        }
        (BootSource::Slot(s), STATE_PROMOTED) if s == rec.trial_slot => {
            "PROMOTED — slot is last-known-good"
        }
        (BootSource::Slot(_), STATE_PROMOTED) => {
            "PROMOTED slot corrupt — booting previous LKG"
        }
        (BootSource::Slot(_), STATE_REVERTED) => {
            "REVERTED — booting last-known-good (inverse slot)"
        }
        (BootSource::Slot(_), STATE_EMPTY | STATE_STAGED) => {
            "EMPTY/STAGED — booting slot A (initial image)"
        }
        (BootSource::Esp, STATE_TRIAL) => "TRIAL + LKG both corrupt — ESP kernel file",
        (BootSource::Esp, STATE_HEALTHY | STATE_PROMOTED) => {
            "slot regions unreadable — ESP kernel file (cold spare)"
        }
        (BootSource::Esp, STATE_REVERTED) => {
            "LKG unreadable — ESP kernel file (cold spare)"
        }
        (BootSource::Esp, STATE_EMPTY | STATE_STAGED) => {
            "slot A unreadable — ESP kernel file (cold spare)"
        }
        _ => "ESP fallback",
    };
    Decision { source, persist, why }
}

// ---------------------------------------------------------------------------
// Host-side fixture coverage (chainloader doc §6, fixtures a–i) — these are
// the anti-brick file fixtures: pure, no kernel build, no QEMU, CI-runnable.
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;
    use crate::record::slot_base;

    struct Regions {
        ready: [bool; 2],
        seen: [Option<SlotImage>; 2],
    }

    impl Regions {
        fn none() -> Self {
            Regions { ready: [false, false], seen: [None, None] }
        }

        fn only(slot: u8) -> Self {
            let mut r = Regions::none();
            r.ready[slot as usize] = true;
            r
        }
    }

    impl RegionRead for Regions {
        fn region_ready(&mut self, slot: u8, image: SlotImage) -> bool {
            if slot > 1 {
                return false;
            }
            self.seen[slot as usize] = Some(image);
            self.ready[slot as usize]
        }
    }

    fn rec(state: u8, slot: u8, count: u8) -> SlotRecord {
        let mut r = SlotRecord::empty();
        r.state = state;
        r.trial_slot = slot;
        r.trial_count = count;
        r.image_len = 4096;
        r.image_sha256 = [7u8; 32];
        r.other_image_len = 8192;
        r.other_image_sha256 = [3u8; 32];
        r
    }

    #[test]
    fn a_no_record_is_esp() {
        let d = decide(None, &mut Regions::none());
        assert_eq!(d.source, BootSource::Esp);
        assert_eq!(d.persist, None);
    }

    #[test]
    fn b_promoted_a() {
        let d = decide(Some(&rec(STATE_PROMOTED, 0, 9)), &mut Regions::only(0));
        assert_eq!(d.source, BootSource::Slot(0));
        assert_eq!(d.persist, None);
    }

    #[test]
    fn c_promoted_b() {
        let d = decide(Some(&rec(STATE_PROMOTED, 1, 9)), &mut Regions::only(1));
        assert_eq!(d.source, BootSource::Slot(1));
        assert_eq!(d.persist, None);
    }

    #[test]
    fn d_trial_count0_requires_attempt_stamp_before_boot() {
        let r = rec(STATE_TRIAL, 1, 0);
        let d = decide(Some(&r), &mut Regions::only(1));
        assert_eq!(d.source, BootSource::Slot(1));
        match d.persist {
            Some(RecordWrite::TrialAttempt(w)) => {
                assert_eq!(w.state, STATE_TRIAL);
                assert_eq!(w.trial_count, 1);
            }
            other => panic!("wrong mutation: {:?}", other),
        }
    }

    #[test]
    fn e_trial_count1_writes_reverted_boots_inverse() {
        let d = decide(Some(&rec(STATE_TRIAL, 1, 1)), &mut Regions::only(0));
        assert_eq!(d.source, BootSource::Slot(0));
        match d.persist {
            Some(RecordWrite::Revert(w)) => {
                assert_eq!(w.state, STATE_REVERTED);
                assert_eq!(w.trial_slot, 1);
            }
            other => panic!("wrong mutation: {:?}", other),
        }
    }

    #[test]
    fn e2_trial_count1_everything_corrupt_still_reverts_to_esp() {
        let d = decide(Some(&rec(STATE_TRIAL, 1, 2)), &mut Regions::none());
        assert_eq!(d.source, BootSource::Esp);
        assert!(matches!(d.persist, Some(RecordWrite::Revert(_))));
    }

    #[test]
    fn f_corrupt_trial_slot_falls_to_lkg_with_its_own_hash() {
        let mut regions = Regions::only(0);
        let d = decide(Some(&rec(STATE_TRIAL, 1, 0)), &mut regions);
        assert_eq!(d.source, BootSource::Slot(0));
        assert_eq!(d.persist, None);
        assert_eq!(regions.seen[0].unwrap().sha256, [3; 32]);
        assert_eq!(regions.seen[0].unwrap().len, 8192);
    }

    #[test]
    fn g_both_corrupt_is_esp() {
        let d = decide(Some(&rec(STATE_HEALTHY, 0, 1)), &mut Regions::none());
        assert_eq!(d.source, BootSource::Esp);
        assert_eq!(d.persist, None);
    }

    #[test]
    fn watchdog_never_boots_dead_trial_even_if_lkg_is_corrupt() {
        let d = decide(Some(&rec(STATE_TRIAL, 1, 1)), &mut Regions::only(1));
        assert_eq!(d.source, BootSource::Esp);
        assert!(matches!(d.persist, Some(RecordWrite::Revert(_))));
    }

    #[test]
    fn reverted_dead_slot_is_not_booted_even_if_hash_valid() {
        let d = decide(Some(&rec(STATE_REVERTED, 1, 1)), &mut Regions::only(1));
        assert_eq!(d.source, BootSource::Esp);
        assert_eq!(d.persist, None);
    }

    #[test]
    fn promoted_fallback_uses_previous_slots_hash() {
        let mut regions = Regions::only(0);
        let d = decide(Some(&rec(STATE_PROMOTED, 1, 1)), &mut regions);
        assert_eq!(d.source, BootSource::Slot(0));
        assert_eq!(regions.seen[0].unwrap().sha256, [3; 32]);
    }

    #[test]
    fn stamp_write_failure_has_only_lkg_or_esp_fallback() {
        let r = rec(STATE_TRIAL, 1, 0);
        assert_eq!(
            fallback_after_trial_stamp_failure(&r, &mut Regions::only(0)),
            BootSource::Slot(0)
        );
        assert_eq!(
            fallback_after_trial_stamp_failure(&r, &mut Regions::only(1)),
            BootSource::Esp
        );
    }

    #[test]
    fn staged_candidate_needs_the_vouch() {
        let d = decide(Some(&rec(STATE_STAGED, 1, 0)), &mut Regions::only(1));
        assert_eq!(d.source, BootSource::Esp);
        assert_eq!(d.persist, None);
    }

    #[test]
    fn h_unknown_format_reads_as_no_record() {
        let mut b = SlotRecord::empty().encode();
        b[5] = 3;
        let c = crate::crc32(&b[0..115]);
        b[115..119].copy_from_slice(&c.to_le_bytes());
        assert_eq!(SlotRecord::decode(&b), None);
        let d = decide(None, &mut Regions::none());
        assert_eq!(d.source, BootSource::Esp);
    }

    #[test]
    fn i_generation_pick() {
        let lo = rec(STATE_PROMOTED, 0, 0);
        let mut hi = rec(STATE_PROMOTED, 1, 0);
        hi.generation = lo.generation + 5;
        let picked = crate::record::pick_record(Some(lo), Some(hi)).unwrap();
        assert_eq!(picked.generation, hi.generation);
        assert_eq!(picked.trial_slot, 1);
    }

    #[test]
    fn only_trial_attempt_and_revert_writes_exist() {
        for state in [0u8, 1, 2, 3, 4, 5, 127] {
            for count in [0u8, 1, 250] {
                for slot in [0u8, 1] {
                    let r = rec(state, slot, count);
                    let d = decide(Some(&r), &mut Regions::only(slot));
                    match d.persist {
                        Some(RecordWrite::TrialAttempt(w)) => {
                            assert_eq!(state, STATE_TRIAL);
                            assert_eq!(count, 0);
                            assert_eq!(w.trial_count, 1);
                        }
                        Some(RecordWrite::Revert(_)) => {
                            assert_eq!(state, STATE_TRIAL);
                            assert!(count >= 1);
                        }
                        None => assert!(state != STATE_TRIAL || count == 0),
                    }
                }
            }
        }
    }

    #[test]
    fn invalid_slot_fails_closed_without_a_write() {
        let r = rec(STATE_TRIAL, 2, 1);
        let d = decide(Some(&r), &mut Regions::none());
        assert_eq!(d.source, BootSource::Esp);
        assert_eq!(d.persist, None);
    }

    #[test]
    fn empty_images_are_never_ready() {
        let mut r = rec(STATE_PROMOTED, 1, 0);
        r.image_len = 0;
        let d = decide(Some(&r), &mut Regions::only(1));
        assert_eq!(d.source, BootSource::Esp);
    }

    #[test]
    fn slot_geometry_is_disjoint() {
        assert!(slot_base(1) - slot_base(0) >= crate::SLOT_CAPACITY_SECTORS);
    }
}
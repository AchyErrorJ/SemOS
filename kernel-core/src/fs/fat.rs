//! Minimal read-only FAT32 reader — M27 DEMO 80 Stage 2.
//!
//! Just enough to find one file in the root directory by its 8.3 short name and
//! stream its bytes off a [`BlockDevice`]. Used by `flash-sysroot` to pull
//! `sysroot.img` off a FAT-formatted USB stick and copy it onto the SATA disk.
//!
//! Supports both an MBR-partitioned volume (the usual USB layout: one FAT32
//! partition, type 0x0B/0x0C) and a "superfloppy" volume (FAT BPB at LBA 0).
//! Long filenames (LFN) are skipped; matching is on the upper-case 8.3 entry,
//! which is present even for lower-case files that fit 8.3 (e.g. SYSROOT.IMG).

use crate::drivers::traits::BlockDevice;

const SECTOR: usize = 512;
const ATTR_LFN: u8 = 0x0F;
const ATTR_DIRECTORY: u8 = 0x10;
const EOC: u32 = 0x0FFF_FFF8; // end-of-chain marker (>= this = last cluster)

/// Case-insensitive ASCII compare of a reassembled UCS-2 LFN name (terminated
/// by 0x0000, padded with 0xFFFF) against a lower-case ASCII target. ASCII-only.
fn lfn_matches(name: &[u16], len: usize, target_lower: &str) -> bool {
    let t = target_lower.as_bytes();
    let mut ti = 0usize;
    for &c in name.iter().take(len) {
        if c == 0x0000 {
            break;
        }
        if c == 0xFFFF {
            continue;
        }
        if c > 0x7F || ti >= t.len() {
            return false;
        }
        if (c as u8).to_ascii_lowercase() != t[ti] {
            return false;
        }
        ti += 1;
    }
    ti == t.len()
}

/// Why a labeled FAT32 mount failed, for field diagnostics (log flush
/// names the stage over serial). See [`Fat32::mount_labeled_diag`].
pub enum MountLabelError {
    /// No candidate parsed as a FAT32 volume at all.
    NotFat32,
    /// FAT32 volume(s) parsed but none has a volume-label entry.
    NoLabelEntry,
    /// Volume label(s) present but none matches; carries the last one seen.
    LabelMismatch([u8; 11]),
}

pub struct Fat32<'a> {
    dev: &'a dyn BlockDevice,
    spc: u32,        // sectors per cluster
    fat_start: u64,  // LBA of the first FAT
    data_start: u64, // LBA of cluster 2
    root_cluster: u32,
    // One-sector FAT cache so chain walks don't re-read the FAT each hop.
    fat_cache_lba: u64,
    fat_cache: [u8; SECTOR],
}

impl<'a> Fat32<'a> {
    /// Parse the partition table / BPB on `dev` and compute the geometry.
    /// Returns `None` if it isn't a 512-byte-sector FAT32 volume.
    pub fn mount(dev: &'a dyn BlockDevice) -> Option<Fat32<'a>> {
        let mut sec0 = [0u8; SECTOR];
        dev.read_blocks(0, &mut sec0).ok()?;
        if sec0[510] != 0x55 || sec0[511] != 0xAA {
            return None;
        }

        // Superfloppy (BPB at LBA 0) advertises "FAT32   " at offset 82;
        // otherwise treat LBA 0 as an MBR and find the first FAT32 partition.
        let part_lba: u64 = if &sec0[82..90] == b"FAT32   " {
            0
        } else {
            let mut found = None;
            for i in 0..4 {
                let e = 446 + i * 16;
                if sec0[e + 4] == 0x0B || sec0[e + 4] == 0x0C {
                    found = Some(u32::from_le_bytes([
                        sec0[e + 8],
                        sec0[e + 9],
                        sec0[e + 10],
                        sec0[e + 11],
                    ]) as u64);
                    break;
                }
            }
            found?
        };

        // Read the BPB at the partition start.
        Self::from_part(dev, part_lba)
    }

    /// Parse the FAT32 BPB at `part_lba` and compute the geometry.
    /// Returns `None` if it isn't a 512-byte-sector FAT32 volume.
    fn from_part(dev: &'a dyn BlockDevice, part_lba: u64) -> Option<Fat32<'a>> {
        let mut bpb = [0u8; SECTOR];
        dev.read_blocks(part_lba, &mut bpb).ok()?;
        let bps = u16::from_le_bytes([bpb[11], bpb[12]]) as u32;
        let spc = bpb[13] as u32;
        let reserved = u16::from_le_bytes([bpb[14], bpb[15]]) as u32;
        let num_fats = bpb[16] as u32;
        let fat_size = u32::from_le_bytes([bpb[36], bpb[37], bpb[38], bpb[39]]);
        let root_cluster = u32::from_le_bytes([bpb[44], bpb[45], bpb[46], bpb[47]]);
        // We assume 512-byte sectors throughout (BlockDevice reads 512 B blocks).
        if bps as usize != SECTOR || spc == 0 || fat_size == 0 || root_cluster < 2 {
            return None;
        }

        let fat_start = part_lba + reserved as u64;
        let data_start = fat_start + (num_fats as u64) * (fat_size as u64);
        Some(Fat32 {
            dev,
            spc,
            fat_start,
            data_start,
            root_cluster,
            fat_cache_lba: u64::MAX,
            fat_cache: [0u8; SECTOR],
        })
    }

    fn cluster_lba(&self, cluster: u32) -> u64 {
        self.data_start + (cluster as u64 - 2) * self.spc as u64
    }

    /// Follow the FAT to the next cluster after `cluster`. Returns the next
    /// cluster value (>= EOC means end-of-chain), or `None` on read error.
    fn next_cluster(&mut self, cluster: u32) -> Option<u32> {
        let fat_off = cluster as u64 * 4;
        let lba = self.fat_start + fat_off / SECTOR as u64;
        let off = (fat_off % SECTOR as u64) as usize;
        if self.fat_cache_lba != lba {
            self.dev.read_blocks(lba, &mut self.fat_cache).ok()?;
            self.fat_cache_lba = lba;
        }
        Some(
            u32::from_le_bytes([
                self.fat_cache[off],
                self.fat_cache[off + 1],
                self.fat_cache[off + 2],
                self.fat_cache[off + 3],
            ]) & 0x0FFF_FFFF,
        )
    }

    /// Find a file in the root directory, matching EITHER its 11-byte 8.3 short
    /// name (`name83`, upper-case space-padded e.g. `b"SYSROOT IMG"`) OR its
    /// long name (`long_lower`, lower-case e.g. `"sysroot.img"`) reassembled from
    /// preceding LFN entries. The long-name path is insurance for the rare case
    /// where a formatter mangles the 8.3 name (e.g. `SYSROO~1`). Returns
    /// `(first_cluster, size_bytes)`.
    pub fn find_file(&mut self, name83: &[u8; 11], long_lower: &str) -> Option<(u32, u32)> {
        // LFN accumulator (carried across sectors): up to 20 entries × 13 chars.
        let mut lfn: [u16; 260] = [0; 260];
        let mut lfn_max = 0usize; // highest ordinal seen for the current run
        let mut cluster = self.root_cluster;
        loop {
            if cluster < 2 || cluster >= EOC {
                return None;
            }
            let base = self.cluster_lba(cluster);
            for s in 0..self.spc as u64 {
                let mut sec = [0u8; SECTOR];
                self.dev.read_blocks(base + s, &mut sec).ok()?;
                let mut i = 0;
                while i + 32 <= SECTOR {
                    let e = &sec[i..i + 32];
                    let first = e[0];
                    let attr = e[11];
                    if first == 0x00 {
                        return None; // no more entries anywhere
                    }
                    if first == 0xE5 {
                        lfn_max = 0; // deleted: discard any accumulated LFN run
                    } else if attr == ATTR_LFN {
                        // Place this fragment's 13 UCS-2 chars at (ord-1)*13.
                        let ord = (first & 0x1F) as usize;
                        if ord >= 1 && ord <= 20 {
                            let mut put = (ord - 1) * 13;
                            for &(a, b) in &[
                                (1usize, 11usize),
                                (14, 26),
                                (28, 32),
                            ] {
                                let mut p = a;
                                while p < b {
                                    lfn[put] = u16::from_le_bytes([e[p], e[p + 1]]);
                                    put += 1;
                                    p += 2;
                                }
                            }
                            if ord > lfn_max {
                                lfn_max = ord;
                            }
                        }
                    } else if (attr & ATTR_DIRECTORY) == 0 {
                        // Short (file) entry. Match 8.3 or the reassembled long name.
                        let matched = &e[0..11] == &name83[..]
                            || (lfn_max > 0 && lfn_matches(&lfn, lfn_max * 13, long_lower));
                        if matched {
                            let hi = u16::from_le_bytes([e[20], e[21]]) as u32;
                            let lo = u16::from_le_bytes([e[26], e[27]]) as u32;
                            let size = u32::from_le_bytes([e[28], e[29], e[30], e[31]]);
                            return Some(((hi << 16) | lo, size));
                        }
                        lfn_max = 0;
                    } else {
                        lfn_max = 0; // directory entry: not our file
                    }
                    i += 32;
                }
            }
            let nc = self.next_cluster(cluster)?;
            cluster = nc;
        }
    }

    /// Stream the file's first `size` bytes in <=4 KiB chunks into `sink`.
    /// `sink(file_offset, &chunk)` returns false to abort. Returns true on a
    /// complete read.
    pub fn read_file<F: FnMut(u64, &[u8]) -> bool>(
        &mut self,
        first_cluster: u32,
        size: u32,
        mut sink: F,
    ) -> bool {
        let mut cluster = first_cluster;
        let mut remaining = size as u64;
        let mut file_off = 0u64;
        let mut buf = [0u8; 4096]; // 8 sectors per BlockDevice read
        while remaining > 0 {
            if cluster < 2 || cluster >= EOC {
                return false;
            }
            let base = self.cluster_lba(cluster);
            let mut sec_in_cluster = 0u64;
            while sec_in_cluster < self.spc as u64 && remaining > 0 {
                let avail_sectors = (self.spc as u64 - sec_in_cluster).min((buf.len() / SECTOR) as u64);
                let want = (avail_sectors * SECTOR as u64).min(remaining) as usize;
                let read_sectors = want.div_ceil(SECTOR);
                if self
                    .dev
                    .read_blocks(base + sec_in_cluster, &mut buf[..read_sectors * SECTOR])
                    .is_err()
                {
                    return false;
                }
                if !sink(file_off, &buf[..want]) {
                    return false;
                }
                file_off += want as u64;
                remaining -= want as u64;
                sec_in_cluster += read_sectors as u64;
            }
            if remaining == 0 {
                break;
            }
            match self.next_cluster(cluster) {
                Some(nc) => cluster = nc,
                None => return false,
            }
        }
        true
    }

    /// Mount the volume whose root-directory volume label (attr 0x08 entry,
    /// e.g. `b"SEMOS_LOG  "`) matches `want_label` — case-insensitive ASCII.
    /// Scans, in order: superfloppy at LBA 0, MBR partitions (any nonzero
    /// type except the 0xEE GPT protective entry), then every GPT partition
    /// regardless of type GUID (the log partition may carry any type).
    /// Returns the first match, or None.
    pub fn mount_labeled(dev: &'a dyn BlockDevice, want_label: &[u8; 11]) -> Option<Fat32<'a>> {
        Self::mount_labeled_diag(dev, want_label).ok()
    }

    /// GPT-walk variant of [`Self::mount_labeled`] that reports WHY no
    /// labeled volume matched, for field diagnostics. Tries every FAT32
    /// candidate (superfloppy, MBR partitions, GPT partitions — disks like
    /// the T540's carry several FAT-capable partitions, e.g. the ESP and
    /// SEMOS_LOG); Ok on the first label match.
    pub fn mount_labeled_diag(
        dev: &'a dyn BlockDevice,
        want_label: &[u8; 11],
    ) -> Result<Fat32<'a>, MountLabelError> {
        let mut sec0 = [0u8; SECTOR];
        if dev.read_blocks(0, &mut sec0).is_err() {
            return Err(MountLabelError::NotFat32);
        }
        if sec0[510] != 0x55 || sec0[511] != 0xAA {
            return Err(MountLabelError::NotFat32);
        }

        let mut part_lbas: [Option<u64>; 132] = [None; 132];
        let mut n = 0usize;
        if &sec0[82..90] == b"FAT32   " {
            part_lbas[n] = Some(0);
            n += 1;
        }
        let mut gpt = false;
        for i in 0..4 {
            let e = 446 + i * 16;
            let ty = sec0[e + 4];
            if ty == 0xEE {
                gpt = true;
                continue;
            }
            if ty != 0 && n < part_lbas.len() {
                part_lbas[n] = Some(u32::from_le_bytes([
                    sec0[e + 8],
                    sec0[e + 9],
                    sec0[e + 10],
                    sec0[e + 11],
                ]) as u64);
                n += 1;
            }
        }
        if gpt {
            // GPT header at LBA 1; entries may be larger than one sector.
            let mut hdr = [0u8; SECTOR];
            if dev.read_blocks(1, &mut hdr).is_ok() && &hdr[0..8] == b"EFI PART" {
                let entries_lba = u64::from_le_bytes(hdr[72..80].try_into().unwrap());
                let count = u32::from_le_bytes(hdr[80..84].try_into().unwrap()).min(128);
                let entsz = u32::from_le_bytes(hdr[84..88].try_into().unwrap()) as usize;
                if entsz >= 128 && entsz <= 4096 && entsz % 128 == 0 {
                    let mut i = 0u32;
                    while i < count && n < part_lbas.len() {
                        let entry_byte = entries_lba
                            .saturating_mul(SECTOR as u64)
                            .saturating_add((i as u64).saturating_mul(entsz as u64));
                        let first_lba = entry_byte / SECTOR as u64;
                        let offset = (entry_byte % SECTOR as u64) as usize;
                        let last_byte = entry_byte.saturating_add(entsz as u64);
                        let sectors_per_block = if dev.block_size() >= SECTOR {
                            dev.block_size() / SECTOR
                        } else {
                            return Err(MountLabelError::NotFat32);
                        };
                        let last_block = last_byte / dev.block_size() as u64;
                        if last_block >= dev.block_count() {
                            return Err(MountLabelError::NotFat32);
                        }
                        let mut ent = [0u8; 4096];
                        let first_len = (SECTOR - offset).min(entsz);
                        let mut sec = [0u8; SECTOR];
                        if dev.read_blocks(first_lba, &mut sec).is_err() {
                            return Err(MountLabelError::NotFat32);
                        }
                        ent[..first_len].copy_from_slice(&sec[offset..offset + first_len]);
                        if first_len < entsz {
                            let mut sec = [0u8; SECTOR];
                            if dev.read_blocks(first_lba + 1, &mut sec).is_err() {
                                return Err(MountLabelError::NotFat32);
                            }
                            let second_len = entsz - first_len;
                            ent[first_len..first_len + second_len]
                                .copy_from_slice(&sec[..second_len]);
                        }
                        if ent[0..16].iter().any(|&b| b != 0) {
                            part_lbas[n] = Some(u64::from_le_bytes(
                                ent[32..40].try_into().unwrap(),
                            ));
                            n += 1;
                        }
                        i += 1;
                    }
                }
            }
        }

        let mut any_fat = false;
        let mut last_label: Option<[u8; 11]> = None;
        for cand in part_lbas.iter().take(n).flatten() {
            if let Some(mut fat) = Self::from_part(dev, *cand) {
                any_fat = true;
                match fat.volume_label() {
                    Some(l) => {
                        if label_eq(&l, want_label) {
                            return Ok(fat);
                        }
                        last_label = Some(l);
                    }
                    None => {}
                }
            }
        }
        if !any_fat {
            return Err(MountLabelError::NotFat32);
        }
        match last_label {
            Some(l) => Err(MountLabelError::LabelMismatch(l)),
            None => Err(MountLabelError::NoLabelEntry),
        }
    }

    /// Read the volume label (the attr 0x08 entry in the root directory).
    /// Returns the raw 11-byte name, trailing spaces included.
    pub fn volume_label(&mut self) -> Option<[u8; 11]> {
        let mut cluster = self.root_cluster;
        loop {
            if cluster < 2 || cluster >= EOC {
                return None;
            }
            let base = self.cluster_lba(cluster);
            for s in 0..self.spc as u64 {
                let mut sec = [0u8; SECTOR];
                self.dev.read_blocks(base + s, &mut sec).ok()?;
                let mut i = 0;
                while i + 32 <= SECTOR {
                    let e = &sec[i..i + 32];
                    if e[0] == 0x00 {
                        return None; // end of directory
                    }
                    if e[0] != 0xE5 && e[11] == 0x08 {
                        return Some(e[0..11].try_into().ok()?);
                    }
                    i += 32;
                }
            }
            cluster = self.next_cluster(cluster)?;
        }
    }

    /// Overwrite `data` at byte offset `file_off` inside an already-allocated
    /// file's cluster chain. Partial edge sectors are read-modify-written so
    /// neighboring content survives. No FAT or directory updates — the file
    /// must already span the whole range. Returns false on any IO error or
    /// if the range runs past the end of the chain.
    pub fn write_at(&mut self, first_cluster: u32, file_off: u64, data: &[u8]) -> bool {
        let cluster_bytes = self.spc as u64 * SECTOR as u64;
        let mut cluster = first_cluster;
        for _ in 0..(file_off / cluster_bytes) {
            cluster = match self.next_cluster(cluster) {
                Some(c) if c >= 2 && c < EOC => c,
                _ => return false,
            };
        }
        let mut pos = file_off % cluster_bytes;
        let mut off = 0usize;
        let mut sec = [0u8; SECTOR];
        while off < data.len() {
            if cluster < 2 || cluster >= EOC {
                return false;
            }
            let base = self.cluster_lba(cluster);
            while pos < cluster_bytes && off < data.len() {
                let lba = base + pos / SECTOR as u64;
                let soff = (pos % SECTOR as u64) as usize;
                let take = (SECTOR - soff).min(data.len() - off);
                let ok = if soff == 0 && take == SECTOR {
                    self.dev.write_blocks(lba, &data[off..off + SECTOR]).is_ok()
                } else {
                    sec = [0u8; SECTOR];
                    self.dev.read_blocks(lba, &mut sec).is_ok()
                        && {
                            sec[soff..soff + take].copy_from_slice(&data[off..off + take]);
                            self.dev.write_blocks(lba, &sec).is_ok()
                        }
                };
                if !ok {
                    return false;
                }
                off += take;
                pos += take as u64;
            }
            if off == data.len() {
                break;
            }
            pos = 0;
            cluster = match self.next_cluster(cluster) {
                Some(c) => c,
                None => return false,
            };
        }
        let _ = self.dev.flush();
        true
    }
}

/// Case-insensitive ASCII compare of an 11-byte volume label (trailing
/// spaces stripped on both sides, so `"SEMOS_LOG  "` matches `"SEMOS_LOG"`).
fn label_eq(got: &[u8; 11], want: &[u8; 11]) -> bool {
    fn trimmed(l: &[u8; 11]) -> &[u8] {
        let mut end = 11;
        while end > 0 && l[end - 1] == b' ' {
            end -= 1;
        }
        &l[..end]
    }
    let (g, w) = (trimmed(got), trimmed(want));
    g.len() == w.len()
        && g.iter()
            .zip(w.iter())
            .all(|(a, b)| a.to_ascii_uppercase() == b.to_ascii_uppercase())
}

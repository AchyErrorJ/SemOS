use core::slice;
use semos_srbl::{
    pick_record, slot_base, RegionRead, Sha256, SlotImage, SlotRecord, DROP_ZONE_LBA, SECTOR,
    SLOT_RECORD_LBA_A, SLOT_RECORD_LBA_B,
};
use uefi::{
    prelude::{Boot, Handle, SystemTable},
    proto::media::block::BlockIO,
    table::boot::{
        AllocateType, MemoryType, OpenProtocolAttributes, OpenProtocolParams, ScopedProtocol,
        SearchType,
    },
};

pub enum ScanResult<'a> {
    NoRecord,
    Found(Media<'a>, SlotRecord),
    Ambiguous,
}

pub struct Media<'a> {
    block: ScopedProtocol<'a, BlockIO>,
    media_id: u32,
    block_size: usize,
    base_lba: u64,
    region_blocks: u64,
}

pub fn scan<'a>(
    image: Handle,
    st: &'a SystemTable<Boot>,
    scratch: &mut [u8],
) -> ScanResult<'a> {
    let handles = match st
        .boot_services()
        .locate_handle_buffer(SearchType::from_proto::<BlockIO>())
    {
        Ok(h) => h,
        Err(_) => return ScanResult::NoRecord,
    };
    let mut found = None;
    for &handle in handles.iter() {
        let opened = unsafe {
            st.boot_services().open_protocol::<BlockIO>(
                OpenProtocolParams {
                    handle,
                    agent: image,
                    controller: None,
                },
                OpenProtocolAttributes::GetProtocol,
            )
        };
        let Ok(block) = opened else { continue };
        let (media_id, block_size, region_blocks) = {
            let media = block.media();
            (
                media.media_id(),
                media.block_size() as usize,
                media.last_block().saturating_add(1),
            )
        };
        if !block.media().is_media_present()
            || block.media().is_logical_partition()
            || block_size < SECTOR
            || !block_size.is_power_of_two()
            || block_size > scratch.len()
        {
            continue;
        }
        let mut media = Media {
            block,
            media_id,
            block_size,
            base_lba: 0,
            region_blocks,
        };
        if let Some(record) = media.load_record_from_state(scratch) {
            if found.is_some() {
                return ScanResult::Ambiguous;
            }
            found = Some((media, record));
        }
    }
    match found {
        Some((media, record)) => ScanResult::Found(media, record),
        None => ScanResult::NoRecord,
    }
}

impl<'a> Media<'a> {
    fn load_record_from_state(&mut self, scratch: &mut [u8]) -> Option<SlotRecord> {
        let whole_blocks = self.region_blocks;
        if let Some((first, blocks)) = self.find_state_partition(scratch) {
            self.base_lba = first;
            self.region_blocks = blocks;
            if let Some(record) = self.load_record(scratch) {
                return Some(record);
            }
        }
        self.base_lba = 0;
        self.region_blocks = whole_blocks;
        self.load_record(scratch)
    }

    fn find_state_partition(&self, scratch: &mut [u8]) -> Option<(u64, u64)> {
        let mut header = [0u8; SECTOR];
        self.read_small(SECTOR as u64, &mut header, scratch).ok()?;
        if &header[..8] != b"EFI PART" {
            return None;
        }
        let entries_lba = u64::from_le_bytes(header[72..80].try_into().ok()?);
        let num_entries = u32::from_le_bytes(header[80..84].try_into().ok()?) as usize;
        let entry_size = u32::from_le_bytes(header[84..88].try_into().ok()?) as usize;
        if entries_lba < 2
            || entries_lba >= self.region_blocks
            || num_entries == 0
            || entry_size < 128
            || entry_size > SECTOR
            || entry_size % 128 != 0
        {
            return None;
        }
        let per_sector = SECTOR / entry_size;
        let mut scanned = 0usize;
        let mut lba = entries_lba;
        let mut sector = [0u8; SECTOR];
        while scanned < num_entries {
            self.read_small(lba * SECTOR as u64, &mut sector, scratch).ok()?;
            for index in 0..per_sector {
                if scanned >= num_entries {
                    break;
                }
                scanned += 1;
                let start = index * entry_size;
                let entry = &sector[start..start + entry_size];
                if entry[..16].iter().all(|&byte| byte == 0)
                    || !state_name_matches(&entry[56..128])
                {
                    continue;
                }
                let first = u64::from_le_bytes(entry[32..40].try_into().ok()?);
                let last = u64::from_le_bytes(entry[40..48].try_into().ok()?);
                if first < 2 || last < first || last >= self.region_blocks {
                    return None;
                }
                return Some((first, last - first + 1));
            }
            lba = lba.checked_add(1)?;
            if lba >= self.region_blocks {
                return None;
            }
        }
        None
    }

    fn absolute_offset(&self, relative: u64, len: u64) -> Result<u64, ()> {
        let region_bytes = self.region_blocks.checked_mul(SECTOR as u64).ok_or(())?;
        if relative > region_bytes || len > region_bytes - relative {
            return Err(());
        }
        self.base_lba
            .checked_mul(SECTOR as u64)
            .and_then(|base| base.checked_add(relative))
            .ok_or(())
    }

    fn load_record(&self, scratch: &mut [u8]) -> Option<SlotRecord> {
        pick_record(
            self.read_record_copy(SLOT_RECORD_LBA_A, scratch),
            self.read_record_copy(SLOT_RECORD_LBA_B, scratch),
        )
    }

    fn read_record_copy(&self, lba: u64, scratch: &mut [u8]) -> Option<SlotRecord> {
        let mut sector = [0u8; SECTOR];
        self.read_small(lba * SECTOR as u64, &mut sector, scratch)
            .ok()?;
        SlotRecord::decode(&sector)
    }

    fn read_small(
        &self,
        offset: u64,
        out: &mut [u8],
        scratch: &mut [u8],
    ) -> Result<(), ()> {
        let offset = self.absolute_offset(offset, out.len() as u64)?;
        let bs = self.block_size as u64;
        let start = offset / bs * bs;
        let end = align_up(offset.checked_add(out.len() as u64).ok_or(())?, bs);
        let span = usize::try_from(end - start).map_err(|_| ())?;
        if span > scratch.len() {
            return Err(());
        }
        self.block
            .read_blocks(self.media_id, start / bs, &mut scratch[..span])
            .map_err(|_| ())?;
        let within = (offset - start) as usize;
        out.copy_from_slice(&scratch[within..within + out.len()]);
        Ok(())
    }

    pub fn store_record(&mut self, record: &SlotRecord, scratch: &mut [u8]) -> bool {
        let mut next = *record;
        next.generation = next.generation.wrapping_add(1);
        let sector = next.encode();
        for lba in [SLOT_RECORD_LBA_A, SLOT_RECORD_LBA_B] {
            let offset = match self.absolute_offset(lba * SECTOR as u64, SECTOR as u64) {
                Ok(offset) => offset,
                Err(()) => return false,
            };
            let bs = self.block_size as u64;
            let media_lba = offset / bs;
            let within = (offset % bs) as usize;
            if self
                .block
                .read_blocks(self.media_id, media_lba, &mut scratch[..self.block_size])
                .is_err()
            {
                return false;
            }
            scratch[within..within + SECTOR].copy_from_slice(&sector);
            if self
                .block
                .write_blocks(self.media_id, media_lba, &scratch[..self.block_size])
                .is_err()
            {
                return false;
            }
        }
        self.block.flush_blocks().is_ok()
    }

    fn hash_region(&self, slot: u8, image: SlotImage, scratch: &mut [u8]) -> Option<[u8; 32]> {
        if !image.is_valid() || scratch.len() < self.block_size {
            return None;
        }
        let offset = self.absolute_offset(slot_base(slot) * SECTOR as u64, image.len).ok()?;
        let bs = self.block_size as u64;
        let capacity = align_down(scratch.len() as u64, bs).max(bs);
        let mut hasher = Sha256::new();
        let mut done = 0u64;
        while done < image.len {
            let remaining = image.len - done;
            let logical = remaining.min(capacity) as usize;
            let transfer = usize::try_from(align_up(logical as u64, bs)).ok()?;
            if transfer > scratch.len() {
                return None;
            }
            let media_lba = (offset + done) / bs;
            if self
                .block
                .read_blocks(self.media_id, media_lba, &mut scratch[..transfer])
                .is_err()
            {
                return None;
            }
            if done == 0 && scratch.get(0..4)? != b"\x7fELF" {
                return None;
            }
            hasher.update(&scratch[..logical]);
            done += logical as u64;
        }
        Some(hasher.finalize())
    }

    pub fn load_region(
        &self,
        st: &SystemTable<Boot>,
        slot: u8,
        image: SlotImage,
        scratch: &mut [u8],
    ) -> Option<&'static mut [u8]> {
        if !image.is_valid() {
            return None;
        }
        let offset = self.absolute_offset(slot_base(slot) * SECTOR as u64, image.len).ok()?;
        let bs = self.block_size as u64;
        let pages = usize::try_from(image.len).ok()?.div_ceil(4096);
        let ptr = st
            .boot_services()
            .allocate_pages(AllocateType::AnyPages, MemoryType::LOADER_DATA, pages)
            .ok()? as *mut u8;
        let bytes = unsafe { slice::from_raw_parts_mut(ptr, image.len as usize) };
        let capacity = align_down(scratch.len() as u64, bs).max(bs);
        let mut done = 0u64;
        while done < image.len {
            let logical = (image.len - done).min(capacity) as usize;
            let transfer = usize::try_from(align_up(logical as u64, bs)).ok()?;
            if transfer > scratch.len() {
                return None;
            }
            let media_lba = (offset + done) / bs;
            self.block
                .read_blocks(self.media_id, media_lba, &mut scratch[..transfer])
                .ok()?;
            let start = usize::try_from(done).ok()?;
            bytes[start..start + logical].copy_from_slice(&scratch[..logical]);
            done += logical as u64;
        }
        Some(bytes)
    }
}

pub struct Regions<'m, 's, 'p> {
    pub media: &'m Media<'p>,
    pub scratch: &'s mut [u8],
}

impl RegionRead for Regions<'_, '_, '_> {
    fn region_ready(&mut self, slot: u8, image: SlotImage) -> bool {
        self.media
            .hash_region(slot, image, self.scratch)
            .is_some_and(|hash| hash == image.sha256)
    }
}

fn state_name_matches(raw: &[u8]) -> bool {
    const TARGET: &str = "SEMOS_STATE";
    let mut expected = TARGET.bytes();
    let mut encoded = raw.chunks_exact(2);
    loop {
        match (encoded.next(), expected.next()) {
            (Some(pair), Some(byte)) => {
                if u16::from_le_bytes([pair[0], pair[1]]) != byte as u16 {
                    return false;
                }
            }
            (Some(pair), None) => {
                if pair != [0, 0] {
                    return false;
                }
            }
            (None, Some(_)) => return false,
            (None, None) => return true,
        }
    }
}

const fn align_up(value: u64, alignment: u64) -> u64 {
    (value + alignment - 1) / alignment * alignment
}

const fn align_down(value: u64, alignment: u64) -> u64 {
    value / alignment * alignment
}

const _: () = assert!(DROP_ZONE_LBA > SLOT_RECORD_LBA_B);

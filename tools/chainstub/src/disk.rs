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
        let (media_id, block_size) = {
            let media = block.media();
            (media.media_id(), media.block_size() as usize)
        };
        if !block.media().is_media_present()
            || block_size < SECTOR
            || !block_size.is_power_of_two()
            || block_size > scratch.len()
        {
            continue;
        }
        let media = Media {
            block,
            media_id,
            block_size,
        };
        if let Some(record) = media.load_record(scratch) {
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
        let bs = self.block_size as u64;
        let start = offset / bs * bs;
        let end = align_up(offset + out.len() as u64, bs);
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
            let offset = lba * SECTOR as u64;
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
        let offset = slot_base(slot) * SECTOR as u64;
        if offset % self.block_size as u64 != 0 {
            return None;
        }
        let bs = self.block_size as u64;
        let mut hasher = Sha256::new();
        let mut done = 0u64;
        while done < image.len {
            let remaining = image.len - done;
            let transfer = align_up(remaining, bs).min(scratch.len() as u64) as usize;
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
            let logical = remaining.min(transfer as u64) as usize;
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
    ) -> Option<&'static mut [u8]> {
        if !image.is_valid() {
            return None;
        }
        let offset = slot_base(slot) * SECTOR as u64;
        let bs = self.block_size as u64;
        if offset % bs != 0 {
            return None;
        }
        let padded = usize::try_from(align_up(image.len, bs)).ok()?;
        let pages = (padded + 4095) / 4096;
        let ptr = st
            .boot_services()
            .allocate_pages(AllocateType::AnyPages, MemoryType::LOADER_DATA, pages)
            .ok()? as *mut u8;
        let bytes = unsafe { slice::from_raw_parts_mut(ptr, padded) };
        self.block
            .read_blocks(self.media_id, offset / bs, bytes)
            .ok()?;
        Some(&mut bytes[..image.len as usize])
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

const fn align_up(value: u64, alignment: u64) -> u64 {
    (value + alignment - 1) / alignment * alignment
}

const _: () = assert!(DROP_ZONE_LBA > SLOT_RECORD_LBA_B);

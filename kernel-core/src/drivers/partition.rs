//! Bounded GPT partition views for raw SemOS storage regions.

use super::traits::{BlockDevice, DriverError, DriverResult};

const SECTOR: usize = 512;
pub const SEMOS_STATE_PART_NAME: &str = "SEMOS_STATE";

/// Read the GPT header sector for diagnostics. This is public only for the
/// x86 kernel's boot-time state-disk probe.
pub fn read_gpt_header(
    dev: &dyn BlockDevice,
    out: &mut [u8; SECTOR],
) -> DriverResult<()> {
    let sectors_per_block = sectors_per_parent_block(dev).ok_or(DriverError::InvalidParameter)?;
    if dev.block_count().checked_mul(sectors_per_block).unwrap_or(0) < 2 {
        return Err(DriverError::OutOfBounds);
    }
    read_sector(dev, 1, out).ok_or(DriverError::IoError)
}

/// The maximum block size supported by the bounded GPT implementation.
const MAX_BLOCK_SIZE: usize = 4096;

pub fn find_named_partition(
    dev: &dyn BlockDevice,
    target: &str,
) -> Option<(u64, u64)> {
    let sectors_per_block = sectors_per_parent_block(dev)?;
    let total_sectors = dev.block_count().checked_mul(sectors_per_block)?;
    if total_sectors < 2 {
        return None;
    }
    let mut header = [0u8; SECTOR];
    read_sector(dev, 1, &mut header)?;
    if &header[..8] != b"EFI PART" {
        return None;
    }
    let entries_lba = u64::from_le_bytes(header[72..80].try_into().ok()?);
    let num_entries = u32::from_le_bytes(header[80..84].try_into().ok()?) as usize;
    let entry_size = u32::from_le_bytes(header[84..88].try_into().ok()?) as usize;
    if entries_lba < 2
        || entries_lba >= total_sectors
        || num_entries == 0
        || entry_size < 128
        || entry_size > MAX_BLOCK_SIZE
        || entry_size % 128 != 0
    {
        return None;
    }

    let mut scanned = 0usize;
    let entries_span = (num_entries as u64)
        .checked_mul(entry_size as u64)?
        .checked_add(entries_lba.checked_mul(SECTOR as u64)?)?;
    if entries_span > total_sectors.checked_mul(SECTOR as u64)? {
        return None;
    }
    while scanned < num_entries {
        let entry_start = entries_lba
            .checked_mul(SECTOR as u64)?
            .checked_add((scanned * entry_size) as u64)?;
        let entry_sector = entry_start / SECTOR as u64;
        let entry_offset = entry_start % SECTOR as u64;
        let mut entry = [0u8; MAX_BLOCK_SIZE];
        read_entry(dev, entry_sector, entry_offset, entry_size, &mut entry)?;
        scanned += 1;
        if entry[..16].iter().all(|&byte| byte == 0)
            || !name_matches(&entry[56..128], target)
        {
            continue;
        }
        let first = u64::from_le_bytes(entry[32..40].try_into().ok()?);
        let last = u64::from_le_bytes(entry[40..48].try_into().ok()?);
        if first < 2 || last < first || last >= total_sectors {
            return None;
        }
        return Some((first, last - first + 1));
    }
    None
}

fn read_entry(
    dev: &dyn BlockDevice,
    sector: u64,
    offset: u64,
    entry_size: usize,
    out: &mut [u8; MAX_BLOCK_SIZE],
) -> Option<()> {
    let mut first = [0u8; SECTOR];
    read_sector(dev, sector, &mut first)?;
    let first_len = (SECTOR - offset as usize).min(entry_size);
    out[..first_len].copy_from_slice(&first[offset as usize..offset as usize + first_len]);
    if first_len < entry_size {
        let mut written = first_len;
        let mut next = sector.checked_add(1)?;
        while written < entry_size {
            let mut sector_bytes = [0u8; SECTOR];
            read_sector(dev, next, &mut sector_bytes)?;
            let length = (entry_size - written).min(SECTOR);
            out[written..written + length].copy_from_slice(&sector_bytes[..length]);
            written += length;
            next = next.checked_add(1)?;
        }
    }
    Some(())
}

fn sectors_per_parent_block(dev: &dyn BlockDevice) -> Option<u64> {
    let block_size = dev.block_size();
    if block_size < SECTOR
        || block_size > MAX_BLOCK_SIZE
        || block_size % SECTOR != 0
    {
        return None;
    }
    Some((block_size / SECTOR) as u64)
}

fn sector_byte(dev: &dyn BlockDevice, lba: u64) -> Option<(u64, usize)> {
    let block_size = dev.block_size();
    let byte = lba.checked_mul(SECTOR as u64)?;
    Some((byte / block_size as u64, (byte % block_size as u64) as usize))
}

fn read_sector(dev: &dyn BlockDevice, lba: u64, out: &mut [u8; SECTOR]) -> Option<()> {
    let (first_block, offset) = sector_byte(dev, lba)?;
    if offset + SECTOR <= dev.block_size() {
        let mut block = [0u8; MAX_BLOCK_SIZE];
        dev.read_blocks(first_block, &mut block[..dev.block_size()]).ok()?;
        out.copy_from_slice(&block[offset..offset + SECTOR]);
        return Some(());
    }

    let first_len = dev.block_size() - offset;
    let mut block = [0u8; MAX_BLOCK_SIZE];
    dev.read_blocks(first_block, &mut block[..dev.block_size()]).ok()?;
    out[..first_len].copy_from_slice(&block[offset..]);
    dev.read_blocks(first_block + 1, &mut block[..dev.block_size()]).ok()?;
    out[first_len..].copy_from_slice(&block[..SECTOR - first_len]);
    Some(())
}

fn name_matches(raw: &[u8], target: &str) -> bool {
    let mut expected = target.bytes();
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

pub struct PartitionBlock {
    parent: &'static dyn BlockDevice,
    first_lba: u64,
    blocks: u64,
}

impl PartitionBlock {
    pub fn new(parent: &'static dyn BlockDevice, first_lba: u64, blocks: u64) -> Option<Self> {
        let sectors_per_block = sectors_per_parent_block(parent)?;
        let total_sectors = parent.block_count().checked_mul(sectors_per_block)?;
        if blocks == 0 || first_lba.checked_add(blocks)? > total_sectors
        {
            return None;
        }
        Some(Self { parent, first_lba, blocks })
    }

    pub fn first_lba(&self) -> u64 {
        self.first_lba
    }

    fn absolute(&self, block: u64, byte_len: usize) -> DriverResult<(u64, usize)> {
        if byte_len % SECTOR != 0 {
            return Err(DriverError::InvalidParameter);
        }
        let blocks = (byte_len / SECTOR) as u64;
        if block > self.blocks || blocks > self.blocks - block {
            return Err(DriverError::OutOfBounds);
        }
        self.first_lba
            .checked_add(block)
            .and_then(|lba| lba.checked_mul(SECTOR as u64))
            .map(|byte| (byte / self.parent.block_size() as u64, (byte % self.parent.block_size() as u64) as usize))
            .ok_or(DriverError::OutOfBounds)
    }
}

impl BlockDevice for PartitionBlock {
    fn read_blocks(&self, block: u64, buf: &mut [u8]) -> DriverResult<()> {
        let (first_block, offset) = self.absolute(block, buf.len())?;
        read_extent(self.parent, first_block, offset, buf)
    }

    fn write_blocks(&self, block: u64, buf: &[u8]) -> DriverResult<()> {
        let (first_block, offset) = self.absolute(block, buf.len())?;
        write_extent(self.parent, first_block, offset, buf)
    }

    fn flush(&self) -> DriverResult<()> {
        self.parent.flush()
    }

    fn block_size(&self) -> usize {
        SECTOR
    }

    fn block_count(&self) -> u64 {
        self.blocks
    }

    fn is_read_only(&self) -> bool {
        self.parent.is_read_only()
    }

    fn name(&self) -> &'static str {
        "semos-state0"
    }
}

fn read_extent(
    parent: &dyn BlockDevice,
    first_block: u64,
    offset: usize,
    bytes: &mut [u8],
) -> DriverResult<()> {
    let block_size = parent.block_size();
    if offset > 0 {
        check_block(parent, first_block)?;
        let len = (block_size - offset).min(bytes.len());
        let mut block = [0u8; MAX_BLOCK_SIZE];
        parent.read_blocks(first_block, &mut block[..block_size])?;
        bytes[..len].copy_from_slice(&block[offset..offset + len]);
        if len == bytes.len() {
            return Ok(());
        }
        return read_extent(parent, first_block + 1, 0, &mut bytes[len..]);
    }

    let mut block = first_block;
    let mut done = 0;
    while done < bytes.len() {
        let len = block_size.min(bytes.len() - done);
        let mut scratch = [0u8; MAX_BLOCK_SIZE];
        check_block(parent, block)?;
        parent.read_blocks(block, &mut scratch[..block_size])?;
        bytes[done..done + len].copy_from_slice(&scratch[..len]);
        done += len;
        block += 1;
    }
    Ok(())
}

fn write_extent(
    parent: &dyn BlockDevice,
    first_block: u64,
    offset: usize,
    bytes: &[u8],
) -> DriverResult<()> {
    let block_size = parent.block_size();
    if offset > 0 {
        check_block(parent, first_block)?;
        let len = (block_size - offset).min(bytes.len());
        let mut block = [0u8; MAX_BLOCK_SIZE];
        parent.read_blocks(first_block, &mut block[..block_size])?;
        block[offset..offset + len].copy_from_slice(&bytes[..len]);
        parent.write_blocks(first_block, &block[..block_size])?;
        if len == bytes.len() {
            return Ok(());
        }
        return write_extent(parent, first_block + 1, 0, &bytes[len..]);
    }

    let mut block = first_block;
    let mut done = 0;
    while done < bytes.len() {
        let remaining = bytes.len() - done;
        let len = block_size.min(remaining);
        check_block(parent, block)?;
        if remaining < block_size {
            let mut scratch = [0u8; MAX_BLOCK_SIZE];
            parent.read_blocks(block, &mut scratch[..block_size])?;
            scratch[..len].copy_from_slice(&bytes[done..done + len]);
            parent.write_blocks(block, &scratch[..block_size])?;
        } else {
            parent.write_blocks(block, &bytes[done..done + len])?;
        }
        done += len;
        block += 1;
    }
    Ok(())
}

fn check_block(parent: &dyn BlockDevice, block: u64) -> DriverResult<()> {
    if block >= parent.block_count() {
        Err(DriverError::OutOfBounds)
    } else {
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use core::cell::UnsafeCell;

    struct MemDisk {
        bytes: UnsafeCell<[u8; 4096 * SECTOR]>,
    }

    unsafe impl Send for MemDisk {}
    unsafe impl Sync for MemDisk {}

    static DISK_A: MemDisk = MemDisk { bytes: UnsafeCell::new([0; 4096 * SECTOR]) };
    static DISK_B: MemDisk = MemDisk { bytes: UnsafeCell::new([0; 4096 * SECTOR]) };
    static DISK_4K: MemDisk4K = MemDisk4K { bytes: UnsafeCell::new([0; 256 * 4096]) };

    impl BlockDevice for MemDisk {
        fn read_blocks(&self, block: u64, buf: &mut [u8]) -> DriverResult<()> {
            if buf.len() % SECTOR != 0 {
                return Err(DriverError::InvalidParameter);
            }
            let start = block as usize * SECTOR;
            let bytes = unsafe { &*self.bytes.get() };
            if start + buf.len() > bytes.len() {
                return Err(DriverError::OutOfBounds);
            }
            buf.copy_from_slice(&bytes[start..start + buf.len()]);
            Ok(())
        }

        fn write_blocks(&self, block: u64, buf: &[u8]) -> DriverResult<()> {
            if buf.len() % SECTOR != 0 {
                return Err(DriverError::InvalidParameter);
            }
            let start = block as usize * SECTOR;
            let bytes = unsafe { &mut *self.bytes.get() };
            if start + buf.len() > bytes.len() {
                return Err(DriverError::OutOfBounds);
            }
            bytes[start..start + buf.len()].copy_from_slice(buf);
            Ok(())
        }

        fn block_size(&self) -> usize {
            SECTOR
        }

        fn block_count(&self) -> u64 {
            4096
        }

        fn name(&self) -> &'static str {
            "mem0"
        }
    }

    struct MemDisk4K {
        bytes: UnsafeCell<[u8; 256 * 4096]>,
    }

    unsafe impl Send for MemDisk4K {}
    unsafe impl Sync for MemDisk4K {}

    impl BlockDevice for MemDisk4K {
        fn read_blocks(&self, block: u64, buf: &mut [u8]) -> DriverResult<()> {
            if buf.len() != 4096 {
                return Err(DriverError::InvalidParameter);
            }
            let bytes = unsafe { &*self.bytes.get() };
            let start = block as usize * 4096;
            buf.copy_from_slice(&bytes[start..start + 4096]);
            Ok(())
        }

        fn write_blocks(&self, block: u64, buf: &[u8]) -> DriverResult<()> {
            if buf.len() != 4096 {
                return Err(DriverError::InvalidParameter);
            }
            let bytes = unsafe { &mut *self.bytes.get() };
            let start = block as usize * 4096;
            bytes[start..start + 4096].copy_from_slice(buf);
            Ok(())
        }

        fn block_size(&self) -> usize { 4096 }
        fn block_count(&self) -> u64 { 256 }
        fn name(&self) -> &'static str { "mem4k" }
    }

    fn init_gpt_disk(disk: &'static MemDisk) {
        let mut header = [0u8; SECTOR];
        header[..8].copy_from_slice(b"EFI PART");
        header[72..80].copy_from_slice(&2u64.to_le_bytes());
        header[80..84].copy_from_slice(&128u32.to_le_bytes());
        header[84..88].copy_from_slice(&128u32.to_le_bytes());
        disk.write_blocks(1, &header).unwrap();
        let mut entries = [0u8; SECTOR];
        entries[0] = 1;
        entries[32..40].copy_from_slice(&2048u64.to_le_bytes());
        entries[40..48].copy_from_slice(&4095u64.to_le_bytes());
        for (index, byte) in SEMOS_STATE_PART_NAME.encode_utf16().enumerate() {
            entries[56 + index * 2..58 + index * 2].copy_from_slice(&byte.to_le_bytes());
        }
        disk.write_blocks(2, &entries).unwrap();
    }

    fn write_4k(disk: &'static MemDisk4K, lba: u64, bytes: &[u8]) {
        let block = lba / 8;
        let offset = (lba % 8) as usize * SECTOR;
        let mut block_bytes = [0u8; 4096];
        disk.read_blocks(block, &mut block_bytes).unwrap();
        block_bytes[offset..offset + bytes.len()].copy_from_slice(bytes);
        disk.write_blocks(block, &block_bytes).unwrap();
    }

    #[test]
    fn finds_named_partition_and_bounds_io() {
        init_gpt_disk(&DISK_A);
        let (first, blocks) = find_named_partition(&DISK_A, SEMOS_STATE_PART_NAME).unwrap();
        assert_eq!((first, blocks), (2048, 2048));
        let partition = PartitionBlock::new(&DISK_A, first, blocks).unwrap();
        assert_eq!(partition.first_lba(), 2048);
        assert_eq!(partition.block_count(), 2048);

        partition.write_blocks(0, &[0x5a; SECTOR]).unwrap();
        let mut absolute = [0u8; SECTOR];
        DISK_A.read_blocks(2048, &mut absolute).unwrap();
        assert_eq!(absolute, [0x5a; SECTOR]);
        assert_eq!(partition.write_blocks(2048, &[0; SECTOR]), Err(DriverError::OutOfBounds));
        assert_eq!(partition.read_blocks(2047, &mut [0; SECTOR * 2]), Err(DriverError::OutOfBounds));
        assert_eq!(partition.write_blocks(0, &[0; 1]), Err(DriverError::InvalidParameter));
    }

    #[test]
    fn ignores_other_names_and_rejects_bad_bounds() {
        init_gpt_disk(&DISK_B);
        assert_eq!(find_named_partition(&DISK_B, "OTHER"), None);
        let (first, blocks) = find_named_partition(&DISK_B, SEMOS_STATE_PART_NAME).unwrap();
        assert!(PartitionBlock::new(&DISK_B, first, blocks + 1).is_none());
    }

    #[test]
    fn supports_4k_parent_blocks() {
        let mut header = [0u8; SECTOR];
        header[..8].copy_from_slice(b"EFI PART");
        header[72..80].copy_from_slice(&2u64.to_le_bytes());
        header[80..84].copy_from_slice(&128u32.to_le_bytes());
        header[84..88].copy_from_slice(&128u32.to_le_bytes());
        write_4k(&DISK_4K, 1, &header);

        let mut entries = [0u8; SECTOR];
        entries[0] = 1;
        entries[32..40].copy_from_slice(&16u64.to_le_bytes());
        entries[40..48].copy_from_slice(&23u64.to_le_bytes());
        for (index, byte) in SEMOS_STATE_PART_NAME.encode_utf16().enumerate() {
            entries[56 + index * 2..58 + index * 2].copy_from_slice(&byte.to_le_bytes());
        }
        write_4k(&DISK_4K, 2, &entries);

        let (first, blocks) = find_named_partition(&DISK_4K, SEMOS_STATE_PART_NAME).unwrap();
        assert_eq!((first, blocks), (16, 8));
        let partition = PartitionBlock::new(&DISK_4K, first, blocks).unwrap();

        let prefix = [0x5a; SECTOR];
        partition.write_blocks(0, &prefix).unwrap();
        let mut read = [0u8; SECTOR];
        partition.read_blocks(0, &mut read).unwrap();
        assert_eq!(read, prefix);
    }

    #[test]
    fn supports_multi_sector_gpt_entries() {
        let disk = &DISK_A;
        let mut header = [0u8; SECTOR];
        header[..8].copy_from_slice(b"EFI PART");
        header[72..80].copy_from_slice(&2u64.to_le_bytes());
        header[80..84].copy_from_slice(&128u32.to_le_bytes());
        header[84..88].copy_from_slice(&4096u32.to_le_bytes());
        disk.write_blocks(1, &header).unwrap();

        let mut entry = [0u8; 4096];
        entry[0] = 1;
        entry[32..40].copy_from_slice(&16u64.to_le_bytes());
        entry[40..48].copy_from_slice(&23u64.to_le_bytes());
        for (index, byte) in SEMOS_STATE_PART_NAME.encode_utf16().enumerate() {
            entry[56 + index * 2..58 + index * 2].copy_from_slice(&byte.to_le_bytes());
        }
        disk.write_blocks(2, &entry).unwrap();

        let (first, blocks) = find_named_partition(disk, SEMOS_STATE_PART_NAME).unwrap();
        assert_eq!((first, blocks), (16, 8));
        assert!(PartitionBlock::new(disk, first, blocks).is_some());
    }
}

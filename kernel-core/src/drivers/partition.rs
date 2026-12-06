//! Bounded GPT partition views for raw SemOS storage regions.

use super::traits::{BlockDevice, DriverError, DriverResult};

const SECTOR: usize = 512;
pub const SEMOS_STATE_PART_NAME: &str = "SEMOS_STATE";

pub fn find_named_partition(
    dev: &dyn BlockDevice,
    target: &str,
) -> Option<(u64, u64)> {
    if dev.block_size() != SECTOR || dev.block_count() < 2 {
        return None;
    }
    let mut header = [0u8; SECTOR];
    dev.read_blocks(1, &mut header).ok()?;
    if &header[..8] != b"EFI PART" {
        return None;
    }
    let entries_lba = u64::from_le_bytes(header[72..80].try_into().ok()?);
    let num_entries = u32::from_le_bytes(header[80..84].try_into().ok()?) as usize;
    let entry_size = u32::from_le_bytes(header[84..88].try_into().ok()?) as usize;
    if entries_lba < 2
        || entries_lba >= dev.block_count()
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
        dev.read_blocks(lba, &mut sector).ok()?;
        for index in 0..per_sector {
            if scanned >= num_entries {
                break;
            }
            scanned += 1;
            let start = index * entry_size;
            let entry = &sector[start..start + entry_size];
            if entry[..16].iter().all(|&byte| byte == 0)
                || !name_matches(&entry[56..128], target)
            {
                continue;
            }
            let first = u64::from_le_bytes(entry[32..40].try_into().ok()?);
            let last = u64::from_le_bytes(entry[40..48].try_into().ok()?);
            if first < 2 || last < first || last >= dev.block_count() {
                return None;
            }
            return Some((first, last - first + 1));
        }
        lba = lba.checked_add(1)?;
        if lba >= dev.block_count() {
            return None;
        }
    }
    None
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
        if parent.block_size() != SECTOR
            || blocks == 0
            || first_lba.checked_add(blocks)? > parent.block_count()
        {
            return None;
        }
        Some(Self { parent, first_lba, blocks })
    }

    pub fn first_lba(&self) -> u64 {
        self.first_lba
    }

    fn absolute(&self, block: u64, byte_len: usize) -> DriverResult<u64> {
        if byte_len % SECTOR != 0 {
            return Err(DriverError::InvalidParameter);
        }
        let blocks = (byte_len / SECTOR) as u64;
        if block > self.blocks || blocks > self.blocks - block {
            return Err(DriverError::OutOfBounds);
        }
        self.first_lba.checked_add(block).ok_or(DriverError::OutOfBounds)
    }
}

impl BlockDevice for PartitionBlock {
    fn read_blocks(&self, block: u64, buf: &mut [u8]) -> DriverResult<()> {
        self.parent.read_blocks(self.absolute(block, buf.len())?, buf)
    }

    fn write_blocks(&self, block: u64, buf: &[u8]) -> DriverResult<()> {
        self.parent.write_blocks(self.absolute(block, buf.len())?, buf)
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
}

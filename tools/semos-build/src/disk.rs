use std::fs::{File, OpenOptions};
use std::io::{self, Seek, SeekFrom, Write};
use std::path::Path;

const SECTOR: usize = 512;
const DISK_SECTORS: u32 = 1_048_576;
const DROP_ZONE_LBA: u32 = 786_432;
const DROP_ZONE_PAYLOAD: u32 = DROP_ZONE_LBA + 1;
const PANIC_DUMP_SECTORS: u32 = 130;
const DROP_ZONE_END: u32 = DISK_SECTORS - PANIC_DUMP_SECTORS;
const SLOT_CAPACITY: usize = 262_144 * SECTOR;
const DROP_CAPACITY: usize = ((DROP_ZONE_END - DROP_ZONE_PAYLOAD) as usize) * SECTOR;

pub fn make_rebuild_disk(disk: &Path, candidate: Option<(&Path, &str)>) -> io::Result<()> {
    if !disk.exists() {
        let output = File::create_new(disk)?;
        output.set_len(u64::from(DISK_SECTORS) * SECTOR as u64)?;
        println!("created 512 MiB disk: {}", disk.display());
    }

    let Some((image, tag)) = candidate else {
        return Ok(());
    };
    let payload = std::fs::read(image)?;
    if payload.len() > SLOT_CAPACITY.min(DROP_CAPACITY) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "candidate exceeds slot/drop-zone capacity",
        ));
    }
    if tag.encode_utf16().count() > 16 {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "tag exceeds 16 characters",
        ));
    }

    let mut record = [0; 32];
    record[..4].copy_from_slice(b"SRBI");
    record[8..16].copy_from_slice(&(payload.len() as u64).to_le_bytes());
    let tag_bytes = tag.as_bytes();
    record[16..16 + tag_bytes.len()].copy_from_slice(tag_bytes);

    let mut output = OpenOptions::new().read(true).write(true).open(disk)?;
    output.seek(SeekFrom::Start(u64::from(DROP_ZONE_LBA) * SECTOR as u64))?;
    output.write_all(&record)?;
    output.seek(SeekFrom::Start(u64::from(DROP_ZONE_PAYLOAD) * SECTOR as u64))?;
    output.write_all(&payload)?;
    output.flush()?;
    println!(
        "drop zone: {} ({} bytes, tag {}) -> LBA {}",
        image.display(),
        payload.len(),
        tag,
        DROP_ZONE_LBA
    );
    Ok(())
}

use std::fs::{self, File};
use std::io::{self, Write};
use std::path::Path;

const SECTOR: usize = 512;
const NAME_LEN: usize = 64;
const RECORD_LEN: usize = 80;
const MAX_RECORDS: usize = (SECTOR - 16) / RECORD_LEN;

pub fn pack_sysroot_blob(output_path: &Path, arguments: &[String]) -> io::Result<usize> {
    let mut entries = Vec::new();
    for argument in arguments {
        let Some((name, path)) = argument.split_once('=') else {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!("bad spec (need NAME=FILE): {argument}"),
            ));
        };
        if name.len() > NAME_LEN {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!("name too long (>{NAME_LEN}): {name}"),
            ));
        }
        entries.push((name.as_bytes().to_vec(), fs::read(path)?));
    }
    if entries.len() > MAX_RECORDS {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("too many files (>{MAX_RECORDS})"),
        ));
    }
    let mut lba = 1;
    let mut records = Vec::new();
    for (_, data) in &entries {
        let file_sectors = (data.len() + SECTOR - 1) / SECTOR;
        records.push((lba, data.len()));
        lba += file_sectors;
    }
    let mut image = vec![0; lba * SECTOR];
    image[..8].copy_from_slice(b"SEMSYSR1");
    image[8..12].copy_from_slice(&(entries.len() as u32).to_le_bytes());
    image[12..16].copy_from_slice(&0u32.to_le_bytes());
    let mut offset = 16;
    for (name, _) in &entries {
        image[offset..offset + name.len()].copy_from_slice(name);
        let (file_lba, _) = records[offset / RECORD_LEN];
        image[offset + NAME_LEN..offset + NAME_LEN + 8]
            .copy_from_slice(&(file_lba as u64).to_le_bytes());
        image[offset + NAME_LEN + 8..offset + NAME_LEN + 16]
            .copy_from_slice(&(records[offset / RECORD_LEN].1 as u64).to_le_bytes());
        offset += RECORD_LEN;
    }
    for ((_, data), (file_lba, _)) in entries.iter().zip(&records) {
        let start = file_lba * SECTOR;
        image[start..start + data.len()].copy_from_slice(data);
    }
    let mut output = File::create(output_path)?;
    output.write_all(&image)?;
    output.flush()?;
    println!(
        "wrote {}: {} sectors ({} bytes)",
        output_path.display(),
        image.len() / SECTOR,
        image.len()
    );
    for ((name, _), entry) in entries.iter().zip(records.iter()) {
        let padded_name = format!("{:<40}", String::from_utf8_lossy(name));
        println!("  {padded_name} lba={:<8} len={}", entry.0, entry.1);
    }
    Ok(entries.len())
}

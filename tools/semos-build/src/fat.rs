use std::fs::{self, File};
use std::io::{self, Write};
use std::path::Path;

const SECTOR: usize = 512;
const SPC: usize = 8;
const RESERVED: usize = 32;
const NUM_FATS: usize = 2;
const PART_LBA: usize = 2048;
const EOC: u32 = 0x0FFFFFFF;
const MEDIA: u8 = 0xF8;

pub fn make_fat_image(
    output_path: &Path,
    source_path: &Path,
    fat_name: Option<&str>,
    lfn_mode: bool,
) -> io::Result<()> {
    let data = fs::read(source_path)?;
    let file_size = data.len();
    let checksum: u32 = data.iter().fold(0u32, |value, byte| value.wrapping_add(u32::from(*byte)));

    let cluster_bytes = SPC * SECTOR;
    let file_clusters = ((file_size + cluster_bytes - 1) / cluster_bytes).max(1);
    let total_data_clusters = file_clusters + 1 + 65536;
    let fat_entries = total_data_clusters + 2;
    let fat_sectors = (fat_entries * 4 + SECTOR - 1) / SECTOR;
    let data_start = RESERVED + NUM_FATS * fat_sectors;
    let total_sectors = data_start + total_data_clusters * SPC;

    let mut volume = vec![0; total_sectors * SECTOR];
    volume[..3].copy_from_slice(&[0xEB, 0x58, 0x90]);
    volume[3..11].copy_from_slice(b"MSWIN4.1");
    write_u16(&mut volume, 11, SECTOR as u16);
    volume[13] = SPC as u8;
    write_u16(&mut volume, 14, RESERVED as u16);
    volume[16] = NUM_FATS as u8;
    write_u16(&mut volume, 17, 0);
    write_u16(&mut volume, 19, 0);
    volume[21] = MEDIA;
    write_u16(&mut volume, 22, 0);
    write_u16(&mut volume, 24, 0x3F);
    write_u16(&mut volume, 26, 0xFF);
    write_u32(&mut volume, 28, PART_LBA as u32);
    write_u32(&mut volume, 32, total_sectors as u32);
    write_u32(&mut volume, 36, fat_sectors as u32);
    write_u16(&mut volume, 40, 0);
    write_u16(&mut volume, 42, 0);
    write_u32(&mut volume, 44, 2);
    write_u16(&mut volume, 48, 1);
    write_u16(&mut volume, 50, 6);
    volume[64] = 0x80;
    volume[66] = 0x29;
    write_u32(&mut volume, 67, 0x53454D53);
    volume[71..82].copy_from_slice(b"SEMSYS     ");
    volume[82..90].copy_from_slice(b"FAT32   ");
    volume[510] = 0x55;
    volume[511] = 0xAA;

    write_u32(&mut volume, SECTOR, 0x41615252);
    write_u32(&mut volume, SECTOR + 484, 0x61417272);
    write_u32(&mut volume, SECTOR + 488, 0xFFFFFFFF);
    write_u32(&mut volume, SECTOR + 492, 0xFFFFFFFF);
    volume[SECTOR + 510] = 0x55;
    volume[SECTOR + 511] = 0xAA;
    let bootstrap = volume[..SECTOR].to_vec();
    volume[6 * SECTOR..7 * SECTOR].copy_from_slice(&bootstrap);

    let mut fat = vec![0u32; fat_entries];
    fat[0] = 0x0FFFFF00 | MEDIA as u32;
    fat[1] = EOC;
    fat[2] = EOC;
    for cluster in 0..file_clusters {
        let first = 3 + cluster;
        fat[first] = if cluster == file_clusters - 1 { EOC } else { first as u32 + 1 };
    }
    let fat_bytes: Vec<u8> = fat
        .iter()
        .flat_map(|entry| entry.to_le_bytes())
        .chain(std::iter::repeat(0u8).take(fat_sectors * SECTOR - fat.len() * 4))
        .collect();
    for fat_index in 0..NUM_FATS {
        let offset = (RESERVED + fat_index * fat_sectors) * SECTOR;
        volume[offset..offset + fat_bytes.len()].copy_from_slice(&fat_bytes);
    }

    let mut entry = [0; 32];
    let name83 = if lfn_mode {
        &b"SYSROO~1IMG"[..]
    } else {
        &name_to_83(fat_name.unwrap_or("IMAGE"))
    };
    entry[..11].copy_from_slice(name83);
    entry[11] = 0x20;
    write_u16(&mut entry, 20, 0);
    write_u16(&mut entry, 26, 3);
    write_u32(&mut entry, 28, file_size as u32);
    let root_offset = data_start * SECTOR;
    if lfn_mode {
        volume[root_offset..root_offset + 32].copy_from_slice(&lfn_entry(fat_name.unwrap_or("sysroot.img"), name83));
        volume[root_offset + 32..root_offset + 64].copy_from_slice(&entry);
    } else {
        volume[root_offset..root_offset + 32].copy_from_slice(&entry);
    }
    let file_offset = (data_start + SPC) * SECTOR;
    volume[file_offset..file_offset + file_size].copy_from_slice(&data);

    let total = PART_LBA * SECTOR + volume.len();
    let mut image = vec![0; total];
    image[PART_LBA * SECTOR..PART_LBA * SECTOR + volume.len()].copy_from_slice(&volume);
    let partition_offset = 446;
    image[partition_offset + 4] = 0x0C;
    write_u32(&mut image, partition_offset + 8, PART_LBA as u32);
    write_u32(&mut image, partition_offset + 12, total_sectors as u32);
    image[510] = 0x55;
    image[511] = 0xAA;
    File::create(output_path)?.write_all(&image)?;

    println!("wrote {}: {} bytes ({} MiB)", output_path.display(), total, total / (1024 * 1024));
    println!("  geometry: spc={SPC} fat_sectors={fat_sectors} data_start_lba={data_start} part_lba={PART_LBA} clusters={total_data_clusters}");
    println!("  file '{}' = {file_size} bytes, first_cluster=3, {file_clusters} clusters", String::from_utf8_lossy(&name83[..]));
    println!("  CHECKSUM (kernel should match) = 0x{checksum:08X}");
    Ok(())
}

fn name_to_83(name: &str) -> [u8; 11] {
    let mut output = [b' '; 11];
    let upper = name.to_uppercase();
    let (base, extension) = upper.split_once('.').unwrap_or((upper.as_str(), ""));
    for (index, byte) in base.bytes().take(8).enumerate() {
        output[index] = byte;
    }
    for (index, byte) in extension.bytes().take(3).enumerate() {
        output[8 + index] = byte;
    }
    output
}

fn lfn_checksum(short: &[u8]) -> u8 {
    let mut checksum = 0u32;
    for byte in short {
        checksum = ((((checksum & 1) << 7) | (checksum >> 1)) + u32::from(*byte)) & 0xFF;
    }
    checksum as u8
}

fn lfn_entry(long_name: &str, short: &[u8]) -> [u8; 32] {
    let mut entry = [0; 32];
    entry[0] = 0x01 | 0x40;
    entry[11] = 0x0F;
    entry[13] = lfn_checksum(short);
    let mut characters: Vec<u16> = long_name.encode_utf16().collect();
    characters.push(0);
    while characters.len() < 13 {
        characters.push(0xFFFF);
    }
    let groups = [(1, 5), (14, 6), (28, 2)];
    let mut character_index = 0;
    for (start, count) in groups {
        for offset in 0..count {
            let bytes = characters[character_index].to_le_bytes();
            entry[start + offset * 2..start + offset * 2 + 2].copy_from_slice(&bytes);
            character_index += 1;
        }
    }
    entry
}

fn write_u16(output: &mut [u8], offset: usize, value: u16) {
    output[offset..offset + 2].copy_from_slice(&value.to_le_bytes());
}

fn write_u32(output: &mut [u8], offset: usize, value: u32) {
    output[offset..offset + 4].copy_from_slice(&value.to_le_bytes());
}

use std::fs::{self, File, OpenOptions};
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::os::unix::fs::FileTypeExt;
use std::path::{Path, PathBuf};

const SECTOR: usize = 512;
const DROP_ZONE_LBA: u64 = 786432;
const REGISTRY_LBA: u64 = 16;
const SLOT_CAPACITY: usize = 262144 * SECTOR;
const DROP_ZONE_CAPACITY: usize = (1048446 - DROP_ZONE_LBA as usize - 1) * SECTOR;

pub fn extract_uefi(arguments: &[String]) -> io::Result<()> {
    if arguments.len() != 3 {
        eprintln!("usage: extract-semos-uefi.py semantic-os-x86_64.img OUTDIR");
        std::process::exit(2);
    }
    let image = Path::new(&arguments[1]);
    let output = Path::new(&arguments[2]);
    let data = fs::read(image)?;
    let start = gpt_part1_start_lba(&data)?;
    let fat = Fat16::new(&data, start)?;
    fs::create_dir_all(output)?;
    fs::write(output.join("BOOTX64.EFI"), fat.get_file("/EFI/BOOT/BOOTX64.EFI")?)?;
    fs::write(output.join("kernel-x86_64"), fat.get_file("/kernel-x86_64")?)?;
    println!("extracted BOOTX64.EFI and kernel-x86_64 to {}", output.display());
    Ok(())
}

pub fn make_image(arguments: &[String]) -> io::Result<()> {
    if arguments.len() != 4 {
        eprintln!("usage: make-m22b-image.py INPUT_IMAGE CHAINSTUB_PE OUTPUT_IMAGE");
        std::process::exit(2);
    }
    let source = PathBuf::from(&arguments[1]);
    let stub = PathBuf::from(&arguments[2]);
    let output = PathBuf::from(&arguments[3]);
    if crate::fsutil::normalized_path(&source) == crate::fsutil::normalized_path(&output) {
        eprintln!("input and output must differ");
        std::process::exit(1);
    }
    let payload = fs::read(&stub)?;
    if !payload.starts_with(b"MZ") {
        eprintln!("chainstub is not a PE image");
        std::process::exit(1);
    }
    let mut data = fs::read(&source)?;
    let start = gpt_part1_start_lba(&data)?;
    let original_kernel = Fat16::new(&data, start)?.get_file("/kernel-x86_64")?;
    replace_file(&mut data, start, "/EFI/BOOT/BOOTX64.EFI", &payload)?;
    let fat = Fat16::new(&data, start)?;
    if fat.get_file("/EFI/BOOT/BOOTX64.EFI")? != payload {
        return Err(io::Error::new(io::ErrorKind::InvalidData, "chainstub readback mismatch"));
    }
    if Fat16::new(&data, start)?.get_file("/kernel-x86_64")? != original_kernel {
        return Err(io::Error::new(io::ErrorKind::InvalidData, "kernel changed during chainstub replacement"));
    }
    fs::write(&output, &data)?;
    println!("chainstub image: {} ({} bytes; PE {} bytes)", output.display(), data.len(), payload.len());
    Ok(())
}

struct Fat16<'a> {
    disk: &'a [u8],
    start: usize,
    bps: usize,
    spc: usize,
    fats: usize,
    spf: usize,
    root_start: usize,
    root_len: usize,
    data_start: usize,
    fat_start: usize,
}

impl<'a> Fat16<'a> {
    fn new(data: &'a [u8], start_lba: u64) -> io::Result<Self> {
        let start = start_lba as usize * SECTOR;
        if start + SECTOR > data.len() {
            return Err(io::Error::new(io::ErrorKind::UnexpectedEof, "short FAT boot sector"));
        }
        let b = &data[start..start + SECTOR];
        let bps = u16_at(b, 11) as usize;
        let spc = b[13] as usize;
        let fats = b[16] as usize;
        let root_entries = u16_at(b, 17) as usize;
        let spf = u16_at(b, 22) as usize;
        if bps != SECTOR || fats < 1 || root_entries == 0 || spf == 0 {
            return Err(io::Error::new(io::ErrorKind::InvalidData, "unexpected FAT16 geometry"));
        }
        let root_secs = (root_entries * 32 + bps - 1) / bps;
        let reserved = u16_at(b, 14) as usize;
        let root_start = start + (reserved + fats * spf) * bps;
        Ok(Self {
            disk: data,
            start,
            bps,
            spc,
            fats,
            spf,
            root_start,
            root_len: root_secs * bps,
            data_start: root_start + root_secs * bps,
            fat_start: start + reserved * bps,
        })
    }

    fn next_cluster(&self, cluster: u32) -> u32 {
        u16_at(self.disk, self.fat_start + cluster as usize * 2) as u32
    }

    fn cluster_bytes(&self, cluster: u32) -> &'a [u8] {
        let pos = self.data_start + (cluster as usize - 2) * self.spc * self.bps;
        let end = pos + self.spc * self.bps;
        if end > self.disk.len() {
            return &[];
        }
        &self.disk[pos..pos + self.spc * self.bps]
    }

    fn chain(&self, first: u32) -> io::Result<Vec<u32>> {
        let mut clusters = Vec::new();
        let mut cluster = first;
        for _ in 0..100000 {
            if !(2..0xFFF8).contains(&cluster) {
                return Ok(clusters);
            }
            clusters.push(cluster);
            cluster = self.next_cluster(cluster);
        }
        Err(io::Error::new(io::ErrorKind::InvalidData, "FAT cluster chain loop"))
    }

    fn read_chain(&self, first: u32, size: Option<usize>) -> io::Result<Vec<u8>> {
        let mut chunks = Vec::new();
        for cluster in self.chain(first)? {
            chunks.push(self.cluster_bytes(cluster).to_vec());
        }
        let mut blob = chunks.concat();
        if let Some(size) = size {
            blob.truncate(size);
        }
        Ok(blob)
    }

    fn dir_entries(&self, cluster: Option<u32>) -> io::Result<Vec<DirectoryEntry>> {
        let mut entries = Vec::new();
        let mut lfns = Vec::new();
        let mut chunks: Vec<(usize, Vec<u8>)> = Vec::new();
        match cluster {
            None => chunks.push((self.root_start, self.disk[self.root_start..self.root_start + self.root_len].to_vec())),
            Some(first) => {
                for cluster in self.chain(first)? {
                    let pos = self.data_start + (cluster as usize - 2) * self.spc * self.bps;
                    let end = pos + self.spc * self.bps;
                    if end <= self.disk.len() {
                        chunks.push((pos, self.disk[pos..end].to_vec()));
                    }
                }
            }
        }
        for (base, buf) in chunks {
            for index in (0..buf.len()).step_by(32) {
                let end = (index + 32).min(buf.len());
                let entry = &buf[index..end];
                if entry.len() < 32 || entry[0] == 0 {
                    return Ok(entries);
                }
                if entry[0] == 0xE5 {
                    lfns.clear();
                    continue;
                }
                let attr = entry[11];
                if attr == 0x0F {
                    lfns.push(lfn_piece(entry));
                    continue;
                }
                let name = if lfns.is_empty() { short_name(entry) } else { lfns.iter().rev().cloned().collect::<String>() };
                lfns.clear();
                let first = (u16_at(entry, 20) as u32) << 16 | u16_at(entry, 26) as u32;
                entries.push(DirectoryEntry {
                    name: name.to_lowercase(),
                    attr,
                    first,
                    size: u32_at(entry, 28) as usize,
                    offset: base + index,
                });
            }
        }
        Ok(entries)
    }

    fn get_file(&self, path: &str) -> io::Result<Vec<u8>> {
        let (first, size, _) = self.find_file(path)?;
        self.read_chain(first, Some(size))
    }

    fn find_file(&self, path: &str) -> io::Result<(u32, usize, usize)> {
        let parts: Vec<&str> = path.trim_matches('/').split('/').filter(|part| !part.is_empty()).collect();
        let mut cluster = None;
        for (index, part) in parts.iter().enumerate() {
            let part = part.to_lowercase();
            let entry = self.dir_entries(cluster)?.into_iter().find(|entry| entry.name == part)
                .ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, format!("missing {path}")))?;
            if index + 1 == parts.len() {
                if entry.attr & 0x10 != 0 {
                    return Err(io::Error::new(io::ErrorKind::InvalidData, format!("{path} is a directory")));
                }
                return Ok((entry.first, entry.size, entry.offset));
            }
            if entry.attr & 0x10 == 0 {
                return Err(io::Error::new(io::ErrorKind::InvalidData, format!("{part} is not a directory")));
            }
            cluster = Some(entry.first);
        }
        Err(io::Error::new(io::ErrorKind::InvalidData, "empty path"))
    }
}

struct DirectoryEntry {
    name: String,
    attr: u8,
    first: u32,
    size: usize,
    offset: usize,
}

fn replace_file(data: &mut [u8], start_lba: u64, path: &str, payload: &[u8]) -> io::Result<()> {
    let (first, _, entry_offset) = Fat16::new(data, start_lba)?.find_file(path)?;
    let fat = Fat16::new(data, start_lba)?;
    let mut old_chain = fat.chain(first)?;
    let cluster_bytes = fat.spc * fat.bps;
    let data_start = fat.data_start;
    let fat_start = fat.fat_start;
    let fat_stride = fat.spf * fat.bps;
    let fat_copies = fat.fats;
    let mut last_cluster = old_chain.last().copied().unwrap_or(0) as usize;
    let needed = (payload.len() + cluster_bytes - 1) / cluster_bytes;
    while old_chain.len() < needed {
        let new = allocate_cluster(data, start_lba)?;
        for copy in 0..fat_copies {
            write_u16(data, fat_start + copy * fat_stride + last_cluster * 2, new as u16);
        }
        last_cluster = new as usize;
        old_chain.push(new);
    }
    for (index, cluster) in old_chain.iter().enumerate() {
        let pos = data_start + (cluster - 2) as usize * cluster_bytes;
        let start = index * cluster_bytes;
        let end = (start + cluster_bytes).min(payload.len());
        data[pos..pos + cluster_bytes].fill(0);
        if end > start {
            data[pos..pos + cluster_bytes][..end - start].copy_from_slice(&payload[start..end]);
        }
    }
    write_u32(data, entry_offset + 28, payload.len() as u32);
    Ok(())
}

fn allocate_cluster(data: &mut [u8], start_lba: u64) -> io::Result<u32> {
    let fat = Fat16::new(data, start_lba)?;
    let data_len = fat.disk.len();
    let data_start = fat.data_start;
    let cluster_bytes = fat.spc * fat.bps;
    let count = data_len.checked_sub(data_start).unwrap_or(0) / cluster_bytes + 2;
    let fat_start = fat.fat_start;
    let fat_stride = fat.spf * fat.bps;
    let fat_copies = fat.fats;
    for cluster in 2..count as u32 {
        if fat.next_cluster(cluster) != 0 {
            continue;
        }
        let pos = data_start + (cluster as usize - 2) * cluster_bytes;
        data[pos..pos + cluster_bytes].fill(0);
        for copy in 0..fat_copies {
            let offset = fat_start + copy * fat_stride + cluster as usize * 2;
            write_u16(data, offset, 0xFFFF);
        }
        return Ok(cluster);
    }
    Err(io::Error::new(io::ErrorKind::NotFound, "no free FAT clusters"))
}

fn gpt_part1_start_lba(data: &[u8]) -> io::Result<u64> {
    if data[512..520] != *b"EFI PART" {
        return Err(io::Error::new(io::ErrorKind::InvalidData, "image is not GPT"));
    }
    let entries_lba = u64_at(data, 512 + 72) as usize;
    let entry_size = u32_at(data, 512 + 84) as usize;
    let entry_end = entries_lba * SECTOR + entry_size;
    if entry_size == 0 || entry_end > data.len() {
        return Err(io::Error::new(io::ErrorKind::UnexpectedEof, "short GPT entry area"));
    }
    let entry = &data[entries_lba * SECTOR..entry_end];
    if entry.len() < 40 || entry[..16].iter().all(|byte| *byte == 0) {
        return Err(io::Error::new(io::ErrorKind::NotFound, "GPT partition 1 unused"));
    }
    Ok(u64_at(entry, 32))
}

pub fn write_dropzone(arguments: &[String]) -> io::Result<()> {
    if arguments.len() < 4 {
        eprintln!("usage: write-m22b-dropzone.py DEVICE CANDIDATE TAG [--yes] [--dry-run] [--fat-allowed]");
        std::process::exit(2);
    }
    let device = &arguments[1];
    let candidate = &arguments[2];
    let tag = &arguments[3];
    let yes = arguments.iter().any(|arg| arg == "--yes");
    let dry_run = arguments.iter().any(|arg| arg == "--dry-run");
    let fat_allowed = arguments.iter().any(|arg| arg == "--fat-allowed");
    let payload = fs::read(candidate)?;
    if payload.is_empty() || !payload.starts_with(b"\x7fELF") {
        eprintln!("candidate is not an ELF");
        std::process::exit(1);
    }
    if payload.len() > SLOT_CAPACITY.min(DROP_ZONE_CAPACITY) {
        eprintln!("candidate exceeds the slot/drop-zone capacity");
        std::process::exit(1);
    }
    let metadata = fs::metadata(device)?;
    if !metadata.file_type().is_block_device() {
        eprintln!("target is not a whole block device");
        std::process::exit(1);
    }
    let mut file = File::open(device)?;
    let mut registry = [0; SECTOR];
    file.seek(SeekFrom::Start(REGISTRY_LBA * SECTOR as u64))?;
    file.read_exact(&mut registry)?;
    let base_lba = state_partition(&mut file)?.map(|(first, _)| first).unwrap_or(0);
    if state_partition(&mut file)?.is_some_and(|(_, sectors)| sectors < 1048576) {
        eprintln!("SEMOS_STATE is too small: need 1048576 sectors");
        std::process::exit(1);
    }
    if base_lba == 0 && registry[..8] != *b"SEMREG01" && !fat_allowed {
        eprintln!("target has no SEMOS_STATE GPT partition or SEMREG01 registry — refusing wrong media");
        std::process::exit(1);
    }
    let label = if base_lba != 0 { format!("validated SEMOS_STATE: first LBA {base_lba}") } else if fat_allowed {
        format!("FAT staging target accepted with explicit override: {device}")
    } else {
        format!("validated legacy raw SemOS media: {device}")
    };
    println!("{label}");
    println!("candidate: {candidate} ({} bytes, tag {tag})", payload.len());
    println!("drop zone: relative LBA {DROP_ZONE_LBA}, absolute LBA {}; all other regions unchanged", base_lba + DROP_ZONE_LBA);
    if dry_run {
        println!("dry run: no writes");
        return Ok(());
    }
    if !yes {
        eprintln!("raw-device write requires --yes (or use --dry-run first)");
        std::process::exit(1);
    }
    let mut tag_bytes = [0; 16];
    let tag_len = tag.len().min(16);
    tag_bytes[..tag_len].copy_from_slice(&tag.as_bytes()[..tag_len]);
    let mut header = Vec::with_capacity(32);
    header.extend_from_slice(b"SRBI\0\0\0\0");
    header.extend_from_slice(&(payload.len() as u64).to_le_bytes());
    header.extend_from_slice(&tag_bytes);
    let mut file = OpenOptions::new().write(true).open(device)?;
    let absolute = (base_lba + DROP_ZONE_LBA) * SECTOR as u64;
    write_at(&mut file, &header, absolute)?;
    write_at(&mut file, &payload, absolute + SECTOR as u64)?;
    file.sync_all()?;
    println!("drop-zone write complete");
    Ok(())
}

fn state_partition(file: &mut File) -> io::Result<Option<(u64, u64)>> {
    file.seek(SeekFrom::Start(SECTOR as u64))?;
    let mut header = [0; SECTOR];
    file.read_exact(&mut header)?;
    if header[..8] != *b"EFI PART" {
        return Ok(None);
    }
    let entries_lba = u64_at(&header, 72);
    let count = u32_at(&header, 80);
    let entry_size = u32_at(&header, 84);
    if count == 0 || count > 4096 || entry_size < 128 || entry_size > 4096 {
        return Err(io::Error::new(io::ErrorKind::InvalidData, "invalid GPT entry layout"));
    }
    for index in 0..count as usize {
        let mut entry = vec![0; entry_size as usize];
        write_at_seek(file, &mut entry, entries_lba * SECTOR as u64 + index as u64 * entry_size as u64)?;
        if entry[..16].iter().all(|byte| *byte == 0) {
            continue;
        }
        let name = String::from_utf16_lossy(&entry[56..128].chunks_exact(2).map(|bytes| u16::from_le_bytes([bytes[0], bytes[1]])).take_while(|unit| *unit != 0).collect::<Vec<u16>>());
        if name == "SEMOS_STATE" {
            let first = u64_at(&entry, 32);
            let last = u64_at(&entry, 40);
            if last < first {
                return Err(io::Error::new(io::ErrorKind::InvalidData, "invalid SEMOS_STATE partition bounds"));
            }
            return Ok(Some((first, last - first + 1)));
        }
    }
    Ok(None)
}

fn write_at(file: &mut File, data: &[u8], offset: u64) -> io::Result<()> {
    file.seek(SeekFrom::Start(offset))?;
    file.write_all(data)
}

fn write_at_seek(file: &mut File, output: &mut [u8], offset: u64) -> io::Result<()> {
    file.seek(SeekFrom::Start(offset))?;
    file.read_exact(output)
}

fn short_name(entry: &[u8]) -> String {
    let name = String::from_utf8_lossy(&entry[..8]).trim_end().to_string();
    let extension = String::from_utf8_lossy(&entry[8..11]).trim_end().to_string();
    if extension.is_empty() { name } else { format!("{name}.{extension}") }
}

fn lfn_piece(entry: &[u8]) -> String {
    let mut groups: Vec<u16> = entry[1..11].chunks_exact(2).map(|bytes| u16::from_le_bytes([bytes[0], bytes[1]])).collect();
    groups.extend(entry[14..26].chunks_exact(2).map(|bytes| u16::from_le_bytes([bytes[0], bytes[1]])));
    groups.extend(entry[28..32].chunks_exact(2).map(|bytes| u16::from_le_bytes([bytes[0], bytes[1]])));
    String::from_utf16_lossy(&groups.into_iter().take_while(|unit| *unit != 0 && *unit != 0xFFFF).collect::<Vec<u16>>())
}

fn u16_at(data: &[u8], offset: usize) -> u16 {
    u16::from_le_bytes([data[offset], data[offset + 1]])
}

fn u32_at(data: &[u8], offset: usize) -> u32 {
    u32::from_le_bytes(data[offset..offset + 4].try_into().unwrap())
}

fn u64_at(data: &[u8], offset: usize) -> u64 {
    u64::from_le_bytes(data[offset..offset + 8].try_into().unwrap())
}

fn write_u16(data: &mut [u8], offset: usize, value: u16) {
    data[offset..offset + 2].copy_from_slice(&value.to_le_bytes());
}

fn write_u32(data: &mut [u8], offset: usize, value: u32) {
    data[offset..offset + 4].copy_from_slice(&value.to_le_bytes());
}

//! Bootloader Runner
//!
//! This program creates bootable disk images from the kernel binary.

use std::path::{Path, PathBuf};

const DISK_GUID: [u8; 16] = *b"SEMOS-DISK-GUID!";
const PARTITION_GUID: [u8; 16] = *b"SEMOS-BOOT-GUID!";

fn crc32(bytes: &[u8]) -> u32 {
    let mut crc = !0u32;
    for &byte in bytes {
        crc ^= byte as u32;
        for _ in 0..8 {
            crc = (crc >> 1) ^ (0xedb88320 & (0u32.wrapping_sub(crc & 1)));
        }
    }
    !crc
}

fn u32_at(data: &[u8], offset: usize) -> u32 {
    u32::from_le_bytes(data[offset..offset + 4].try_into().unwrap())
}

fn u64_at(data: &[u8], offset: usize) -> u64 {
    u64::from_le_bytes(data[offset..offset + 8].try_into().unwrap())
}

fn normalize_gpt_header(data: &mut [u8], lba: u64) {
    let base = lba as usize * 512;
    let header_size = u32_at(data, base + 12) as usize;
    let entries_lba = u64_at(data, base + 72);
    let entries = u32_at(data, base + 80) as usize;
    let entry_size = u32_at(data, base + 84) as usize;
    let entries_start = entries_lba as usize * 512;
    let entries_bytes = entries * entry_size;
    data[base + 56..base + 72].copy_from_slice(&DISK_GUID);
    data[entries_start + 16..entries_start + 32].copy_from_slice(&PARTITION_GUID);
    let entries_crc = crc32(&data[entries_start..entries_start + entries_bytes]);
    data[base + 88..base + 92].copy_from_slice(&entries_crc.to_le_bytes());
    data[base + 16..base + 20].fill(0);
    let header_crc = crc32(&data[base..base + header_size]);
    data[base + 16..base + 20].copy_from_slice(&header_crc.to_le_bytes());
}

fn normalize_gpt(path: &Path) {
    let mut data = std::fs::read(path).expect("read UEFI image for GPT normalization");
    assert_eq!(data.len() % 512, 0);
    assert_eq!(&data[512..520], b"EFI PART");
    let backup_lba = u64_at(&data, 512 + 32);
    normalize_gpt_header(&mut data, 1);
    normalize_gpt_header(&mut data, backup_lba);
    std::fs::write(path, data).expect("write deterministic UEFI image");
}

fn main() {
    let kernel_path = std::env::args()
        .nth(1)
        .map(PathBuf::from)
        .unwrap_or_else(|| {
            let manifest_dir = env!("CARGO_MANIFEST_DIR");
            PathBuf::from(manifest_dir)
                .parent()
                .unwrap()
                .join("kernel-x86_64")
                .join("target")
                .join("x86_64-unknown-none")
                .join("release")
                .join("semantic-os-x86_64")
        });

    println!("Kernel path: {}", kernel_path.display());
    if !kernel_path.exists() {
        eprintln!("Error: Kernel binary not found at {}", kernel_path.display());
        eprintln!("Build the kernel first with: cd kernel-x86_64 && cargo build --release");
        std::process::exit(1);
    }

    let mut boot_config = bootloader::BootConfig::default();
    boot_config.frame_buffer.minimum_framebuffer_width = Some(1920);
    boot_config.frame_buffer.minimum_framebuffer_height = Some(1080);

    let uefi_path = kernel_path.with_extension("img");
    let bios_path = kernel_path.with_file_name("semantic-os-x86_64-bios.img");

    println!("Creating UEFI disk image: {}", uefi_path.display());
    bootloader::UefiBoot::new(&kernel_path)
        .set_boot_config(&boot_config)
        .create_disk_image(&uefi_path)
        .expect("Failed to create UEFI disk image");
    normalize_gpt(&uefi_path);
    println!("UEFI image created: {}", uefi_path.display());

    println!("Creating BIOS disk image: {}", bios_path.display());
    bootloader::BiosBoot::new(&kernel_path)
        .set_boot_config(&boot_config)
        .create_disk_image(&bios_path)
        .expect("Failed to create BIOS disk image");
    println!("BIOS image created: {}", bios_path.display());

    println!();
    println!("Run with QEMU:");
    println!("  BIOS: qemu-system-x86_64 -drive format=raw,file={} -serial stdio", bios_path.display());
}

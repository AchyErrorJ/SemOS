#![no_std]
#![no_main]

mod disk;
mod memory_descriptor;
mod serial;

use core::{ops::DerefMut, ptr, slice};
use bootloader_api::info::FrameBufferInfo;
use bootloader_boot_config::BootConfig;
use bootloader_x86_64_common::{
    Kernel, RawFrameBufferInfo, SystemInfo, legacy_memory_region::LegacyFrameAllocator,
};
use disk::{Regions, ScanResult};
use memory_descriptor::UefiMemoryDescriptor;
use semos_srbl::{decide, fallback_after_trial_stamp_failure, BootSource, RecordWrite};
use uefi::{
    CStr16,
    prelude::{Boot, Handle, Status, SystemTable, entry},
    proto::{
        ProtocolPointer,
        console::gop::{GraphicsOutput, PixelFormat},
        device_path::DevicePath,
        loaded_image::LoadedImage,
        media::{
            file::{File, FileAttribute, FileInfo, FileMode},
            fs::SimpleFileSystem,
        },
    },
    table::boot::{
        AllocateType, MemoryType, OpenProtocolAttributes, OpenProtocolParams, ScopedProtocol,
    },
    table::cfg,
};
use x86_64::{
    PhysAddr, VirtAddr,
    structures::paging::{FrameAllocator, OffsetPageTable, PageTable, PhysFrame, Size4KiB},
};

#[macro_export]
macro_rules! sprintln {
    () => { $crate::serial::write_args(format_args!("\n")) };
    ($fmt:expr $(, $arg:expr)* $(,)?) => {
        $crate::serial::write_args(format_args!(concat!($fmt, "\n") $(, $arg)*))
    };
}

const SCRATCH_BYTES: usize = 1024 * 1024;

#[entry]
fn efi_main(image: Handle, st: SystemTable<Boot>) -> Status {
    serial::init();
    sprintln!("[chainstub] SemOS M22b starting");
    let scratch = match allocate_bytes(&st, SCRATCH_BYTES) {
        Some(s) => s,
        None => return Status::OUT_OF_RESOURCES,
    };
    let kernel_bytes = match choose_kernel(image, &st, scratch) {
        Some(k) => k,
        None => {
            sprintln!("[chainstub] no usable kernel");
            return Status::LOAD_ERROR;
        }
    };
    let kernel = Kernel::parse(kernel_bytes);
    let mut config = BootConfig::default();
    config.frame_buffer.minimum_framebuffer_width = Some(1920);
    config.frame_buffer.minimum_framebuffer_height = Some(1080);
    let framebuffer = init_logger(image, &st, &config);
    sprintln!("[chainstub] exiting boot services");
    let (system_table, mut memory_map) = st.exit_boot_services();
    memory_map.sort();
    let mut frame_allocator =
        LegacyFrameAllocator::new(memory_map.entries().copied().map(UefiMemoryDescriptor));
    let max_phys_addr = frame_allocator.max_phys_addr();
    let page_tables = create_page_tables(&mut frame_allocator, max_phys_addr, framebuffer.as_ref());
    let system_info = SystemInfo {
        framebuffer,
        rsdp_addr: {
            let mut entries = system_table.config_table().iter();
            entries
                .find(|entry| matches!(entry.guid, cfg::ACPI2_GUID))
                .or_else(|| entries.find(|entry| matches!(entry.guid, cfg::ACPI_GUID)))
                .map(|entry| PhysAddr::new(entry.address as u64))
        },
        ramdisk_addr: None,
        ramdisk_len: 0,
    };
    bootloader_x86_64_common::load_and_switch_to_kernel(
        kernel,
        config,
        frame_allocator,
        page_tables,
        system_info,
    )
}

fn choose_kernel(
    image: Handle,
    st: &SystemTable<Boot>,
    scratch: &mut [u8],
) -> Option<&'static mut [u8]> {
    match disk::scan(image, st, scratch) {
        ScanResult::NoRecord => {
            sprintln!("[chainstub] no unique SRBL media; ESP fallback");
            load_esp_kernel(image, st)
        }
        ScanResult::Ambiguous => {
            sprintln!("[chainstub] multiple SRBL media; refusing to guess; ESP fallback");
            load_esp_kernel(image, st)
        }
        ScanResult::Found(mut media, record) => {
            let decision = {
                let mut regions = Regions {
                    media: &media,
                    scratch: &mut *scratch,
                };
                decide(Some(&record), &mut regions)
            };
            sprintln!("[chainstub] {}", decision.why);
            let mut source = decision.source;
            match decision.persist {
                Some(RecordWrite::TrialAttempt(next)) => {
                    if !media.store_record(&next, scratch) {
                        sprintln!("[chainstub] trial-attempt write FAILED; trial not booted");
                        source = {
                            let mut regions = Regions {
                                media: &media,
                                scratch: &mut *scratch,
                            };
                            fallback_after_trial_stamp_failure(&record, &mut regions)
                        };
                    }
                }
                Some(RecordWrite::Revert(next)) => {
                    if media.store_record(&next, scratch) {
                        sprintln!("[chainstub] record -> REVERTED");
                    } else {
                        sprintln!("[chainstub] REVERT write failed; still avoiding dead trial");
                    }
                }
                None => {}
            }
            match source {
                BootSource::Slot(slot) => {
                    sprintln!("[chainstub] loading slot {}", slot);
                    let image_desc = record.slot_image(slot)?;
                    match media.load_region(st, slot, image_desc, &mut *scratch) {
                        Some(bytes) => Some(bytes),
                        None => {
                            sprintln!("[chainstub] slot read failed; ESP fallback");
                            load_esp_kernel(image, st)
                        }
                    }
                }
                BootSource::Esp => {
                    sprintln!("[chainstub] loading ESP kernel-x86_64");
                    load_esp_kernel(image, st)
                }
            }
        }
    }
}

fn allocate_bytes(st: &SystemTable<Boot>, len: usize) -> Option<&'static mut [u8]> {
    if len == 0 {
        return None;
    }
    let ptr = st
        .boot_services()
        .allocate_pages(
            AllocateType::AnyPages,
            MemoryType::LOADER_DATA,
            (len + 4095) / 4096,
        )
        .ok()? as *mut u8;
    unsafe { ptr::write_bytes(ptr, 0, len) };
    Some(unsafe { slice::from_raw_parts_mut(ptr, len) })
}

fn load_esp_kernel(image: Handle, st: &SystemTable<Boot>) -> Option<&'static mut [u8]> {
    let mut fs = locate_and_open_protocol::<SimpleFileSystem>(image, st)?;
    let mut root = fs.deref_mut().open_volume().ok()?;
    let mut name = [0u16; 32];
    let filename = CStr16::from_str_with_buf("kernel-x86_64", &mut name).ok()?;
    let handle = root.open(filename, FileMode::Read, FileAttribute::empty()).ok()?;
    let mut file = match handle.into_type().ok()? {
        uefi::proto::media::file::FileType::Regular(f) => f,
        _ => return None,
    };
    let mut info_buf = [0u8; 500];
    let info: &mut FileInfo = file.get_info(&mut info_buf).ok()?;
    let bytes = allocate_bytes(st, info.file_size() as usize)?;
    file.read(bytes).ok()?;
    Some(bytes)
}

fn open_device_path_protocol(
    image: Handle,
    st: &SystemTable<Boot>,
) -> Option<ScopedProtocol<DevicePath>> {
    let loaded = unsafe {
        st.boot_services().open_protocol::<LoadedImage>(
            OpenProtocolParams {
                handle: image,
                agent: image,
                controller: None,
            },
            OpenProtocolAttributes::GetProtocol,
        )
    };
    let device = loaded.ok()?.device();
    unsafe {
        st.boot_services().open_protocol::<DevicePath>(
            OpenProtocolParams {
                handle: device,
                agent: image,
                controller: None,
            },
            OpenProtocolAttributes::GetProtocol,
        )
        .ok()
    }
}

fn locate_and_open_protocol<P: ProtocolPointer>(
    image: Handle,
    st: &SystemTable<Boot>,
) -> Option<ScopedProtocol<P>> {
    let path = open_device_path_protocol(image, st)?;
    let mut device_path = &*path;
    let handle = st
        .boot_services()
        .locate_device_path::<P>(&mut device_path)
        .ok()?;
    unsafe {
        st.boot_services().open_protocol::<P>(
            OpenProtocolParams {
                handle,
                agent: image,
                controller: None,
            },
            OpenProtocolAttributes::GetProtocol,
        )
        .ok()
    }
}

fn create_page_tables(
    frame_allocator: &mut impl FrameAllocator<Size4KiB>,
    max_phys_addr: PhysAddr,
    frame_buffer: Option<&RawFrameBufferInfo>,
) -> bootloader_x86_64_common::PageTables {
    let phys_offset = VirtAddr::new(0);
    let bootloader_page_table = {
        let old_table = {
            let frame = x86_64::registers::control::Cr3::read().0;
            let ptr: *const PageTable = (phys_offset + frame.start_address().as_u64()).as_ptr();
            unsafe { &*ptr }
        };
        let new_frame = frame_allocator.allocate_frame().expect("no PML4 frame");
        let new_table: &mut PageTable = {
            let ptr: *mut PageTable = (phys_offset + new_frame.start_address().as_u64()).as_mut_ptr();
            unsafe {
                ptr.write(PageTable::new());
                &mut *ptr
            }
        };
        let end_addr = VirtAddr::new(max_phys_addr.as_u64() - 1);
        for p4 in 0..=usize::from(end_addr.p4_index()) {
            new_table[p4] = old_table[p4].clone();
        }
        if let Some(frame_buffer) = frame_buffer {
            let start = VirtAddr::new(frame_buffer.addr.as_u64());
            let end = start + frame_buffer.info.byte_len as u64;
            for p4 in usize::from(start.p4_index())..=usize::from(end.p4_index()) {
                new_table[p4] = old_table[p4].clone();
            }
        }
        unsafe {
            x86_64::registers::control::Cr3::write(
                new_frame,
                x86_64::registers::control::Cr3Flags::empty(),
            );
            OffsetPageTable::new(&mut *new_table, phys_offset)
        }
    };
    let (kernel_page_table, kernel_level_4_frame) = {
        let frame: PhysFrame = frame_allocator.allocate_frame().expect("no kernel PML4");
        let ptr = (phys_offset + frame.start_address().as_u64()).as_mut_ptr();
        unsafe { *ptr = PageTable::new() };
        let table = unsafe { &mut *ptr };
        (unsafe { OffsetPageTable::new(table, phys_offset) }, frame)
    };
    bootloader_x86_64_common::PageTables {
        bootloader: bootloader_page_table,
        kernel: kernel_page_table,
        kernel_level_4_frame,
    }
}

fn init_logger(
    image: Handle,
    st: &SystemTable<Boot>,
    config: &BootConfig,
) -> Option<RawFrameBufferInfo> {
    let handle = st.boot_services().get_handle_for_protocol::<GraphicsOutput>().ok()?;
    let mut gop = unsafe {
        st.boot_services().open_protocol::<GraphicsOutput>(
            OpenProtocolParams {
                handle,
                agent: image,
                controller: None,
            },
            OpenProtocolAttributes::Exclusive,
        )
        .ok()?
    };
    let mode = {
        let modes = gop.modes();
        match (
            config.frame_buffer.minimum_framebuffer_height.map(|v| v as usize),
            config.frame_buffer.minimum_framebuffer_width.map(|v| v as usize),
        ) {
            (Some(height), Some(width)) => modes
                .filter(|m| {
                    let r = m.info().resolution();
                    r.1 >= height && r.0 >= width
                })
                .last(),
            _ => None,
        }
    };
    if let Some(mode) = mode {
        gop.set_mode(&mode).ok()?;
    }
    let info = gop.current_mode_info();
    let mut framebuffer = gop.frame_buffer();
    let slice = unsafe { slice::from_raw_parts_mut(framebuffer.as_mut_ptr(), framebuffer.size()) };
    let fb_info = FrameBufferInfo {
        byte_len: framebuffer.size(),
        width: info.resolution().0,
        height: info.resolution().1,
        pixel_format: match info.pixel_format() {
            PixelFormat::Rgb => bootloader_api::info::PixelFormat::Rgb,
            PixelFormat::Bgr => bootloader_api::info::PixelFormat::Bgr,
            _ => return None,
        },
        bytes_per_pixel: 4,
        stride: info.stride(),
    };
    bootloader_x86_64_common::init_logger(
        slice,
        fb_info,
        config.log_level,
        config.frame_buffer_logging,
        config.serial_logging,
    );
    Some(RawFrameBufferInfo {
        addr: PhysAddr::new(framebuffer.as_mut_ptr() as u64),
        info: fb_info,
    })
}

#[panic_handler]
fn panic(info: &core::panic::PanicInfo) -> ! {
    sprintln!("[chainstub] PANIC: {}", info);
    loop {
        unsafe { core::arch::asm!("cli; hlt", options(nomem, nostack)) };
    }
}

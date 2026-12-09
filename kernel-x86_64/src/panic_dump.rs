//! Persistent panic/health snapshots for post-mortem from SemOS or another OS.
//!
//! A snapshot contains the 64 KiB framebuffer scrollback plus a short reason.
//! On GPT systems it lives at the end of the bounded SEMOS_STATE partition,
//! never at the physical disk end (which belongs to GPT backup metadata).
//! Legacy raw SemOS media retains the original final-130-sector layout.
//!
//! The panic handler writes here, and the trial health gate records its result
//! through the same channel. After automatic fallback, tier-0 code can use
//! SYS_PANICLOG / `paniclog` to read the record without an approval gate.
//!
//! # On-disk layout (relative to the selected persistence region)
//!
//! ```text
//!   block_count - 130   PanicHeader (one sector, 412 used of 512)
//!   block_count - 129   scrollback bytes 0..511    (chronological order)
//!   ...
//!   block_count -  2    scrollback bytes 65024..65535
//!   block_count -  1    reserved
//! ```
//!
//! `PanicHeader` (little-endian):
//! ```text
//!   [0..8]    magic = b"PANICLOG"
//!   [8..12]   version = 1u32
//!   [12..20]  tick at snapshot (kernel ticks since boot)
//!   [20..24]  scrollback_len: u32
//!   [24..28]  reason_len: u32
//!   [28..412] reason[384]
//! ```

use core::fmt::Write as _;
use core::ptr::read_volatile;

pub const PANIC_MAGIC: &[u8; 8] = b"PANICLOG";
pub const PANIC_VERSION: u32 = 1;
const REASON_MAX: usize = 384;
const SCROLLBACK_BYTES: usize = 64 * 1024;
const SCROLLBACK_SECTORS: u64 = (SCROLLBACK_BYTES / 512) as u64;
pub const TOTAL_DUMP_SECTORS: u64 = semos_srbl::PANIC_DUMP_SECTORS;
const _: () = assert!(TOTAL_DUMP_SECTORS == 1 + SCROLLBACK_SECTORS + 1);
const HEADER_USED_BYTES: usize = 8 + 4 + 8 + 4 + 4 + REASON_MAX;

const _: () = assert!(HEADER_USED_BYTES <= 512, "PanicHeader must fit in one sector");

static PANICKING: core::sync::atomic::AtomicBool = core::sync::atomic::AtomicBool::new(false);

pub fn enter_panic() {
    PANICKING.store(true, core::sync::atomic::Ordering::Release);
}

pub fn panicking() -> bool {
    PANICKING.load(core::sync::atomic::Ordering::Acquire)
}

/// Tiny `core::fmt::Write` adapter that writes into a fixed buffer. Used by
/// the panic handler to format `PanicInfo` without touching the heap.
pub struct BufWriter<'a> {
    pub buf: &'a mut [u8],
    pub n: usize,
}

impl core::fmt::Write for BufWriter<'_> {
    fn write_str(&mut self, s: &str) -> core::fmt::Result {
        let room = self.buf.len() - self.n;
        let take = s.len().min(room);
        self.buf[self.n..self.n + take].copy_from_slice(&s.as_bytes()[..take]);
        self.n += take;
        Ok(())
    }
}

/// Best-effort snapshot write. Returns the selected device name on success.
pub fn dump(reason: &[u8]) -> Option<&'static str> {
    use kernel_core::drivers::registry;

    if let Some(dev) = crate::persist_disk() {
        let name = dev.name();
        return if write_to(dev, name, reason) { Some(name) } else { None };
    }

    // Old raw-only installations have no bounded persistence region. Never
    // use this fallback on a GPT disk without SEMOS_STATE: its final sectors
    // are backup partition metadata, not a SemOS scratch area.
    for name in ["sata0", "nvme0", "usb0", "virtio0"] {
        let Some(dev) = registry::get_block(name) else {
            continue;
        };
        if is_gpt(dev) {
            crate::println!("[panic-dump] {}: GPT disk has no SEMOS_STATE; snapshot refused", name);
            continue;
        }
        if write_to(dev, name, reason) {
            return Some(name);
        }
    }
    None
}

fn is_gpt(dev: &dyn kernel_core::drivers::traits::BlockDevice) -> bool {
    if dev.block_size() != 512 || dev.block_count() < 2 {
        return false;
    }
    let mut sector = [0u8; 512];
    dev.read_blocks(1, &mut sector).is_ok() && &sector[..8] == b"EFI PART"
}

fn write_to(
    dev: &dyn kernel_core::drivers::traits::BlockDevice,
    name: &'static str,
    reason: &[u8],
) -> bool {
    let bs = dev.block_size();
    if bs != 512 {
        return false;
    }
    let blocks = dev.block_count();
    if blocks < TOTAL_DUMP_SECTORS + 1 {
        return false;
    }
    let start_lba = blocks - TOTAL_DUMP_SECTORS;

    let mut hdr = [0u8; 512];
    hdr[0..8].copy_from_slice(PANIC_MAGIC);
    hdr[8..12].copy_from_slice(&PANIC_VERSION.to_le_bytes());
    let tick = kernel_core::platform::ticks();
    hdr[12..20].copy_from_slice(&tick.to_le_bytes());
    let scrollback_len = read_scrollback_total();
    hdr[20..24].copy_from_slice(&(scrollback_len as u32).to_le_bytes());
    let reason_len = reason.len().min(REASON_MAX);
    hdr[24..28].copy_from_slice(&(reason_len as u32).to_le_bytes());
    hdr[28..28 + reason_len].copy_from_slice(&reason[..reason_len]);

    // Invalidate the old header, write data, then commit the new header last.
    // A torn snapshot therefore has no valid magic rather than mixing an old
    // header with a newer, partially written scrollback.
    let invalid = [0u8; 512];
    if dev.write_blocks(start_lba, &invalid).is_err() {
        crate::println!("[panic-dump] {}: header invalidation failed", name);
        return false;
    }
    for i in 0..SCROLLBACK_SECTORS {
        let mut sec = [0u8; 512];
        copy_scrollback_window(i as usize * 512, &mut sec);
        if dev.write_blocks(start_lba + 1 + i, &sec).is_err() {
            crate::println!("[panic-dump] {}: scrollback sector {} failed", name, i);
            return false;
        }
    }
    if dev.write_blocks(start_lba, &hdr).is_err() {
        crate::println!("[panic-dump] {}: header write failed", name);
        return false;
    }
    let _ = dev.flush();
    crate::println!(
        "[panic-dump] {} {} sectors written at LBA {}..{}; magic \"PANICLOG\"",
        name,
        TOTAL_DUMP_SECTORS,
        start_lba,
        start_lba + TOTAL_DUMP_SECTORS - 1
    );
    true
}

/// Read and sanitize the latest snapshot for the tier-0 diagnostic syscall.
/// Control bytes become '.' so stored output cannot inject terminal controls.
pub fn read_last() -> Option<alloc::vec::Vec<u8>> {
    use kernel_core::drivers::registry;

    if let Some(dev) = crate::persist_disk() {
        return read_from(dev);
    }
    for name in ["sata0", "nvme0", "usb0", "virtio0"] {
        let Some(dev) = registry::get_block(name) else {
            continue;
        };
        if is_gpt(dev) {
            continue;
        }
        if let Some(record) = read_from(dev) {
            return Some(record);
        }
    }
    None
}

fn read_from(dev: &dyn kernel_core::drivers::traits::BlockDevice) -> Option<alloc::vec::Vec<u8>> {
    if dev.block_size() != 512 || dev.block_count() < TOTAL_DUMP_SECTORS + 1 {
        return None;
    }
    let start_lba = dev.block_count() - TOTAL_DUMP_SECTORS;
    let mut hdr = [0u8; 512];
    dev.read_blocks(start_lba, &mut hdr).ok()?;
    if &hdr[..8] != PANIC_MAGIC
        || u32::from_le_bytes(hdr[8..12].try_into().ok()?) != PANIC_VERSION
    {
        return None;
    }
    let tick = u64::from_le_bytes(hdr[12..20].try_into().ok()?);
    let scrollback_len = u32::from_le_bytes(hdr[20..24].try_into().ok()?) as usize;
    let reason_len = u32::from_le_bytes(hdr[24..28].try_into().ok()?) as usize;
    if scrollback_len > SCROLLBACK_BYTES || reason_len > REASON_MAX {
        return None;
    }

    let mut out = alloc::string::String::new();
    let _ = writeln!(
        out,
        "PANICLOG version={} source={} lba={} tick={} scrollback_len={} reason_len={}",
        PANIC_VERSION,
        dev.name(),
        start_lba,
        tick,
        scrollback_len,
        reason_len
    );
    out.push_str("reason:\n");
    append_sanitized(&mut out, &hdr[28..28 + reason_len]);
    out.push_str("\n--- scrollback (oldest to newest) ---\n");

    let mut sector = [0u8; 512];
    let mut off = 0usize;
    while off < scrollback_len {
        dev.read_blocks(start_lba + 1 + (off / 512) as u64, &mut sector).ok()?;
        let take = (scrollback_len - off).min(512);
        append_sanitized(&mut out, &sector[..take]);
        off += take;
    }
    if !out.ends_with('\n') {
        out.push('\n');
    }
    Some(out.into_bytes())
}

fn append_sanitized(out: &mut alloc::string::String, bytes: &[u8]) {
    for &byte in bytes {
        match byte {
            b'\n' | b'\t' => out.push(byte as char),
            0x20..=0x7e => out.push(byte as char),
            _ => out.push('.'),
        }
    }
}

fn read_scrollback_total() -> usize {
    let head = crate::framebuffer::scrollback_head();
    (head as usize).min(SCROLLBACK_BYTES)
}

fn copy_scrollback_window(off: usize, out: &mut [u8; 512]) {
    let head = crate::framebuffer::scrollback_head();
    let recorded = (head as usize).min(SCROLLBACK_BYTES);
    if off >= recorded {
        return;
    }
    let oldest = head.wrapping_sub(recorded as u64);
    let take = (recorded - off).min(512);
    let buf_ptr = crate::framebuffer::scrollback_buf_ptr();
    for i in 0..take {
        let pos = ((oldest + (off as u64) + i as u64) as usize) & (SCROLLBACK_BYTES - 1);
        out[i] = unsafe { read_volatile(buf_ptr.add(pos)) };
    }
}

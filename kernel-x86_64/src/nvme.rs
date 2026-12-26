//! NVMe block-device driver (M9).
//!
//! Brings up an NVM Express controller on the PCI bus (class 0x01 / subclass
//! 0x08 / prog-if 0x02 — vendor-agnostic) and exposes namespace 1 as a
//! `BlockDevice` named `nvme0`, so `storage::snapshot` can use it like the
//! VirtIO disk. QEMU models NVMe (`-device nvme,drive=...`), so this is fully
//! testable here.
//!
//! Scope (v1): one admin queue pair + one I/O queue pair (qid 1), polled
//! completions (no MSI-X/interrupts), Identify Controller + Identify Namespace,
//! and single-block Read/Write via PRP1 (one LBA per command, like the VirtIO
//! driver — the BlockDevice layer loops for multi-block). Queues + buffers are
//! page-aligned BSS (contiguous physical memory, which NVMe DMA requires);
//! their physical addresses come from walking the active page tables.
//!
//! # MMIO register map (relative to BAR0/1, the 64-bit memory BAR)
//! | off    | reg  | meaning                                            |
//! |--------|------|----------------------------------------------------|
//! | 0x00   | CAP  | capabilities (MQES bits15:0, DSTRD bits35:32)      |
//! | 0x08   | VS   | version                                            |
//! | 0x14   | CC   | controller config (EN, IOSQES, IOCQES, MPS, CSS)   |
//! | 0x1C   | CSTS | status (RDY bit0, CFS bit1)                        |
//! | 0x24   | AQA  | admin queue attrs (ACQS bits27:16, ASQS bits11:0)  |
//! | 0x28   | ASQ  | admin submission queue base (phys)                 |
//! | 0x30   | ACQ  | admin completion queue base (phys)                 |
//! | 0x1000 | SQ0TDBL | doorbells start here; stride = 4 << DSTRD       |

use core::ptr::{read_volatile, write_volatile};
use crate::pci;
use crate::paging;
use crate::println;

// --- MMIO register offsets ---
mod reg {
    pub const CAP: u64 = 0x00;
    pub const CC: u64 = 0x14;
    pub const CSTS: u64 = 0x1C;
    pub const AQA: u64 = 0x24;
    pub const ASQ: u64 = 0x28;
    pub const ACQ: u64 = 0x30;
    pub const DOORBELL_BASE: u64 = 0x1000;
}

// CC register fields.
const CC_EN: u32 = 1 << 0;
// IOSQES=6 (2^6=64B), IOCQES=4 (2^4=16B), MPS=0 (4KiB), CSS=0 (NVM command set).
const CC_IOCQES: u32 = 4 << 20;
const CC_IOSQES: u32 = 6 << 16;
const CSTS_RDY: u32 = 1 << 0;

// NVMe opcodes.
const OP_DELETE_SQ: u32 = 0x00;
const OP_CREATE_SQ: u32 = 0x01;
const OP_CREATE_CQ: u32 = 0x05;
const OP_IDENTIFY: u32 = 0x06;
const OP_NVM_WRITE: u32 = 0x01;
const OP_NVM_READ: u32 = 0x02;

const MAX_ACTIVE_NAMESPACES: usize = 256;

const QDEPTH: usize = 8; // entries per queue (admin + I/O)
const SQE_BYTES: usize = 64;
const CQE_BYTES: usize = 16;
const IO_QID: u16 = 1;

// --- DMA-visible storage (page-aligned BSS = contiguous physical pages) ---
#[repr(C, align(4096))]
struct Page([u8; 4096]);

static mut ADMIN_SQ: Page = Page([0; 4096]); // 8 * 64 = 512B used
static mut ADMIN_CQ: Page = Page([0; 4096]); // 8 * 16 = 128B used
static mut IO_SQ: Page = Page([0; 4096]);
static mut IO_CQ: Page = Page([0; 4096]);
static mut IDENT: Page = Page([0; 4096]); // identify result buffer
static mut DATA: Page = Page([0; 4096]); // one-block scratch for read/write

// --- driver state ---
static mut MMIO: u64 = 0; // virtual base of the BAR (via phys_to_virt)
static mut DSTRD: u32 = 0;
static mut LBA_SIZE: usize = 512;
static mut NS_BLOCKS: u64 = 0;
static mut NS_ID: u32 = 0;

// per-queue ring cursors + expected completion phase
static mut ASQ_TAIL: u16 = 0;
static mut ACQ_HEAD: u16 = 0;
static mut ADMIN_PHASE: u16 = 1;
static mut IOSQ_TAIL: u16 = 0;
static mut IOCQ_HEAD: u16 = 0;
static mut IO_PHASE: u16 = 1;
static mut CID: u16 = 0;

#[inline]
unsafe fn rd32(off: u64) -> u32 {
    read_volatile((MMIO + off) as *const u32)
}
#[inline]
unsafe fn wr32(off: u64, v: u32) {
    write_volatile((MMIO + off) as *mut u32, v);
}
#[inline]
unsafe fn rd64(off: u64) -> u64 {
    let lo = read_volatile((MMIO + off) as *const u32) as u64;
    let hi = read_volatile((MMIO + off + 4) as *const u32) as u64;
    (hi << 32) | lo
}
#[inline]
unsafe fn wr64(off: u64, v: u64) {
    write_volatile((MMIO + off) as *mut u32, v as u32);
    write_volatile((MMIO + off + 4) as *mut u32, (v >> 32) as u32);
}

/// Doorbell offset for submission-queue `y` tail / completion-queue `y` head.
#[inline]
unsafe fn sq_doorbell(y: u16) -> u64 {
    reg::DOORBELL_BASE + (2 * y as u64) * (4 << DSTRD)
}
#[inline]
unsafe fn cq_doorbell(y: u16) -> u64 {
    reg::DOORBELL_BASE + (2 * y as u64 + 1) * (4 << DSTRD)
}

fn phys_of(page: *const Page) -> u64 {
    // Page-aligned BSS: the page's physical frame, walked from the active PML4.
    paging::walk_active_pml4(page as u64).unwrap_or(0)
}

/// Build a 64-byte submission entry from 16 dwords and copy it into `sq[slot]`.
unsafe fn write_sqe(sq: *mut Page, slot: usize, cdw: &[u32; 16]) {
    let base = (sq as *mut u8).add(slot * SQE_BYTES) as *mut u32;
    for (i, &w) in cdw.iter().enumerate() {
        write_volatile(base.add(i), w);
    }
}

/// Read the status (phase bit + status code) of completion entry `slot`.
/// Returns (phase, status_code).
unsafe fn read_cqe_status(cq: *const Page, slot: usize) -> (u16, u16) {
    let dw3 = read_volatile(((cq as *const u8).add(slot * CQE_BYTES + 12)) as *const u32);
    let status_field = (dw3 >> 16) as u16; // bits 31:16
    let phase = status_field & 1;
    let code = status_field >> 1;
    (phase, code)
}

/// Submit one command to the admin (`admin=true`) or I/O queue and poll its
/// completion. Returns the status code (0 = success), or 0xFFFF on timeout.
unsafe fn submit(admin: bool, mut cdw: [u32; 16]) -> u16 {
    CID = CID.wrapping_add(1);
    cdw[0] = (cdw[0] & 0x0000_FFFF) | ((CID as u32) << 16);

    let (sq, cq, tail, head, phase, qid) = if admin {
        (
            &raw mut ADMIN_SQ,
            &raw const ADMIN_CQ,
            &raw mut ASQ_TAIL,
            &raw mut ACQ_HEAD,
            &raw mut ADMIN_PHASE,
            0u16,
        )
    } else {
        (
            &raw mut IO_SQ,
            &raw const IO_CQ,
            &raw mut IOSQ_TAIL,
            &raw mut IOCQ_HEAD,
            &raw mut IO_PHASE,
            IO_QID,
        )
    };

    let slot = *tail as usize;
    write_sqe(sq, slot, &cdw);

    // Advance + ring the SQ tail doorbell.
    *tail = ((*tail + 1) % QDEPTH as u16) as u16;
    core::sync::atomic::fence(core::sync::atomic::Ordering::SeqCst);
    wr32(sq_doorbell(qid), *tail as u32);

    // Poll the completion queue at our current head for the expected phase.
    let chead = *head as usize;
    let mut spins: u64 = 0;
    loop {
        let (p, code) = read_cqe_status(cq, chead);
        if p == *phase {
            // Advance CQ head; flip phase on wrap; ring CQ head doorbell.
            let nh = (*head + 1) % QDEPTH as u16;
            if nh == 0 {
                *phase ^= 1;
            }
            *head = nh;
            wr32(cq_doorbell(qid), *head as u32);
            return code;
        }
        spins += 1;
        if spins > 200_000_000 {
            println!(
                "[nvme] completion timeout admin={} nsid={} cid={} phase={} chead={} tail={}",
                admin, unsafe { NS_ID }, unsafe { CID }, *phase, *head, *tail
            );
            return 0xFFFF;
        }
        core::hint::spin_loop();
    }
}

/// Initialize and identify the NVMe controller at `location`.
/// Returns false without releasing resources if bring-up fails. The caller may
/// retry with another controller only after `deinit_controller` succeeds.
pub fn init_at(location: pci::Location) -> bool {
    unsafe { NS_ID = 0; }

    location.enable_io_and_bus_master();

    let phys_base = match pci::mmio_bar64(location) {
        Some(base) => base,
        None => {
            println!("[nvme] BAR0 is I/O space; NVMe must be MMIO — abort");
            return false;
        }
    };
    unsafe { MMIO = paging::phys_to_virt(phys_base); }

    let cap = unsafe { rd64(reg::CAP) };
    let mqes = (cap & 0xFFFF) as u32 + 1;
    unsafe { DSTRD = ((cap >> 32) & 0xF) as u32; }
    println!(
        "[nvme] PCI {:02X}:{:02X}.{}  MMIO=0x{:016X}  MQES={}  DSTRD={}",
        location.bus, location.slot, location.func, phys_base, mqes, unsafe { DSTRD }
    );
    if QDEPTH as u32 > mqes {
        println!("[nvme] device max queue {} < our depth {} — abort", mqes, QDEPTH);
        return false;
    }

    unsafe {
        let cc = rd32(reg::CC);
        wr32(reg::CC, cc & !CC_EN);
        let mut spins = 0u64;
        while rd32(reg::CSTS) & CSTS_RDY != 0 {
            spins += 1;
            if spins > 200_000_000 {
                println!("[nvme] controller stuck ready during reset");
                return false;
            }
            core::hint::spin_loop();
        }

        let asq_phys = phys_of(&raw const ADMIN_SQ);
        let acq_phys = phys_of(&raw const ADMIN_CQ);
        if asq_phys == 0 || acq_phys == 0 {
            println!("[nvme] failed to translate admin queues to phys");
            return false;
        }
        let aqa = (((QDEPTH as u32 - 1) & 0xFFF) << 16) | ((QDEPTH as u32 - 1) & 0xFFF);
        wr32(reg::AQA, aqa);
        wr64(reg::ASQ, asq_phys);
        wr64(reg::ACQ, acq_phys);
        reset_queue_state();
        wr32(reg::CC, CC_IOCQES | CC_IOSQES | CC_EN);

        spins = 0;
        while rd32(reg::CSTS) & CSTS_RDY == 0 {
            spins += 1;
            if spins > 200_000_000 {
                println!(
                    "[nvme] controller never became ready (CSTS=0x{:08X})",
                    rd32(reg::CSTS)
                );
                return false;
            }
            core::hint::spin_loop();
        }
    }

    if !select_namespace() {
        return false;
    }
    if !create_io_queues() {
        return false;
    }

    println!(
        "[nvme] nvme0 ready: nsid {} = {} blocks of {} B ({} MiB)",
        unsafe { NS_ID },
        unsafe { NS_BLOCKS },
        unsafe { LBA_SIZE },
        unsafe { NS_BLOCKS * LBA_SIZE as u64 } / (1024 * 1024),
    );
    true
}

unsafe fn reset_queue_state() {
    for page in [
        &raw mut ADMIN_SQ,
        &raw mut ADMIN_CQ,
        &raw mut IO_SQ,
        &raw mut IO_CQ,
    ] {
        core::ptr::write_bytes(page.cast::<u8>(), 0, 4096);
    }
    ASQ_TAIL = 0;
    ACQ_HEAD = 0;
    ADMIN_PHASE = 1;
    IOSQ_TAIL = 0;
    IOCQ_HEAD = 0;
    IO_PHASE = 1;
    CID = 0;
    core::sync::atomic::fence(core::sync::atomic::Ordering::SeqCst);
}

/// Disable the active controller. I/O queues are controller-relative and are
/// discarded by the next controller reset.
fn deinit_controller() {
    unsafe {
        if MMIO != 0 {
            let cc = rd32(reg::CC);
            wr32(reg::CC, cc & !CC_EN);
            let mut spins = 0u64;
            while rd32(reg::CSTS) & CSTS_RDY != 0 && spins < 200_000_000 {
                spins += 1;
                core::hint::spin_loop();
            }
        }
    }
}

/// Probe controller-by-controller and register the first namespace whose GPT
/// contains a SemOS state partition.
pub fn init_and_register() -> bool {
    let mut locations = [None; 8];
    let mut count = 0usize;
    pci::locations_by_class_any_bus(0x01, 0x08, 0x02, |location| {
        if count < locations.len() {
            locations[count] = Some(location);
            count += 1;
        }
    });

    if count == 0 {
        println!("[nvme] no NVMe controllers on any PCI bus");
        return false;
    }
    println!("[nvme] {} controller(s) found", count);

    for (index, location) in locations.iter().take(count).enumerate() {
        let Some(location) = location else { continue };
        println!(
            "[nvme] probing controller {}/{} at PCI {:02X}:{:02X}.{}",
            index + 1, count, location.bus, location.slot, location.func
        );
        if !init_at(*location) {
            println!("[nvme] controller {}/{} unusable", index + 1, count);
            deinit_controller();
            continue;
        }

        if let Some((first, blocks)) =
            kernel_core::drivers::partition::find_named_partition(
                &NVME,
                kernel_core::drivers::partition::SEMOS_STATE_PART_NAME,
            ) {
            println!(
                "[nvme] selected controller {}/{} (SEMOS_STATE first={} blocks={})",
                index + 1,
                count,
                first,
                blocks
            );
            return register_with_kernel_core();
        }

        println!("[nvme] controller {}/{} has no SEMOS_STATE", index + 1, count);
        deinit_controller();
    }

    println!("[nvme] no namespace contains SEMOS_STATE");
    false
}

pub fn init() -> bool {
    pci::find_by_class_any_bus(0x01, 0x08, 0x02)
        .map(init_at)
        .unwrap_or_else(|| {
            println!("[nvme] no NVMe controller on any PCI bus");
            false
        })
}

/// Select the first attachable namespace and publish its geometry.
fn select_namespace() -> bool {
    unsafe {
        println!("[nvme] identify nsid 1");
        NS_ID = 1;
        if identify_namespace() {
            return true;
        }
    }

    let active = match active_namespace_ids() {
        Some(ids) => ids,
        None => {
            println!("[nvme] Identify active namespace list failed");
            return false;
        }
    };
    let present = active.iter().filter(|&&nsid| nsid != 0).count();
    println!("[nvme] active namespace IDs: {:?} ({} non-zero)", active, present);
    if present == 0 {
        return false;
    }

    // An inactive nsid 1 can still appear in the active-list bitmap on some
    // controllers, but identify has already rejected it above.
    unsafe {
        for &nsid in active.iter() {
            if nsid == 0 || nsid == 1 {
                continue;
            }
            NS_ID = nsid;
            if identify_namespace() && namespace_capacity().is_some() {
                return true;
            }
        }
        NS_ID = 0;
    }
    false
}

/// Return `(NSZE, NCAP)` for the currently selected namespace, or `None` when
/// the identify result is impossible or reports no capacity.
fn namespace_capacity() -> Option<(u64, u64)> {
    unsafe {
        let nsze = u64::from_le_bytes(IDENT.0[0..8].try_into().ok()?);
        let ncap = u64::from_le_bytes(IDENT.0[8..16].try_into().ok()?);
        if nsze == 0 || ncap == 0 {
            return None;
        }
        Some((nsze, ncap))
    }
}

/// Read the controller's active namespace ID list.
fn active_namespace_ids() -> Option<[u32; MAX_ACTIVE_NAMESPACES]> {
    unsafe {
        let ident_phys = phys_of(&raw const IDENT);
        for byte in IDENT.0.iter_mut() {
            *byte = 0;
        }

        let mut cdw = [0u32; 16];
        cdw[0] = OP_IDENTIFY;
        cdw[1] = 0;
        cdw[6] = ident_phys as u32;
        cdw[7] = (ident_phys >> 32) as u32;
        cdw[10] = 2;
        if submit(true, cdw) != 0 {
            return None;
        }

        let mut ids = [0u32; MAX_ACTIVE_NAMESPACES];
        for (output, value) in ids.iter_mut().zip(IDENT.0.chunks_exact(4)) {
            *output = u32::from_le_bytes(value.try_into().ok()?);
        }
        Some(ids)
    }
}

/// Identify one namespace and pull NSZE (block count) + the active LBA format's
/// block size out of the 4 KiB result.
fn identify_namespace() -> bool {
    unsafe {
        let ident_phys = phys_of(&raw const IDENT);
        for byte in IDENT.0.iter_mut() {
            *byte = 0;
        }
        let mut cdw = [0u32; 16];
        cdw[0] = OP_IDENTIFY;
        cdw[1] = NS_ID;
        cdw[6] = ident_phys as u32;
        cdw[7] = (ident_phys >> 32) as u32;
        cdw[10] = 0;
        let code = submit(true, cdw);
        if code != 0 {
            println!("[nvme] Identify Namespace failed (status 0x{:X})", code);
            return false;
        }

        let buf = &IDENT.0;
        let nsze = u64::from_le_bytes(buf[0..8].try_into().unwrap());
        let ncap = u64::from_le_bytes(buf[8..16].try_into().unwrap());
        if nsze == 0 || ncap == 0 {
            println!("[nvme] nsid {} is inactive (nsze={} ncap={})", NS_ID, nsze, ncap);
            return false;
        }
        let flbas = (buf[26] & 0x0F) as usize;
        let lbads = buf[128 + flbas * 4 + 2] as u32;
        let lba_size = 1usize << lbads;
        NS_BLOCKS = nsze;
        LBA_SIZE = if lba_size >= 512 && lba_size <= 4096 { lba_size } else { 512 };
        true
    }
}

/// Create the I/O completion queue, then its matching submission queue.
fn create_io_queues() -> bool {
    unsafe {
        let iocq_phys = phys_of(&raw const IO_CQ);
        let iosq_phys = phys_of(&raw const IO_SQ);
        if iocq_phys == 0 || iosq_phys == 0 {
            println!("[nvme] failed to translate I/O queues to phys");
            return false;
        }
        let qsm1 = (QDEPTH as u32 - 1) << 16;

        let mut cdw = [0u32; 16];
        cdw[0] = OP_CREATE_CQ;
        cdw[6] = iocq_phys as u32;
        cdw[7] = (iocq_phys >> 32) as u32;
        cdw[10] = qsm1 | IO_QID as u32;
        cdw[11] = 1;
        if submit(true, cdw) != 0 {
            println!("[nvme] Create I/O CQ failed");
            return false;
        }

        let mut cdw = [0u32; 16];
        cdw[0] = OP_CREATE_SQ;
        cdw[6] = iosq_phys as u32;
        cdw[7] = (iosq_phys >> 32) as u32;
        cdw[10] = qsm1 | IO_QID as u32;
        cdw[11] = 1 | ((IO_QID as u32) << 16);
        if submit(true, cdw) != 0 {
            println!("[nvme] Create I/O SQ failed");
            return false;
        }
        true
    }
}

/// Read/write one LBA through the shared DMA scratch page.
unsafe fn rw_one(lba: u64, write: bool) -> bool {
    let data_phys = phys_of(&raw const DATA);
    let blocks = 1u32;
    let mut cdw = [0u32; 16];
    cdw[0] = if write { OP_NVM_WRITE } else { OP_NVM_READ };
    cdw[1] = NS_ID;
    cdw[6] = data_phys as u32;
    cdw[7] = (data_phys >> 32) as u32;
    cdw[10] = lba as u32;
    cdw[11] = (lba >> 32) as u32;
    cdw[12] = (blocks - 1) | 1 << 31;
    submit(false, cdw) == 0
}

// ============================================================================
// BlockDevice impl + registry
// ============================================================================

use kernel_core::drivers::traits::{BlockDevice, DriverError, DriverResult};

pub struct Nvme;

impl BlockDevice for Nvme {
    fn read_blocks(&self, block: u64, buf: &mut [u8]) -> DriverResult<()> {
        let bs = unsafe { LBA_SIZE };
        if buf.len() < bs {
            return Err(DriverError::BufferTooSmall);
        }
        let blocks = buf.len() / bs;
        for offset in 0..blocks {
            unsafe {
                if !rw_one(block + offset as u64, false) {
                    return Err(DriverError::IoError);
                }
                let start = offset * bs;
                core::ptr::copy_nonoverlapping(DATA.0.as_ptr(), buf[start..].as_mut_ptr(), bs);
            }
        }
        Ok(())
    }

    fn write_blocks(&self, block: u64, buf: &[u8]) -> DriverResult<()> {
        let bs = unsafe { LBA_SIZE };
        if buf.len() < bs {
            return Err(DriverError::BufferTooSmall);
        }
        let blocks = buf.len() / bs;
        for offset in 0..blocks {
            unsafe {
                let start = offset * bs;
                core::ptr::copy_nonoverlapping(buf[start..].as_ptr(), DATA.0.as_mut_ptr(), bs);
                if !rw_one(block + offset as u64, true) {
                    return Err(DriverError::IoError);
                }
            }
        }
        Ok(())
    }

    fn block_size(&self) -> usize {
        unsafe { LBA_SIZE }
    }
    fn block_count(&self) -> u64 {
        unsafe { NS_BLOCKS }
    }
    fn name(&self) -> &'static str {
        "nvme0"
    }
}

pub static NVME: Nvme = Nvme;

/// Register the selected NVMe namespace with kernel-core.
pub fn register_with_kernel_core() -> bool {
    kernel_core::drivers::registry::register_block("nvme0", &NVME)
}

/// Block count of the selected namespace.
pub fn block_count() -> u64 {
    unsafe { NS_BLOCKS }
}

const _: u32 = OP_DELETE_SQ;

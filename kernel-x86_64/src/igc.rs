//! Minimal polled Intel I225-LM driver using the igc register and descriptor layout.

use core::sync::atomic::{fence, AtomicU64, Ordering};
use crate::pci;
use crate::paging;
use kernel_core::drivers::traits::{NetDevice, DriverError, DriverResult};

const INTEL_VENDOR_ID: u16 = 0x8086;
const I225LM_DEVICE_ID: u16 = 0x15f2;
const RING_SIZE: usize = 256;
const RX_BUFFER_SIZE: usize = 2048;
const TX_BUFFER_SIZE: usize = 2048;

mod reg {
    pub const CTRL: u32 = 0x00000;
    pub const STATUS: u32 = 0x00008;
    pub const CTRL_EXT: u32 = 0x00018;
    pub const RCTL: u32 = 0x00100;
    pub const TCTL: u32 = 0x00400;
    pub const IMC: u32 = 0x0150C;
    pub const RXPBS: u32 = 0x02404;
    pub const TXPBS: u32 = 0x03404;
    pub const RXCSUM: u32 = 0x05000;
    pub const MRQC: u32 = 0x05818;
    pub const MTA: u32 = 0x05200;
    pub const RAL0: u32 = 0x05400;
    pub const RAH0: u32 = 0x05404;
    pub const UTA: u32 = 0x0A000;
    pub const SRRCTL0: u32 = 0x0C00C;
    pub const RXDCTL0: u32 = 0x0C028;
    pub const TXDCTL0: u32 = 0x0E028;
    pub const TPT: u32 = 0x040D4;
    pub const GPTC: u32 = 0x04080;
    pub const RNBC: u32 = 0x040A0;
}

const fn rx_reg(offset: u32) -> u32 {
    0x0C000 + offset
}

const fn tx_reg(offset: u32) -> u32 {
    0x0E000 + offset
}

mod ctrl {
    pub const RST: u32 = 1 << 26;
    pub const SLU: u32 = 1 << 6;
    pub const DRV_LOAD: u32 = 1 << 28;
}

mod status {
    pub const LU: u32 = 1 << 1;
    pub const FD: u32 = 1 << 0;
    pub const SPEED: u32 = (0b11 << 6) | (1 << 22);
}

#[repr(C)]
#[derive(Copy, Clone)]
struct RxDesc {
    pkt_addr: u64,
    hdr_addr: u64,
}

#[repr(C)]
#[derive(Copy, Clone)]
struct RxWriteback {
    lower: u64,
    status_error: u32,
    length: u16,
    vlan: u16,
}

#[repr(C)]
#[derive(Copy, Clone)]
struct TxDesc {
    buffer_addr: u64,
    cmd_type_len: u32,
    olinfo_status: u32,
}

#[repr(C, align(4096))]
struct RxDescRing([RxDesc; RING_SIZE]);

#[repr(C, align(4096))]
struct TxDescRing([TxDesc; RING_SIZE]);

#[repr(C, align(4096))]
struct RxBuffers([[u8; RX_BUFFER_SIZE]; RING_SIZE]);

#[repr(C, align(4096))]
struct TxBuffer([u8; TX_BUFFER_SIZE]);

static mut RX_RING: RxDescRing = RxDescRing([RxDesc { pkt_addr: 0, hdr_addr: 0 }; RING_SIZE]);
static mut TX_RING: TxDescRing = TxDescRing([TxDesc {
    buffer_addr: 0,
    cmd_type_len: 0,
    olinfo_status: 0,
}; RING_SIZE]);
static mut RX_BUFFERS: RxBuffers = RxBuffers([[0; RX_BUFFER_SIZE]; RING_SIZE]);
static mut TX_BUFFER: TxBuffer = TxBuffer([0; TX_BUFFER_SIZE]);

static mut MMIO_BASE: u64 = 0;
static mut MMIO_PHYS: u64 = 0;
static mut MAC: [u8; 6] = [0; 6];
static mut RX_CLEAN: usize = 0;
static mut RX_FREE: usize = 0;
static mut TX_SUBMIT: usize = 0;
static mut TX_RECLAIM: usize = 0;
static mut TX_BUFFER_PHYS: u64 = 0;
static mut RX_BUFFER_PHYS: [u64; RING_SIZE] = [0; RING_SIZE];
static mut RX_RING_PHYS: u64 = 0;
static mut TX_RING_PHYS: u64 = 0;

static TX_CALLS: AtomicU64 = AtomicU64::new(0);
static TX_OK: AtomicU64 = AtomicU64::new(0);
static TX_DROPS: AtomicU64 = AtomicU64::new(0);
static TX_TIMEOUTS: AtomicU64 = AtomicU64::new(0);
static RX_CALLS: AtomicU64 = AtomicU64::new(0);
static RX_OK: AtomicU64 = AtomicU64::new(0);
static RX_WOULDBLOCK: AtomicU64 = AtomicU64::new(0);
static RX_BAD_DESC: AtomicU64 = AtomicU64::new(0);
static TX_DHCP: AtomicU64 = AtomicU64::new(0);
static RX_DHCP: AtomicU64 = AtomicU64::new(0);
static RX_IPV4: AtomicU64 = AtomicU64::new(0);
static RX_ARP: AtomicU64 = AtomicU64::new(0);
static RX_OTHER: AtomicU64 = AtomicU64::new(0);
static RX_UNICAST: AtomicU64 = AtomicU64::new(0);
static RX_BROADCAST: AtomicU64 = AtomicU64::new(0);
static RX_MULTICAST: AtomicU64 = AtomicU64::new(0);
static RX_TO_US: AtomicU64 = AtomicU64::new(0);
static RX_ARP_REQUEST: AtomicU64 = AtomicU64::new(0);
static TX_DHCP_TYPES: AtomicU64 = AtomicU64::new(0);
static RX_DHCP_TYPES: AtomicU64 = AtomicU64::new(0);
static TX_DHCP_XID: AtomicU64 = AtomicU64::new(0);
static RX_DHCP_XID: AtomicU64 = AtomicU64::new(0);
static TX_ARP_REQUEST: AtomicU64 = AtomicU64::new(0);
static RX_ARP_REPLY: AtomicU64 = AtomicU64::new(0);
static TX_DNS: AtomicU64 = AtomicU64::new(0);
static RX_DNS: AtomicU64 = AtomicU64::new(0);
static TX_TCP_SYN: AtomicU64 = AtomicU64::new(0);
static RX_TCP_SYNACK: AtomicU64 = AtomicU64::new(0);
static RX_TCP_RST: AtomicU64 = AtomicU64::new(0);

fn is_dhcp(frame: &[u8]) -> bool {
    if frame.len() < 42 || frame[12..14] != [0x08, 0x00] || frame[23] != 17 {
        return false;
    }
    let ihl = (frame[14] as usize & 0x0F) * 4;
    if ihl < 20 || frame.len() < 14 + ihl + 8 {
        return false;
    }
    let udp = 14 + ihl;
    let src = u16::from_be_bytes([frame[udp], frame[udp + 1]]);
    let dst = u16::from_be_bytes([frame[udp + 2], frame[udp + 3]]);
    (src == 68 && dst == 67) || (src == 67 && dst == 68)
}

fn dhcp_info(frame: &[u8]) -> Option<(u8, u32)> {
    if !is_dhcp(frame) {
        return None;
    }
    let ihl = (frame[14] as usize & 0x0F) * 4;
    let dhcp = 14 + ihl + 8;
    if frame.len() < dhcp + 240 || frame[dhcp + 236..dhcp + 240] != [99, 130, 83, 99] {
        return None;
    }
    let xid = u32::from_be_bytes([
        frame[dhcp + 4], frame[dhcp + 5], frame[dhcp + 6], frame[dhcp + 7],
    ]);
    let mut pos = dhcp + 240;
    while pos < frame.len() {
        let code = frame[pos];
        pos += 1;
        if code == 255 {
            break;
        }
        if code == 0 {
            continue;
        }
        let len = *frame.get(pos)? as usize;
        pos += 1;
        if pos + len > frame.len() {
            return None;
        }
        if code == 53 && len == 1 {
            return Some((frame[pos], xid));
        }
        pos += len;
    }
    None
}

fn account_ip(frame: &[u8], transmit: bool) {
    if frame.len() < 34 {
        return;
    }
    let ihl = (frame[14] as usize & 0x0F) * 4;
    if ihl < 20 || frame.len() < 14 + ihl {
        return;
    }
    let payload = 14 + ihl;
    match frame[23] {
        17 if frame.len() >= payload + 8 => {
            let src = u16::from_be_bytes([frame[payload], frame[payload + 1]]);
            let dst = u16::from_be_bytes([frame[payload + 2], frame[payload + 3]]);
            if src == 53 || dst == 53 {
                if transmit {
                    TX_DNS.fetch_add(1, Ordering::Relaxed);
                } else {
                    RX_DNS.fetch_add(1, Ordering::Relaxed);
                }
            }
        }
        6 if frame.len() >= payload + 14 => {
            let flags = frame[payload + 13];
            if transmit && flags & 0x02 != 0 {
                TX_TCP_SYN.fetch_add(1, Ordering::Relaxed);
            } else if !transmit && flags & 0x12 == 0x12 {
                RX_TCP_SYNACK.fetch_add(1, Ordering::Relaxed);
            } else if !transmit && flags & 0x04 != 0 {
                RX_TCP_RST.fetch_add(1, Ordering::Relaxed);
            }
        }
        _ => {}
    }
}

fn account_tx(frame: &[u8]) {
    if is_dhcp(frame) {
        TX_DHCP.fetch_add(1, Ordering::Relaxed);
        if let Some((kind, xid)) = dhcp_info(frame) {
            TX_DHCP_TYPES.fetch_or(1u64 << kind, Ordering::Relaxed);
            TX_DHCP_XID.store(xid as u64, Ordering::Relaxed);
        }
    }
    if frame.len() >= 14 {
        match u16::from_be_bytes([frame[12], frame[13]]) {
            0x0800 => account_ip(frame, true),
            0x0806 if frame.len() >= 22
                && u16::from_be_bytes([frame[20], frame[21]]) == 1 =>
            {
                TX_ARP_REQUEST.fetch_add(1, Ordering::Relaxed);
            }
            _ => {}
        }
    }
}

fn account_rx(frame: &[u8]) {
    if frame.len() >= 6 {
        let dst = &frame[..6];
        if dst == &[0xFF; 6] {
            RX_BROADCAST.fetch_add(1, Ordering::Relaxed);
        } else if frame[0] & 1 != 0 {
            RX_MULTICAST.fetch_add(1, Ordering::Relaxed);
        } else {
            RX_UNICAST.fetch_add(1, Ordering::Relaxed);
        }
        if dst == &mac_address() {
            RX_TO_US.fetch_add(1, Ordering::Relaxed);
        }
    }
    if is_dhcp(frame) {
        RX_DHCP.fetch_add(1, Ordering::Relaxed);
        if let Some((kind, xid)) = dhcp_info(frame) {
            RX_DHCP_TYPES.fetch_or(1u64 << kind, Ordering::Relaxed);
            RX_DHCP_XID.store(xid as u64, Ordering::Relaxed);
        }
    }
    if frame.len() < 14 {
        RX_OTHER.fetch_add(1, Ordering::Relaxed);
    } else {
        match u16::from_be_bytes([frame[12], frame[13]]) {
            0x0800 => {
                RX_IPV4.fetch_add(1, Ordering::Relaxed);
                account_ip(frame, false);
            }
            0x0806 => {
                RX_ARP.fetch_add(1, Ordering::Relaxed);
                if frame.len() >= 22 {
                    match u16::from_be_bytes([frame[20], frame[21]]) {
                        1 => { RX_ARP_REQUEST.fetch_add(1, Ordering::Relaxed); }
                        2 => { RX_ARP_REPLY.fetch_add(1, Ordering::Relaxed); }
                        _ => {}
                    }
                }
            }
            _ => {
                RX_OTHER.fetch_add(1, Ordering::Relaxed);
            }
        };
    }
}

#[inline]
unsafe fn rd32(offset: u32) -> u32 {
    core::ptr::read_volatile((MMIO_BASE + offset as u64) as *const u32)
}

#[inline]
unsafe fn wr32(offset: u32, value: u32) {
    core::ptr::write_volatile((MMIO_BASE + offset as u64) as *mut u32, value);
}

fn find_i225() -> Option<pci::Location> {
    for bus in 0..=u8::MAX {
        for slot in 0..32u8 {
            let loc0 = pci::Location { bus, slot, func: 0 };
            if loc0.vendor_id() == 0xFFFF {
                continue;
            }
            let header_type = (pci::read_u32(bus, slot, 0, 0x0C) >> 16) as u8;
            let functions = if header_type & 0x80 != 0 { 8 } else { 1 };
            for func in 0..functions {
                let loc = pci::Location { bus, slot, func };
                if loc.vendor_id() == INTEL_VENDOR_ID && loc.device_id() == I225LM_DEVICE_ID {
                    return Some(loc);
                }
            }
        }
    }
    None
}

fn sleep_ms(ms: u64) {
    let ticks_needed = (ms * kernel_core::scheduler::SCHEDULER_TICK_HZ).div_ceil(1000) + 1;
    let end = kernel_core::platform::ticks() + ticks_needed;
    while kernel_core::platform::ticks() < end {
        if crate::keyboard::abort_requested() {
            return;
        }
        core::hint::spin_loop();
    }
}

pub fn init() -> bool {
    let loc = match find_i225() {
        Some(loc) => loc,
        None => return false,
    };
    loc.enable_io_and_bus_master();
    let phys_base = match pci::mmio_bar64(loc) {
        Some(base) => base,
        None => {
            crate::println!("[igc] BAR0 is I/O space; MMIO required");
            return false;
        }
    };
    let mmio = paging::phys_to_virt(phys_base);
    if !paging::ensure_kernel_mapped(mmio, phys_base, 0x20000, paging::mapping_attrs_4k(mmio)) {
        crate::println!("[igc] failed to map MMIO window at physical 0x{:X}", phys_base);
        return false;
    }
    unsafe {
        MMIO_PHYS = phys_base;
        MMIO_BASE = mmio;
    }
    crate::println!("[igc] I225-LM PCI {:02X}:{:02X}.{} MMIO=0x{:016X}",
        loc.bus, loc.slot, loc.func, phys_base);

    unsafe {
        wr32(reg::RCTL, 0);
        wr32(reg::TCTL, 1 << 3);
        wr32(reg::IMC, 0xFFFF_FFFF);
        let ctrl = rd32(reg::CTRL);
        wr32(reg::CTRL, ctrl | ctrl::RST);
        sleep_ms(20);
        let deadline = kernel_core::platform::ticks() + kernel_core::scheduler::SCHEDULER_TICK_HZ;
        while rd32(reg::CTRL) & ctrl::RST != 0 {
            if kernel_core::platform::ticks() >= deadline {
                crate::println!("[igc] reset did not clear within 1s");
                return false;
            }
            sleep_ms(2);
        }
        wr32(reg::IMC, 0xFFFF_FFFF);
        wr32(reg::CTRL_EXT, rd32(reg::CTRL_EXT) | ctrl::DRV_LOAD);
        wr32(reg::CTRL, rd32(reg::CTRL) | ctrl::SLU);
        wr32(reg::RXPBS, 34 | (2 << 6));
        wr32(reg::TXPBS, 20 | (4 << 24));

        let low = rd32(reg::RAL0);
        let high = rd32(reg::RAH0);
        MAC[0] = low as u8;
        MAC[1] = (low >> 8) as u8;
        MAC[2] = (low >> 16) as u8;
        MAC[3] = (low >> 24) as u8;
        MAC[4] = high as u8;
        MAC[5] = (high >> 8) as u8;
        wr32(reg::RAL0, low);
        let _ = rd32(reg::STATUS);
        wr32(reg::RAH0, (high & 0xFFFF) | 0x8000_0000);
        let _ = rd32(reg::STATUS);
        for i in 1..16u32 {
            wr32(reg::RAL0 + i * 8, 0);
            wr32(reg::RAH0 + i * 8, 0);
        }
        for i in 0..128u32 {
            wr32(reg::MTA + i * 4, 0);
            wr32(reg::UTA + i * 4, 0);
        }
    }
    let mac = mac_address();
    crate::println!("[igc] MAC {:02X}:{:02X}:{:02X}:{:02X}:{:02X}:{:02X}",
        mac[0], mac[1], mac[2], mac[3], mac[4], mac[5]);

    if !init_rings() {
        return false;
    }
    enable_rx_tx();
    crate::println!("[igc] link {} status=0x{:08X}",
        if link_up() { "UP" } else { "DOWN" }, unsafe { rd32(reg::STATUS) });
    true
}

pub fn is_initialized() -> bool {
    unsafe { MMIO_BASE != 0 }
}

fn init_rings() -> bool {
    let resolve = |virt: u64| paging::walk_active_pml4(virt);
    unsafe {
        let rx_virt = (&raw const RX_RING) as u64;
        RX_RING_PHYS = match resolve(rx_virt) {
            Some(phys) if phys & 0xFFF == 0 => phys,
            _ => {
                crate::println!("[igc] RX ring physical translation failed");
                return false;
            }
        };
        let tx_virt = (&raw const TX_RING) as u64;
        TX_RING_PHYS = match resolve(tx_virt) {
            Some(phys) if phys & 0xFFF == 0 => phys,
            _ => {
                crate::println!("[igc] TX ring physical translation failed");
                return false;
            }
        };
        wr32(rx_reg(0x00), RX_RING_PHYS as u32);
        wr32(rx_reg(0x04), (RX_RING_PHYS >> 32) as u32);
        wr32(rx_reg(0x08), (RING_SIZE * core::mem::size_of::<RxDesc>()) as u32);
        wr32(rx_reg(0x10), 0);
        wr32(rx_reg(0x18), 0);
        wr32(tx_reg(0x00), TX_RING_PHYS as u32);
        wr32(tx_reg(0x04), (TX_RING_PHYS >> 32) as u32);
        wr32(tx_reg(0x08), (RING_SIZE * core::mem::size_of::<TxDesc>()) as u32);
        wr32(tx_reg(0x10), 0);
        wr32(tx_reg(0x18), 0);

        let rx_base = (&raw const RX_BUFFERS) as u64;
        for i in 0..RING_SIZE {
            let virt = rx_base + (i * RX_BUFFER_SIZE) as u64;
            let phys = match resolve(virt & !0xFFF) {
                Some(phys) => phys + (virt & 0xFFF),
                None => {
                    crate::println!("[igc] RX buffer {} physical translation failed", i);
                    return false;
                }
            };
            RX_BUFFER_PHYS[i] = phys;
            RX_RING.0[i].pkt_addr = phys;
            RX_RING.0[i].hdr_addr = 0;
        }
        let tx_virt = (&raw const TX_BUFFER) as u64;
        TX_BUFFER_PHYS = match resolve(tx_virt & !0xFFF) {
            Some(phys) => phys + (tx_virt & 0xFFF),
            None => {
                crate::println!("[igc] TX buffer physical translation failed");
                return false;
            }
        };
        RX_CLEAN = 0;
        RX_FREE = RING_SIZE - 1;
        TX_SUBMIT = 0;
        TX_RECLAIM = 0;
    }
    true
}

fn enable_rx_tx() {
    unsafe {
        wr32(reg::MRQC, 0);
        wr32(reg::RXDCTL0, 0);
        wr32(reg::TXDCTL0, 0);
        wr32(reg::SRRCTL0, (1 << 25) | (4 << 8) | 2);
        wr32(reg::RXDCTL0, 8 | (8 << 8) | (4 << 16) | (1 << 25));
        wr32(reg::TXDCTL0, 8 | (1 << 8) | (16 << 16) | (1 << 25));
        wr32(rx_reg(0x18), (RING_SIZE - 1) as u32);

        let mut rctl = rd32(reg::RCTL);
        rctl &= !((0b11 << 16) | 0b11 | (1 << 2) | 0xC0);
        rctl |= (1 << 1) | (1 << 15) | (1 << 5) | (1 << 26);
        wr32(reg::RCTL, rctl);
        wr32(reg::RXCSUM, rd32(reg::RXCSUM) | (1 << 13));

        let mut tctl = rd32(reg::TCTL);
        tctl &= !(0xFF << 4);
        tctl |= (1 << 1) | (1 << 3) | (15 << 4) | (1 << 24);
        wr32(reg::TCTL, tctl);
        fence(Ordering::SeqCst);
    }
}

unsafe fn tx_done(index: usize) -> bool {
    core::ptr::read_volatile(&TX_RING.0[index].olinfo_status) & 1 != 0
}

pub fn send_frame(frame: &[u8]) -> bool {
    TX_CALLS.fetch_add(1, Ordering::Relaxed);
    account_tx(frame);
    if frame.len() > TX_BUFFER_SIZE || unsafe { MMIO_BASE == 0 } {
        TX_DROPS.fetch_add(1, Ordering::Relaxed);
        return false;
    }
    unsafe {
        while TX_RECLAIM != TX_SUBMIT {
            if !tx_done(TX_RECLAIM) {
                break;
            }
            TX_RECLAIM = (TX_RECLAIM + 1) % RING_SIZE;
        }
        if (TX_SUBMIT + 1) % RING_SIZE == TX_RECLAIM {
            TX_DROPS.fetch_add(1, Ordering::Relaxed);
            return false;
        }
        let tx = (&raw mut TX_BUFFER) as *mut u8;
        core::ptr::copy_nonoverlapping(frame.as_ptr(), tx, frame.len());
        let index = TX_SUBMIT;
        TX_RING.0[index].buffer_addr = TX_BUFFER_PHYS;
        TX_RING.0[index].cmd_type_len = 0x0030_0000
            | 0x0100_0000
            | 0x0200_0000
            | 0x0800_0000
            | 0x2000_0000
            | frame.len() as u32;
        TX_RING.0[index].olinfo_status = (frame.len() as u32) << 14;
        fence(Ordering::Release);
        TX_SUBMIT = (TX_SUBMIT + 1) % RING_SIZE;
        wr32(tx_reg(0x18), TX_SUBMIT as u32);

        let mut spins = 0u32;
        while !tx_done(index) {
            spins = spins.wrapping_add(1);
            if spins & 0x3FFF == 0 && kernel_core::platform::get().abort_requested() {
                TX_DROPS.fetch_add(1, Ordering::Relaxed);
                return false;
            }
            if spins > 10_000_000 {
                crate::println!("[igc] TX timeout");
                TX_TIMEOUTS.fetch_add(1, Ordering::Relaxed);
                TX_DROPS.fetch_add(1, Ordering::Relaxed);
                return false;
            }
            core::hint::spin_loop();
        }
        fence(Ordering::Acquire);
    }
    TX_OK.fetch_add(1, Ordering::Relaxed);
    true
}

pub fn recv_frame(out: &mut [u8]) -> DriverResult<usize> {
    RX_CALLS.fetch_add(1, Ordering::Relaxed);
    if unsafe { MMIO_BASE == 0 } {
        return Err(DriverError::NotReady);
    }
    unsafe {
        if RX_CLEAN == RX_FREE {
            RX_WOULDBLOCK.fetch_add(1, Ordering::Relaxed);
            return Err(DriverError::WouldBlock);
        }
        let wb = &mut RX_RING.0[RX_CLEAN] as *mut RxDesc as *mut RxWriteback;
        let status_error = core::ptr::read_volatile(&(*wb).status_error);
        if status_error & 1 == 0 {
            RX_WOULDBLOCK.fetch_add(1, Ordering::Relaxed);
            return Err(DriverError::WouldBlock);
        }
        let len = core::ptr::read_volatile(&(*wb).length) as usize;
        let copy_len = len.min(out.len());
        if status_error & 2 == 0 || status_error & 0xE000_0000 != 0 {
            RX_BAD_DESC.fetch_add(1, Ordering::Relaxed);
        }
        let src = (&raw const RX_BUFFERS) as *const u8;
        core::ptr::copy_nonoverlapping(src.add(RX_CLEAN * RX_BUFFER_SIZE), out.as_mut_ptr(), copy_len);
        account_rx(&out[..copy_len]);
        (*wb).status_error = 0;
        (*wb).length = 0;
        RX_RING.0[RX_CLEAN].pkt_addr = RX_BUFFER_PHYS[RX_CLEAN];
        RX_RING.0[RX_CLEAN].hdr_addr = 0;
        RX_CLEAN = (RX_CLEAN + 1) % RING_SIZE;
        RX_FREE = (RX_FREE + 1) % RING_SIZE;
        fence(Ordering::Release);
        wr32(rx_reg(0x18), RX_FREE as u32);
        RX_OK.fetch_add(1, Ordering::Relaxed);
        Ok(copy_len)
    }
}

pub fn rx_has_data() -> bool {
    if unsafe { MMIO_BASE == 0 } {
        return false;
    }
    unsafe {
        if RX_CLEAN == RX_FREE {
            return false;
        }
        let wb = &RX_RING.0[RX_CLEAN] as *const RxDesc as *const RxWriteback;
        core::ptr::read_volatile(&(*wb).status_error) & 1 != 0
    }
}

pub fn link_up() -> bool {
    unsafe { MMIO_BASE != 0 && rd32(reg::STATUS) & status::LU != 0 }
}

pub fn mac_address() -> [u8; 6] {
    unsafe { MAC }
}

pub struct IgcNet;

impl NetDevice for IgcNet {
    fn send(&self, packet: &[u8]) -> DriverResult<()> {
        if send_frame(packet) { Ok(()) } else { Err(DriverError::IoError) }
    }

    fn recv(&self, buf: &mut [u8]) -> DriverResult<usize> {
        recv_frame(buf)
    }

    fn poll(&self) -> bool {
        rx_has_data()
    }

    fn mac_address(&self) -> [u8; 6] {
        mac_address()
    }

    fn mtu(&self) -> usize {
        1500
    }

    fn link_up(&self) -> bool {
        link_up()
    }

    fn name(&self) -> &'static str {
        "e1000e0"
    }
}

pub static IGC_NET: IgcNet = IgcNet;

pub fn register_with_kernel_core() -> bool {
    kernel_core::drivers::registry::register_net("e1000e0", &IGC_NET)
}

pub fn print_diagnostics() -> bool {
    if !is_initialized() {
        return false;
    }
    unsafe {
        let status_reg = rd32(reg::STATUS);
        let speed = if status_reg & (1 << 22) != 0 {
            "2500 Mb/s"
        } else {
            match (status_reg >> 6) & 0b11 {
                0 => "10 Mb/s",
                1 => "100 Mb/s",
                2 => "1000 Mb/s",
                _ => "unknown",
            }
        };
        crate::println!("igc:");
        crate::println!("  mmio phys=0x{:016X} virt=0x{:016X}", MMIO_PHYS, MMIO_BASE);
        crate::println!("  link={} speed={} duplex={} STATUS=0x{:08X} CTRL=0x{:08X}",
            if status_reg & status::LU != 0 { "UP" } else { "DOWN" }, speed,
            if status_reg & status::FD != 0 { "full" } else { "half" },
            status_reg, rd32(reg::CTRL));
        crate::println!("  RCTL=0x{:08X} TCTL=0x{:08X} SRRCTL0=0x{:08X} MRQC=0x{:08X}",
            rd32(reg::RCTL), rd32(reg::TCTL), rd32(reg::SRRCTL0), rd32(reg::MRQC));
        crate::println!("  RAL0=0x{:08X} RAH0=0x{:08X}",
            rd32(reg::RAL0), rd32(reg::RAH0));
        crate::println!("  RXDCTL0=0x{:08X} TXDCTL0=0x{:08X}",
            rd32(reg::RXDCTL0), rd32(reg::TXDCTL0));
        crate::println!("  RX hw head={} tail={} sw clean={} free={} len={} ring_phys=0x{:016X}",
            rd32(rx_reg(0x10)), rd32(rx_reg(0x18)), RX_CLEAN, RX_FREE,
            rd32(rx_reg(0x08)), RX_RING_PHYS);
        crate::println!("  TX hw head={} tail={} sw submit={} reclaim={} len={} ring_phys=0x{:016X}",
            rd32(tx_reg(0x10)), rd32(tx_reg(0x18)), TX_SUBMIT, TX_RECLAIM,
            rd32(tx_reg(0x08)), TX_RING_PHYS);
        crate::println!("  MAC stats(read-clear): TPT={} GPTC={} RNBC={}",
            rd32(reg::TPT), rd32(reg::GPTC), rd32(reg::RNBC));
    }
    crate::println!("  tx calls={} ok={} drops={} timeouts={}",
        TX_CALLS.load(Ordering::Relaxed), TX_OK.load(Ordering::Relaxed),
        TX_DROPS.load(Ordering::Relaxed), TX_TIMEOUTS.load(Ordering::Relaxed));
    crate::println!("  rx calls={} ok={} wouldblock={} bad_desc={}",
        RX_CALLS.load(Ordering::Relaxed), RX_OK.load(Ordering::Relaxed),
        RX_WOULDBLOCK.load(Ordering::Relaxed), RX_BAD_DESC.load(Ordering::Relaxed));
    crate::println!("  frames tx_dhcp={} rx_dhcp={} rx_ipv4={} rx_arp={} rx_other={}",
        TX_DHCP.load(Ordering::Relaxed), RX_DHCP.load(Ordering::Relaxed),
        RX_IPV4.load(Ordering::Relaxed), RX_ARP.load(Ordering::Relaxed),
        RX_OTHER.load(Ordering::Relaxed));
    crate::println!("  dst ucast={} bcast={} mcast={} to_us={}",
        RX_UNICAST.load(Ordering::Relaxed), RX_BROADCAST.load(Ordering::Relaxed),
        RX_MULTICAST.load(Ordering::Relaxed), RX_TO_US.load(Ordering::Relaxed));
    crate::println!("  dhcp tx_types=0x{:X} rx_types=0x{:X} tx_xid=0x{:08X} rx_xid=0x{:08X}",
        TX_DHCP_TYPES.load(Ordering::Relaxed), RX_DHCP_TYPES.load(Ordering::Relaxed),
        TX_DHCP_XID.load(Ordering::Relaxed), RX_DHCP_XID.load(Ordering::Relaxed));
    crate::println!("  protocol arp_req={} arp_rep={} rx_arp_req={} dns_tx={} dns_rx={} syn={} synack={} rst={}",
        TX_ARP_REQUEST.load(Ordering::Relaxed), RX_ARP_REPLY.load(Ordering::Relaxed),
        RX_ARP_REQUEST.load(Ordering::Relaxed),
        TX_DNS.load(Ordering::Relaxed), RX_DNS.load(Ordering::Relaxed),
        TX_TCP_SYN.load(Ordering::Relaxed), RX_TCP_SYNACK.load(Ordering::Relaxed),
        RX_TCP_RST.load(Ordering::Relaxed));
    true
}

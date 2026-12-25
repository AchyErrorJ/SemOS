//! netlog — mirror the kernel log to a LAN listener over UDP.
//!
//! `serial::_print` is the single choke point for kernel output. It only copies
//! bytes into this ring: sending from that context could re-enter the network
//! stack and deadlock. Normal task/syscall context drains the ring instead.
//!
//! `netlog <ip> [port]` retains the original one-shot drain. `netlog start`
//! enables a background stream, and SEMOS_NETLOG_TARGET=ip[:port] enables the
//! same stream from boot so trial kernels need no console input. UDP remains
//! best-effort: an unreachable listener cannot stall the console or a panic.

use core::fmt;
use core::sync::atomic::{AtomicBool, AtomicU64, Ordering};

/// Match the framebuffer scrollback capacity. The buffer used for sending is
/// heap-allocated; a 64 KiB local array would consume a whole task stack.
const CAP: usize = 64 * 1024;

static mut BUF: [u8; CAP] = [0; CAP];
static mut HEAD: usize = 0;
static mut LEN: usize = 0;
static TOTAL: AtomicU64 = AtomicU64::new(0);
static SEND_ACTIVE: AtomicBool = AtomicBool::new(false);
static AUTO_INIT: AtomicBool = AtomicBool::new(false);
static STREAM_TARGET: spin::Mutex<Option<([u8; 4], u16)>> = spin::Mutex::new(None);

/// Append `s` to the ring. Called from `serial::_print` with interrupts off —
/// keep this a pure memory copy, no locks, no alloc, no printing.
pub fn write_str(s: &str) {
    unsafe {
        let buf = &mut *core::ptr::addr_of_mut!(BUF);
        let head = core::ptr::addr_of_mut!(HEAD);
        let len = core::ptr::addr_of_mut!(LEN);
        for &b in s.as_bytes() {
            buf[*head] = b;
            *head = (*head + 1) % CAP;
            if *len < CAP {
                *len += 1;
            }
        }
    }
    TOTAL.fetch_add(s.len() as u64, Ordering::Relaxed);
}

struct RingWriter;
impl fmt::Write for RingWriter {
    fn write_str(&mut self, s: &str) -> fmt::Result {
        write_str(s);
        Ok(())
    }
}

/// Mirror a pre-formatted message into the ring. Cheap; safe under the serial
/// lock / interrupts-off because it only copies bytes.
pub fn mirror(args: fmt::Arguments) {
    use fmt::Write;
    let _ = RingWriter.write_fmt(args);
}

/// Parse `a.b.c.d` (ASCII, no leading +/-, each octet 0..=255) into an IPv4
/// octet array. No alloc, no FromStr dependency — netlog is a debug tool.
fn parse_ipv4(s: &str) -> Option<[u8; 4]> {
    let mut octets = [0u8; 4];
    let mut idx = 0usize;
    for part in s.split('.') {
        if idx >= 4 || part.is_empty() || part.len() > 3 {
            return None;
        }
        let mut v: u32 = 0;
        for &c in part.as_bytes() {
            if !c.is_ascii_digit() {
                return None;
            }
            v = v * 10 + (c - b'0') as u32;
        }
        if v > 255 {
            return None;
        }
        octets[idx] = v as u8;
        idx += 1;
    }
    if idx == 4 { Some(octets) } else { None }
}

/// Parse `ip` or `ip:port`. Port defaults to 9000. Returns (octets, port).
fn parse_target(s: &str) -> Option<([u8; 4], u16)> {
    let (ip, port) = match s.rfind(':') {
        Some(c) if s.matches(':').count() == 1 => {
            let p: u32 = s[c + 1..].parse().ok()?;
            if p == 0 || p > 65535 {
                return None;
            }
            (&s[..c], p as u16)
        }
        _ => (s, 9000u16),
    };
    Some((parse_ipv4(ip)?, port))
}

fn print_target(octets: [u8; 4], port: u16) {
    crate::print!(
        "{}.{}.{}.{}:{}",
        octets[0], octets[1], octets[2], octets[3], port
    );
}

fn ensure_auto_target() {
    if AUTO_INIT.swap(true, Ordering::AcqRel) {
        return;
    }
    if let Some(target) = option_env!("SEMOS_NETLOG_TARGET") {
        if let Some((octets, port)) = parse_target(target) {
            *STREAM_TARGET.lock() = Some((octets, port));
            crate::print!("[netlog] continuous stream -> ");
            print_target(octets, port);
            crate::println!();
        } else {
            crate::println!("[netlog] invalid SEMOS_NETLOG_TARGET — stream disabled");
        }
    }
}

pub fn streaming_target() -> Option<([u8; 4], u16)> {
    ensure_auto_target();
    *STREAM_TARGET.lock()
}

/// Background-task entry point. Before DHCP/static networking is ready the
/// ring is left untouched, so early boot bytes are not discarded.
pub fn pump() -> u64 {
    let Some((octets, port)) = streaming_target() else {
        return 0;
    };
    if !kernel_core::net::is_initialized() {
        return 0;
    }
    send_log(octets, port)
}

/// Health-gate probe: proves that a marker and the current boot log can be
/// handed to the NIC. UDP delivery itself remains best-effort; the hardware
/// acceptance test additionally checks the receiver.
pub fn health_ping() -> bool {
    if streaming_target().is_none() {
        crate::println!("[netlog] health ping unavailable: no stream target configured");
        return false;
    }
    use kernel_core::syscall::{dispatch, numbers::SYS_SLEEP};
    let mut ready = false;
    for _ in 0..40 {
        if kernel_core::net::is_initialized() {
            let status = kernel_core::net::status();
            if !status.dhcp_started || status.dhcp_configured {
                ready = true;
                break;
            }
        }
        kernel_core::net::poll();
        let _ = dispatch(SYS_SLEEP, 31, 0, 0, 0);
    }
    if !ready {
        crate::println!("[netlog] health ping unavailable: network/DHCP is not ready");
        return false;
    }
    crate::println!("[rebuild] health netlog marker tag={}", crate::SEMOS_BUILD_TAG);
    // The background pump may already own SEND_ACTIVE. Let that send finish
    // instead of mistaking normal contention for a network failure.
    for _ in 0..20 {
        if pump() != 0 {
            return true;
        }
        let _ = dispatch(SYS_SLEEP, 31, 0, 0, 0);
    }
    crate::println!("[netlog] health ping failed after repeated send attempts");
    false
}

/// Final best-effort UDP flush from the panic handler. This path allocates
/// nothing and never waits for either the stream or network mutex.
pub fn panic_flush() -> u64 {
    const CHUNK: usize = 1400;
    static mut PANIC_BUF: [u8; CHUNK] = [0; CHUNK];

    if SEND_ACTIVE.swap(true, Ordering::AcqRel) {
        return 0;
    }
    if !AUTO_INIT.load(Ordering::Acquire) {
        ensure_auto_target();
    }
    let target = match STREAM_TARGET.try_lock() {
        Some(guard) => *guard,
        None => {
            SEND_ACTIVE.store(false, Ordering::Release);
            return 0;
        }
    };
    let Some((octets, port)) = target else {
        SEND_ACTIVE.store(false, Ordering::Release);
        return 0;
    };
    let dest = kernel_core::net::Ipv4Address::new(octets[0], octets[1], octets[2], octets[3]);
    let (head, count) = unsafe {
        (*core::ptr::addr_of!(HEAD), *core::ptr::addr_of!(LEN))
    };
    let start = (head + CAP - count) % CAP;
    let mut off = 0usize;
    let mut total = 0usize;
    while off < count {
        let take = (count - off).min(CHUNK);
        unsafe {
            let ring = &*core::ptr::addr_of!(BUF);
            let chunk = &mut *core::ptr::addr_of_mut!(PANIC_BUF);
            for i in 0..take {
                chunk[i] = ring[(start + off + i) % CAP];
            }
        }
        let sent = unsafe {
            kernel_core::net::netlog::try_send_udp(
                dest,
                port,
                &core::ptr::addr_of!(PANIC_BUF).as_ref().unwrap()[..take],
            )
        };
        total += sent;
        off += take;
        if sent != take {
            break;
        }
    }
    SEND_ACTIVE.store(false, Ordering::Release);
    total as u64
}

#[cfg(feature = "agent-checkpoints")]
pub fn checkpoint() {
    let _ = pump();
}

#[cfg(not(feature = "agent-checkpoints"))]
pub fn checkpoint() {}

/// SYS_NETLOG entry point. A plain target performs the legacy one-shot drain.
/// The sem-sh builtin also passes "start <target>", "stop", and "status"
/// through this ABI, preserving syscall 132's existing argument layout.
pub fn run(target_ptr: u64, target_len: u64) -> u64 {
    let mut tbuf = [0u8; 80];
    let n = (target_len as usize).min(tbuf.len());
    if n == 0 || target_len as usize > tbuf.len() {
        return u64::MAX;
    }
    let target = unsafe {
        core::ptr::copy_nonoverlapping(target_ptr as *const u8, tbuf.as_mut_ptr(), n);
        match core::str::from_utf8(&tbuf[..n]) {
            Ok(s) => s.trim(),
            Err(_) => return u64::MAX,
        }
    };
    match target {
        "stop" => {
            ensure_auto_target();
            let was_enabled = STREAM_TARGET.lock().take().is_some();
            crate::println!("netlog: continuous stream stopped");
            was_enabled as u64
        }
        "status" => match streaming_target() {
            Some((octets, port)) => {
                crate::print!("netlog: continuous stream enabled -> ");
                print_target(octets, port);
                crate::println!();
                1
            }
            None => {
                crate::println!("netlog: continuous stream disabled");
                0
            }
        },
        _ => {
            if let Some(spec) = target.strip_prefix("start ") {
                ensure_auto_target();
                let Some((octets, port)) = parse_target(spec.trim()) else {
                    return u64::MAX;
                };
                *STREAM_TARGET.lock() = Some((octets, port));
                crate::print!("netlog: continuous stream enabled -> ");
                print_target(octets, port);
                crate::println!();
                return pump();
            }
            let Some((octets, port)) = parse_target(target) else {
                return 0;
            };
            send_log(octets, port)
        }
    }
}

/// Send one MTU-sized snapshot chunk per call. Only sent bytes are drained;
/// a down network or slow receiver cannot erase the remaining evidence.
fn send_log(octets: [u8; 4], port: u16) -> u64 {
    if SEND_ACTIVE.swap(true, Ordering::AcqRel) {
        return 0;
    }

    let snapshot_total = TOTAL.load(Ordering::Acquire);
    let mut logbuf = alloc::vec![0u8; CAP];
    let count = unsafe {
        let buf = &*core::ptr::addr_of!(BUF);
        let head = *core::ptr::addr_of!(HEAD);
        let len = *core::ptr::addr_of!(LEN);
        let start = (head + CAP - len) % CAP;
        for i in 0..len {
            logbuf[i] = buf[(start + i) % CAP];
        }
        len
    };
    let sent = if count == 0 {
        0
    } else {
        let chunk = count.min(1400);
        let dest = kernel_core::net::Ipv4Address::new(octets[0], octets[1], octets[2], octets[3]);
        kernel_core::net::netlog::send_udp(dest, port, &logbuf[..chunk])
    };

    if sent != 0 {
        // Keep the unsent remainder plus bytes appended while sending.
        let added = TOTAL.load(Ordering::Acquire).saturating_sub(snapshot_total);
        unsafe {
            *core::ptr::addr_of_mut!(LEN) = (count - sent + added as usize).min(CAP);
        }
    }
    SEND_ACTIVE.store(false, Ordering::Release);
    sent as u64
}

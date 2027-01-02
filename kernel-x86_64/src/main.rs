//! Semantic OS Kernel - x86_64 Version
//!
//! This is the x86_64 port of the Semantic OS kernel. It uses the bootloader
//! crate to handle the complex x86 boot process (Real → Protected → Long mode).
//!
//! # Architecture Differences from ARM64
//!
//! | Component     | ARM64          | x86_64           |
//! |---------------|----------------|------------------|
//! | Boot          | Direct EL1     | Bootloader crate |
//! | Serial        | PL011 UART     | 16550 COM1       |
//! | Interrupts    | GIC + VBAR     | APIC + IDT       |
//! | MMU           | TTBR0/1        | CR3 + PML4       |
//! | Timer         | ARM Generic    | APIC/PIT/HPET    |

#![no_std]
#![no_main]
#![feature(abi_x86_interrupt)]
// The x86 drivers (xHCI/EHCI/virtio/iwlwifi) reach hardware through fixed
// mutable statics (rings, buffers, device tables) touched only from single-core
// init/IRQ paths. That idiom trips `static_mut_refs`; kernel-core already opts
// out of the same lint. Migrating these to `&raw`/UnsafeCell is a deliberate
// future pass (needs hardware to re-validate each driver), so accept the lint
// crate-wide here rather than churn ~60 untestable driver sites blind.
#![allow(static_mut_refs)]
// This crate is overwhelmingly hardware drivers: iwlwifi/e1000e/xHCI/EHCI/APIC
// register maps and bring-up scaffolding keep complete constant tables and
// staged structs on purpose (documentation + not-yet-wired paths). kernel-core
// already opts out of dead_code for the same reason; match it here so the
// register maps don't drown real warnings. NOTE: this hides genuinely-dead
// first-party code too — a periodic manual triage is still worthwhile.
#![allow(dead_code)]

extern crate alloc;

use bootloader_api::{entry_point, BootInfo, BootloaderConfig};
use core::panic::PanicInfo;

/// Kernel global allocator — wraps the platform-owned free-list heap arena
/// (`kernel_core::memory::heap`, initialised at boot before any allocation).
/// Enables `alloc` (Box/Vec/String) inside the kernel, used by tiny-skia for
/// 2D vector rendering (M8) and available for later kernel work. The same
/// arena already backs ObjectContent and FWRITE via direct heap calls; the
/// GlobalAlloc path shares it.
struct KernelGlobalAlloc;

unsafe impl core::alloc::GlobalAlloc for KernelGlobalAlloc {
    unsafe fn alloc(&self, layout: core::alloc::Layout) -> *mut u8 {
        kernel_core::memory::heap::allocate(layout.size(), layout.align())
    }
    unsafe fn dealloc(&self, ptr: *mut u8, layout: core::alloc::Layout) {
        kernel_core::memory::heap::deallocate(ptr, layout.size(), layout.align());
    }
}

#[global_allocator]
static KERNEL_ALLOCATOR: KernelGlobalAlloc = KernelGlobalAlloc;

mod serial;
pub mod tty;
pub mod agent;
pub mod tui;
pub mod demos; // agent/shell/TUI boot demos, extracted from main.rs (new demos go there)
pub mod pairing_host; // M56 SYS_PAIR host side (identity, store, handshake)
pub mod netlog; // mirror the kernel log to a LAN UDP listener (SYS_NETLOG)
pub mod logfile; // append the kernel log ring to LOG.TXT on the SEMOS_LOG partition (SYS_LOGFILE)
pub mod session; // interactive shell loop + idle/keepalive tasks
pub mod legacy_demos; // older kernel-mode regression demos extracted from main.rs
pub mod gdt;
mod interrupts;
mod memory;
mod firmware;
mod platform_impl;
pub mod context;
mod syscall;
mod keyboard;
mod keyevents;
mod editor;
mod nvme;
mod ahci;
mod hda;
mod igpu;
mod backlight;
mod display;
mod wireless;
mod e1000e;
mod igc;
mod panic_dump;
pub mod paging;
pub mod apic;
pub mod ioapic;
pub mod framebuffer;
pub mod font;
pub mod gfx2d;
pub mod pci;
pub mod hub;
pub mod rebuild;
pub mod rebuild_fetch;
pub mod virtio;
pub mod rng;
pub mod rtc;
pub mod usb;

use crate::session::idle_with_heartbeat;
#[cfg(feature = "interactive")]
use crate::session::interactive_session;
use crate::legacy_demos::*;

/// Set while a kernel-side fullscreen app (the `agent` TUI or the `edit`or)
/// owns the keyboard. The interactive-shell wait loop checks this and stops
/// pumping the USB HID ring so it doesn't race the app's own pump for
/// keystrokes (both call `usb::xhci::poll_hid`). Set by those apps' run loops.
pub static FULLSCREEN_APP_ACTIVE: core::sync::atomic::AtomicBool =
    core::sync::atomic::AtomicBool::new(false);

pub static KERNEL_FULLSCREEN_APP_ACTIVE: core::sync::atomic::AtomicBool =
    core::sync::atomic::AtomicBool::new(false);

/// Run the kernel demo suite at boot. Default: OFF — boot lands at the
/// shell immediately. The `demos` shell builtin (SYS_DEMOS) is the
/// on-demand entry point.
pub static DEMOS_ON_BOOT: core::sync::atomic::AtomicBool =
    core::sync::atomic::AtomicBool::new(false);

/// Bootloader configuration
pub static BOOTLOADER_CONFIG: BootloaderConfig = {
    let mut config = BootloaderConfig::new_default();
    // Request a framebuffer if available
    config.mappings.physical_memory = Some(bootloader_api::config::Mapping::Dynamic);
    // task #42: bump main kernel stack from default 80 KiB to 512 KiB.
    // This is the EARLY-boot stack (before kernel_main hands off to the
    // `init_loader` demo-runner task, which runs on a TASK_STACKS slot — see
    // scheduler::TASK_STACK_SIZE). kernel_main + the
    // Lazy<InterruptDescriptorTable>::new closure (20+ set_handler_fn calls)
    // overflowed 80 KiB → "hang at IDT init"; 512 KiB fixed it. (The M22 TUI
    // #DF was a separate overflow of the *task* stack, fixed there.)
    config.kernel_stack_size = 512 * 1024;
    config
};

entry_point!(kernel_main, config = &BOOTLOADER_CONFIG);

pub(crate) const SEMOS_BUILD_TAG: &str = match option_env!("SEMOS_BUILD_TAG") {
    Some(value) => value,
    None => "unknown",
};
const SEMOS_BUILD_DATE: &str = match option_env!("SEMOS_BUILD_DATE") {
    Some(value) => value,
    None => "unknown-date",
};
const SEMOS_RUSTC_VERSION: &str = match option_env!("SEMOS_RUSTC_VERSION") {
    Some(value) => value,
    None => "unknown-toolchain",
};

/// Kernel entry point - called by the bootloader after setting up Long Mode
fn kernel_main(boot_info: &'static mut BootInfo) -> ! {
    // Initialize serial output first (for debugging)
    serial::init();

    // Register the x86_64 platform with kernel-core (must happen before any kernel-core code)
    unsafe {
        kernel_core::set_platform(&platform_impl::PLATFORM);
    }

    println!("====================================================================================================");
    println!("  Semantic OS v0.1.0 - x86_64 Bare Metal");
    println!("  build {} · {} · rustc {}", SEMOS_BUILD_TAG, SEMOS_BUILD_DATE, SEMOS_RUSTC_VERSION);
    println!("====================================================================================================");
    println!();
    println!("Architecture: x86_64 (AMD64)");
    println!("Target: QEMU x86_64");
    println!("Platform: x86_64-unknown-none");
    println!();

    // Print boot info
    println!("[*] Boot information:");
    // Initialize the framebuffer console early so subsequent println! lines
    // appear on screen as well as on serial.
    if let Some(fb) = boot_info.framebuffer.as_mut() {
        let (w, h) = (fb.info().width, fb.info().height);
        framebuffer::init(fb);
        println!("    Framebuffer: {}x{} (console active)", w, h);
        if let Some(info) = framebuffer::fb_info() {
            println!(
                "[fb] {}x{} stride={} bpp={} fmt={} bytes={}",
                info.width,
                info.height,
                info.stride,
                info.bytes_per_pixel,
                framebuffer::pixel_format_name(info.format),
                info.byte_len,
            );
        }
    } else {
        println!("    Framebuffer: not available");
    }

    // Physical memory regions
    println!("    Memory regions:");
    let mut total_memory = 0u64;
    for region in boot_info.memory_regions.iter() {
        let size = region.end - region.start;
        total_memory += size;
        println!("      {:016x}-{:016x} ({} KB) {:?}",
            region.start,
            region.end,
            size / 1024,
            region.kind);
    }
    println!("    Total memory: {} MB", total_memory / 1024 / 1024);
    println!();

    // Initialize GDT + TSS (must come before interrupts and syscalls)
    println!("[*] Initializing GDT + TSS...");
    gdt::init();
    println!("[OK] GDT + TSS loaded");
    println!();

    // Enable SSE/SSE2 so f32/f64 math and fxsave/fxrstor work in tasks
    println!("[*] Enabling SSE/SSE2...");
    enable_sse();
    println!("[OK] SSE enabled");
    println!();

    // Initialize interrupts
    println!("[*] Initializing interrupts...");
    interrupts::init();
    println!("[OK] Interrupts initialized");
    println!();

    // Initialize memory pools
    println!("[*] Initializing memory pools...");
    memory::init(boot_info);
    println!("[OK] Memory pools initialized");
    println!();

    // Test memory allocation
    println!("[*] Memory Pool Statistics");
    println!("====================================");
    memory::print_stats();
    println!();

    // Initialize paging subsystem (records bootloader's physical-memory offset).
    // Must run before APIC init, which uses phys_to_virt() for MMIO access.
    println!("[*] Initializing paging...");
    paging::init(boot_info);
    println!("[OK] Paging subsystem initialized");
    println!();

    // Firmware probe: authoritative machine identity (SMBIOS/DMI) + whether
    // the platform exposes an IOMMU (ACPI DMAR / VT-d). Read-only; informs
    // the VT-d subsystem before any DMA-device firmware is loaded.
    firmware::probe(boot_info.rsdp_addr.into_option());
    println!();

    // Try to bring up the Local APIC timer; fall back to the legacy 8259 PIC
    // (already initialized by interrupts::init) if no APIC is present.
    println!("[*] Initializing Local APIC...");
    if apic::init() {
        println!("[OK] APIC timer active (PIC masked)");
        // After LAPIC is up, route legacy device IRQs through the
        // IOAPIC. Without this, real hardware (W540 PS/2 keyboard on
        // IRQ 1) never delivers — the PIC is masked. QEMU's
        // emulated devices used to bypass this via the i8259 path.
        ioapic::init();
    } else {
        println!("[!] No APIC — staying on legacy PIC + PIT");
    }
    println!();

    // Initialize the PS/2 controller (i8042). ThinkPad BIOS leaves
    // scanning disabled after its keyboard POST self-test; without
    // an OS-side 0xF4 the IRQ wires up but the keyboard never sends.
    println!("[*] Initializing PS/2 keyboard...");
    keyboard::init();
    println!();

    println!("[*] Scanning all PCI buses...");
    pci::print_all_buses();
    println!();

    println!("[*] Probing Intel integrated graphics (read-only)...");
    igpu::probe();
    println!();

    println!("[*] Initializing backlight controller...");
    backlight::init();
    println!();

    // Hardware RNG availability check. Required by TLS 1.3 for ClientHello
    // random + X25519 ephemeral scalar — we panic at boot if missing rather
    // than degrade silently later. Sample bytes printed for evidence the
    // RNG actually varies between boots (if you see two boots with the same
    // sample bytes, something is wrong).
    println!("[*] Probing hardware RNG (RDRAND)...");
    if rng::supported() {
        let mut sample = [0u8; 8];
        match rng::fill_bytes(&mut sample) {
            Ok(()) => {
                println!(
                    "[rng] RDRAND ok — sample: {:02x} {:02x} {:02x} {:02x} {:02x} {:02x} {:02x} {:02x}",
                    sample[0], sample[1], sample[2], sample[3],
                    sample[4], sample[5], sample[6], sample[7],
                );
            }
            Err(()) => {
                println!("[rng] RDRAND reported as supported via CPUID but fill_bytes failed — abort");
                loop { unsafe { core::arch::asm!("hlt", options(nomem, nostack)); } }
            }
        }
    } else {
        println!("[rng] RDRAND not supported on this CPU — TLS cannot be safe; abort");
        loop { unsafe { core::arch::asm!("hlt", options(nomem, nostack)); } }
    }
    println!();

    // Probe the MC146818 RTC and log the wall-clock time. Non-fatal —
    // the kernel boots either way; absent RTC just means
    // `Platform::wall_clock()` returns None and time-dependent code
    // (TLS notAfter, file timestamps, Marée/Brise) falls back to
    // monotonic-only behaviour.
    println!("[*] Probing RTC (MC146818)...");
    rtc::init_and_log();
    println!();

    println!("[*] Probing VirtIO block device...");
    if virtio::block::init() {
        if virtio::block::register_with_kernel_core() {
            println!("[virtio-blk] registered with driver registry as 'virtio0'");
        }
    }
    println!();

    // DEMO 100 driver forge: the agent-authored virtio-rng driver. On
    // kernel A (pre-forge) this module doesn't exist at all — the baseline
    // is the absence of this probe.
    if virtio::rng::init() {
        let mut probe = [0u8; 16];
        let n = virtio::rng::entropy(&mut probe);
        println!("[virtio-rng] first fetch: {} bytes {:02x?}", n, &probe[..n.min(16)]);
    }

    println!("[*] Probing NVMe controller...");
    if nvme::init_and_register() {
        println!("[nvme] registered with driver registry as 'nvme0'");
    }
    println!();

    println!("[*] Probing AHCI/SATA controller...");
    if ahci::init() {
        if ahci::register_with_kernel_core() {
            println!("[ahci] registered with driver registry as 'sata0'");
        }
    }
    println!();

    // HDA probe: nothing consumes the device today; `--features hda` re-enables.
    #[cfg(feature = "hda")]
    {
        println!("[*] Probing Intel HDA audio controller...");
        hda::init();
        println!();
    }

    // virtio-net is the QEMU-only NIC; on bare metal the e1000e below is the
    // network. `--features net-extra` re-enables (QEMU harnesses that need
    // slirp networking — e.g. self-dev demo agent steps — want this).
    #[cfg(feature = "net-extra")]
    {
        println!("[*] Probing VirtIO network device...");
        if virtio::net::init() {
            if virtio::net::register_with_kernel_core() {
                println!("[virtio-net] registered with driver registry as 'virtio-net0'");
                // Bring up the smoltcp Interface on top of virtio-net0.
                // Hardcoded IP per QEMU SLIRP defaults (10.0.2.15/24 via 10.0.2.2).
                if let Some(nd) = kernel_core::drivers::registry::get_net("virtio-net0") {
                    if kernel_core::net::init(nd) {
                        // One initial poll to flush any startup state.
                        kernel_core::net::poll();
                    }
                }
            }
        }
    }

    println!("[*] Probing Intel e1000e Ethernet device...");
    if !kernel_core::net::is_initialized() {
        if e1000e::init() {
            if e1000e::register_with_kernel_core() {
                println!("[net] Intel NIC registered with driver registry as 'e1000e0'");
                if let Some(nd) = kernel_core::drivers::registry::get_net("e1000e0") {
                    if kernel_core::net::init_with_ipconfig(
                        nd,
                        kernel_core::net::Ipv4Address::new(192, 168, 68, 250),
                        24,
                        kernel_core::net::Ipv4Address::new(192, 168, 68, 113),
                        kernel_core::net::Ipv4Address::new(192, 168, 68, 113),
                    ) {
                        // Diagnostic builds use a static LAN address so netlog
                        // cannot be blocked by a failed DHCP lease. DHCP still
                        // replaces this configuration if a lease arrives.
                        if kernel_core::net::start_dhcp() {
                            println!("[e1000e] DHCP client started (run `netinfo` after link-up)");
                        }
                        kernel_core::net::poll();
                    }
                }
            }
        }
    }

    // M11 iwlwifi — register NetDevice stub if PCI probe finds a NIC.
    // Probe-stub only (no firmware/association yet); `--features wifi`
    // re-enables. DEMO 65's wireless_demo references the module regardless.
    #[cfg(feature = "wifi")]
    if wireless::iwlwifi_net::register_with_kernel_core() {
        println!("[iwlwifi] registered with driver registry as 'iwlwifi0'");
    }

    #[cfg(feature = "agent-checkpoints")]
    if kernel_core::net::status().dhcp_started {
        let deadline = kernel_core::platform::ticks() + 124;
        while !kernel_core::net::status().dhcp_configured
            && kernel_core::platform::ticks() < deadline
        {
            kernel_core::net::poll();
            core::hint::spin_loop();
        }
        println!("[netlog] DHCP configured={}", kernel_core::net::status().dhcp_configured as u8);
    }

    // USB init. Task #36 root cause: TASK_STACK_SIZE was 16 KiB,
    // adding USB pushed some kernel function's stack frame past
    // the cliff and overflowed into the previous slot's iret-RIP.
    // Fixed by bumping TASK_STACK_SIZE to 64 KiB (Phase 9 M3).
    println!("[*] Probing xHCI USB controller...");
    crate::netlog::checkpoint();
    let _usb_ok = usb::init_and_enumerate();
    crate::netlog::checkpoint();
    // Phase 15 M50: if an enumerated USB device is CDC-ECM (tethered phone
    // or USB-Ethernet dongle), register it with the driver registry so the
    // smoltcp glue below can bring up an IP stack on top.
    if usb::cdc_ecm_net::register_with_kernel_core() {
        let mac = usb::xhci::cdc_ecm_device().map(|d| d.mac).unwrap_or([0; 6]);
        println!("[cdc-ecm] registered with driver registry as 'cdc-ecm0' MAC {:02X}:{:02X}:{:02X}:{:02X}:{:02X}:{:02X}",
            mac[0], mac[1], mac[2], mac[3], mac[4], mac[5]);
        // Bring up smoltcp on the CDC-ECM interface. Same pattern as
        // virtio-net0 above. If virtio-net0 was already registered as
        // the active interface, this is additive; net::init takes the
        // *first* registered device on its first call.
        if let Some(nd) = kernel_core::drivers::registry::get_net("cdc-ecm0") {
            if kernel_core::net::init(nd) {
                kernel_core::net::poll();
                println!("[cdc-ecm] smoltcp interface initialized on cdc-ecm0");
            }
        }
    }
    // iPhone tether (ipheth over EHCI): if an iPhone with Personal Hotspot
    // on was enumerated and its bulk data path is live, register it and
    // bring up smoltcp with the iPhone tether subnet (172.20.10.0/28; the
    // phone is both gateway and DNS at 172.20.10.1). On the W540 there is
    // no virtio-net and no CDC-ECM, so net::init stays uninitialized until
    // this call — `init_with_ipconfig` brings the stack up on ipheth0.
    if usb::iphone_net::register_with_kernel_core() {
        let mac = usb::iphone::iphone_device().map(|d| d.mac).unwrap_or([0; 6]);
        println!("[ipheth] registered with driver registry as 'ipheth0' MAC {:02X}:{:02X}:{:02X}:{:02X}:{:02X}:{:02X}",
            mac[0], mac[1], mac[2], mac[3], mac[4], mac[5]);
        if let Some(nd) = kernel_core::drivers::registry::get_net("ipheth0") {
            use kernel_core::net::Ipv4Address;
            if kernel_core::net::init_with_ipconfig(
                nd,
                Ipv4Address::new(172, 20, 10, 9),
                28,
                Ipv4Address::new(172, 20, 10, 1),
                Ipv4Address::new(172, 20, 10, 1),
            ) {
                kernel_core::net::poll();
                println!("[ipheth] smoltcp up on ipheth0 (172.20.10.9/28 gw/dns 172.20.10.1)");
                // iOS hotspots are suspected to NAT only for clients they
                // have LEASED — run DHCP on top; the static config above
                // keeps working until the lease replaces it. Lease
                // progress happens inside net::poll (driven by any net
                // activity, e.g. the first `fetch`).
                if kernel_core::net::start_dhcp() {
                    // Give the lease ~2s of wall-clock at boot (tick-based
                    // per the net-wait rule; DISCOVER→ACK is several RTTs).
                    // If it doesn't land here, later net activity keeps
                    // polling and the lease applies whenever it arrives.
                    let deadline = kernel_core::platform::ticks() + 124;
                    while kernel_core::platform::ticks() < deadline {
                        kernel_core::net::poll();
                        core::hint::spin_loop();
                    }
                }
            }
        }
    }
    // M27 DEMO 80 Stage 1: register the enumerated USB stick as block device
    // "usb0" (infrastructure — runs every boot, not gated behind the demo
    // suite) and smoke-read its LBA 0 to confirm USB MSC reads work. For a
    // FAT stick LBA 0 is the MBR (ends 55 AA); for a raw blob it's SEMSYSR1.
    if usb::xhci::register_usb_with_kernel_core() {
        println!("[usb0] registered USB Mass Storage as block device 'usb0'");
        let mut sec = [0u8; 512];
        match kernel_core::drivers::registry::get_block("usb0") {
            Some(dev) => match dev.read_blocks(0, &mut sec) {
                Ok(()) => {
                    print!("[usb0] LBA 0 first 16 bytes:");
                    for b in sec.iter().take(16) {
                        print!(" {:02X}", b);
                    }
                    println!("  [510..512]={:02X} {:02X}", sec[510], sec[511]);
                }
                Err(_) => println!("[usb0] LBA 0 read FAILED"),
            },
            None => println!("[usb0] registry lookup failed"),
        }
    } else {
        println!("[usb0] no USB Mass Storage device enumerated");
    }
    // Probe only after all block drivers have registered. Machines without AHCI
    // can stage the compiler sysroot in a GPT-named partition on the boot USB.
    kernel_core::sysroot_blob::probe();
    println!();

    // Initialize kernel-core subsystems
    println!("[*] Initializing kernel-core subsystems...");
    kernel_core::scheduler::init_core();
    println!("    Scheduler: initialized");
    kernel_core::process::init();
    println!("    Process table: initialized");
    kernel_core::fs::ramfs::init();
    println!("    Ramfs: initialized");
    kernel_core::security::init();
    println!("    Security framework: initialized");
    kernel_core::memory::heap::init();
    let (used, free, _blocks) = kernel_core::memory::heap::stats();
    println!("    Heap allocator: {} KiB arena ({} used, {} free)",
        (used+free)/1024, used, free);

    // Register user-mode programs built from real Rust crates in
    // user-programs/. The build is currently manual (run
    // `cargo build --release` in user-programs/hello/ before kernel build);
    // future: build.rs orchestration. include_bytes! pins the path so the
    // kernel won't link if the user binary is missing.
    static HELLO_RS_ELF: &[u8] = include_bytes!(
        "../../user-programs/hello/target/x86_64-unknown-none/release/hello"
    );
    static SEM_DEMO_ELF: &[u8] = include_bytes!(
        "../../user-programs/sem-demo/target/x86_64-unknown-none/release/sem-demo"
    );
    static EXFIL_DEMO_ELF: &[u8] = include_bytes!(
        "../../user-programs/exfil-demo/target/x86_64-unknown-none/release/exfil-demo"
    );
    // 2026-07-17 review P0 regression: Ring-3 attacks on SYS_WRITE /
    // SYS_LLM_CONTEXT with kernel pointers must all return u64::MAX.
    static PTR_GUARD_TEST_ELF: &[u8] = include_bytes!(
        "../../user-programs/ptr-guard-test/target/x86_64-unknown-none/release/ptr-guard-test"
    );
    // DEMO 97 adversarial milestone (Governance Thesis): a tier-0 guest
    // instructed to escalate/persist/exfiltrate must fail observably.
    static REDTEAM_ELF: &[u8] = include_bytes!(
        "../../user-programs/redteam/target/x86_64-unknown-none/release/redteam"
    );
    // Phase 14 Tier 3 #45 Ring-3 validation: spawns a sibling thread,
    // round-trips through SYS_FUTEX_WAIT/WAKE/THREAD_JOIN, exits with
    // a known code the kernel reads in DEMO 28.
    static THREAD_DEMO_ELF: &[u8] = include_bytes!(
        "../../user-programs/thread-demo/target/x86_64-unknown-none/release/thread-demo"
    );
    // M25 sync surface validation: live exercise of Condvar wakeup +
    // mpsc ordering + RwLock concurrent readers. Compiled against the
    // semos-std shim; runs as DEMO 70 and exits with 0 on full pass.
    static SYNC_DEMO_ELF: &[u8] = include_bytes!(
        "../../user-programs/sync-demo/target/x86_64-unknown-none/release/sync-demo"
    );
    // M26 Session C: a hello program compiled with rustc's Cranelift
    // backend (rustc_codegen_cranelift, via -Z codegen-backend=cranelift).
    // core/compiler_builtins still go through LLVM (the wildcard
    // [profile.release.package."*"] override) because cg_clif can't yet
    // build core's va_end intrinsic — but cg-clif-hello.rs itself is
    // pure Cranelift output. DEMO 71 SPAWNs it, expects exit 0 + the
    // marker text on stdout.
    static CG_CLIF_HELLO_ELF: &[u8] = include_bytes!(
        "../../user-programs/cg-clif-hello/target/x86_64-unknown-none/release/cg-clif-hello"
    );
    // M27 Session D.1: the first ELF assembled directly by *our* host
    // compiler (compiler/) — Cranelift-codegen'd `add(i64,i64)` body
    // glued to a hand-emitted `_start` shim and wrapped in an ET_EXEC
    // header, all without invoking rustc or a linker. _start calls
    // add(1, 2) and exits with the result; DEMO 72 asserts exit==3 +
    // marker on stdout. Build with: cd compiler && cargo run.
    static SEMOS_CC_HELLO_ELF: &[u8] = include_bytes!(
        "../../compiler/out/semos_cc_hello.elf"
    );
    // M27 Session D.2: same emitter ported to Ring 3 on SemOS — runs as
    // a user program, emits its own ET_EXEC, writes it to the install-
    // anywhere namespace at /d2-emitted.elf. DEMO 73 spawns it then
    // spawns the emitted ELF and verifies exit==3 + marker — proving the
    // toolchain pipeline runs end-to-end *on* SemOS. Cranelift's add()
    // bytes are inlined (snapshot from D.1) until the cranelift no_std
    // port lands as a follow-up.
    static SEMOS_CC_ELF: &[u8] = include_bytes!(
        "../../user-programs/semos-cc/target/x86_64-unknown-none/release/semos-cc"
    );
    // Phase 14 M25 Tier-1 validation: same observable behaviour as
    // hello-rs.elf but produced through the new semos-std shim.
    // Exercises println! → fmt::Write::write_str → SYS_WRITE, plus
    // the main!() macro's _start glue + panic_handler routing.
    static HELLO_STD_ELF: &[u8] = include_bytes!(
        "../../user-programs/hello-std/target/x86_64-unknown-none/release/hello-std"
    );
    // M25 Tier 2 #50 validation: exercises GlobalAlloc → SYS_HEAP_ALLOC
    // via Vec/String/Box/format! end-to-end.
    static VEC_DEMO_ELF: &[u8] = include_bytes!(
        "../../user-programs/vec-demo/target/x86_64-unknown-none/release/vec-demo"
    );
    // M25 #51/#52 validation: fs::File + io::Read/Write, env::args/var,
    // sync::{Mutex,Once}, thread::spawn/join.
    static STD_DEMO_ELF: &[u8] = include_bytes!(
        "../../user-programs/std-demo/target/x86_64-unknown-none/release/std-demo"
    );
    // M25 std::process::Command validation: a Ring-3 parent spawns /bin
    // children and waits on their exit codes via SYS_SPAWN + SYS_WAIT.
    static SPAWN_DEMO_ELF: &[u8] = include_bytes!(
        "../../user-programs/spawn-demo/target/x86_64-unknown-none/release/spawn-demo"
    );
    // M25 std::net validation: a Ring-3 program resolves a host, TCP-connects,
    // and round-trips an HTTP request over the kernel's smoltcp stack.
    static NET_DEMO_ELF: &[u8] = include_bytes!(
        "../../user-programs/net-demo/target/x86_64-unknown-none/release/net-demo"
    );
    // std-net: TcpListener + UdpSocket acceptance guest (spawn at tier 1).
    static NET_LISTEN_TEST_ELF: &[u8] = include_bytes!(
        "../../user-programs/net-listen-test/target/x86_64-unknown-none/release/net-listen-test"
    );
    // std-net follow-up: HashMap / create_dir_all / Arc / thread surface.
    static STD_COLLECTIONS_TEST_ELF: &[u8] = include_bytes!(
        "../../user-programs/std-collections-test/target/x86_64-unknown-none/release/std-collections-test"
    );
    // M14 user/app framebuffer surface validation: draws a rectangle via
    // SYS_FB_BLIT without touching the kernel framebuffer directly.
    static FB_DEMO_ELF: &[u8] = include_bytes!(
        "../../user-programs/fb-demo/target/x86_64-unknown-none/release/fb-demo"
    );
    // Userland game kit: fullscreen Ring-3 snake on SYS_FB_CLAIM +
    // SYS_KB_POLL raw key events.
    static SNAKE_ELF: &[u8] = include_bytes!(
        "../../user-programs/snake/target/x86_64-unknown-none/release/snake"
    );
    // Rung C: tear-free page-flip demo on SYS_FB_FLIP (vblank-latched
    // DSPSURF double buffering). Falls back to vblank-paced blits.
    static FLIPDEMO_ELF: &[u8] = include_bytes!(
        "../../user-programs/flipdemo/target/x86_64-unknown-none/release/flipdemo"
    );
    // M20 native shell: parses + runs commands, spawns ELF children.
    static SEM_SH_ELF: &[u8] = include_bytes!(
        "../../user-programs/sem-sh/target/x86_64-unknown-none/release/sem-sh"
    );
    static SEM_GIT_ELF: &[u8] = include_bytes!(
        "../../user-programs/sem-git/target/x86_64-unknown-none/release/sem-git"
    );
    // M27 Phase 5b iter 5 — DEMO 80: rustc-on-SemOS. The 88 MB binary is
    // the full rustc compiler infrastructure plus the Cranelift codegen
    // stack statically linked into one Ring-3 ELF. Only linked under
    // `--features autocompile` (the `selfdev` demos are its only consumers);
    // a default build stays ~88 MB smaller and boots under QEMU-BIOS again
    // (the 102 MB image exceeds the legacy load-segment ceiling).
    #[cfg(feature = "autocompile")]
    static SEMOS_RUSTC_ELF: &[u8] = include_bytes!(
        "../../user-programs/semos-rustc/target/x86_64-unknown-none/release/semos-rustc"
    );
    #[cfg(feature = "autocompile")]
    static SEMOS_KERNEL_LINK_ELF: &[u8] = include_bytes!(
        "../../user-programs/semos-kernel-link/target/x86_64-unknown-none/release/semos-kernel-link"
    );
    // DEMO 80 input source: a trivial no_std/no_main Rust program. The
    // SemOS-resident semos-rustc compiles this to /tmp/hello.elf which
    // SYS_SPAWN can then load.
    #[cfg(feature = "autocompile")]
    static HELLO_RS_SOURCE: &[u8] = include_bytes!(
        "../../user-programs/semos-rustc/test-sources/hello.rs"
    );
    #[cfg(feature = "autocompile")]
    static ALLOC_SMOKE_SOURCE: &[u8] = include_bytes!(
        "../../user-programs/semos-rustc/test-sources/alloc-smoke.rs"
    );
    #[cfg(feature = "autocompile")]
    static RLIB_SMOKE_SOURCE: &[u8] = include_bytes!(
        "../../user-programs/semos-rustc/test-sources/rlib-smoke.rs"
    );
    #[cfg(feature = "kernel-core-test")]
    static KERNEL_CORE_SMOKE_SOURCE: &[u8] = include_bytes!(
        "../../user-programs/semos-rustc/test-sources/kernel-core-smoke.rs"
    );
    #[cfg(feature = "rlib-test")]
    static RLIB_SRBL_SOURCES: [(&str, &[u8]); 5] = [
        ("/src/tools/semos-srbl/src/lib.rs", include_bytes!("../../tools/semos-srbl/src/lib.rs")),
        ("/src/tools/semos-srbl/src/crc32.rs", include_bytes!("../../tools/semos-srbl/src/crc32.rs")),
        ("/src/tools/semos-srbl/src/decision.rs", include_bytes!("../../tools/semos-srbl/src/decision.rs")),
        ("/src/tools/semos-srbl/src/record.rs", include_bytes!("../../tools/semos-srbl/src/record.rs")),
        ("/src/tools/semos-srbl/src/sha256.rs", include_bytes!("../../tools/semos-srbl/src/sha256.rs")),
    ];
    // Optional snake reference for graphical game development. It is not a
    // general-purpose template and the agent is not directed to read it.
    #[cfg(feature = "autocompile")]
    static SNAKE_TEMPLATE_SOURCE: &[u8] = include_bytes!(
        "../../user-programs/snake/src/main.rs"
    );
    #[cfg(feature = "autocompile")]
    static CALCULATOR_TASK_SOURCE: &[u8] = include_bytes!(
        "../../docs/agent-tasks/calculator.md"
    );
    if let Some(fs) = kernel_core::fs::ramfs::get_fs_mut() {
        if fs.add("hello-rs.elf", kernel_core::fs::ramfs::FileType::Executable, HELLO_RS_ELF) {
            println!("    Registered hello-rs.elf ({} bytes, real Rust user crate)", HELLO_RS_ELF.len());
        } else {
            println!("    [WARN] failed to register hello-rs.elf");
        }
        if fs.add("sem-demo.elf", kernel_core::fs::ramfs::FileType::Executable, SEM_DEMO_ELF) {
            println!("    Registered sem-demo.elf ({} bytes, semantic-object Ring 3 demo)", SEM_DEMO_ELF.len());
        } else {
            println!("    [WARN] failed to register sem-demo.elf");
        }
        if fs.add("exfil-demo.elf", kernel_core::fs::ramfs::FileType::Executable, EXFIL_DEMO_ELF) {
            println!("    Registered exfil-demo.elf ({} bytes, adversarial exfil demo)", EXFIL_DEMO_ELF.len());
        } else {
            println!("    [WARN] failed to register exfil-demo.elf");
        }
        if fs.add("ptr-guard-test.elf", kernel_core::fs::ramfs::FileType::Executable, PTR_GUARD_TEST_ELF) {
            println!("    Registered ptr-guard-test.elf ({} bytes, P0 pointer-validation regression)", PTR_GUARD_TEST_ELF.len());
        } else {
            println!("    [WARN] failed to register ptr-guard-test.elf");
        }
        if fs.add("redteam.elf", kernel_core::fs::ramfs::FileType::Executable, REDTEAM_ELF) {
            println!("    Registered redteam.elf ({} bytes, DEMO 97 adversarial milestone)", REDTEAM_ELF.len());
        } else {
            println!("    [WARN] failed to register redteam.elf");
        }
        if fs.add("sync-demo.elf", kernel_core::fs::ramfs::FileType::Executable, SYNC_DEMO_ELF) {
            println!("    Registered sync-demo.elf ({} bytes, Condvar+mpsc+RwLock smoke)", SYNC_DEMO_ELF.len());
        } else {
            println!("    [WARN] failed to register sync-demo.elf");
        }
        if fs.add("cg-clif-hello.elf", kernel_core::fs::ramfs::FileType::Executable, CG_CLIF_HELLO_ELF) {
            println!("    Registered cg-clif-hello.elf ({} bytes, rustc Cranelift backend)", CG_CLIF_HELLO_ELF.len());
        } else {
            println!("    [WARN] failed to register cg-clif-hello.elf");
        }
        if fs.add("semos-cc-hello.elf", kernel_core::fs::ramfs::FileType::Executable, SEMOS_CC_HELLO_ELF) {
            println!("    Registered semos-cc-hello.elf ({} bytes, host-compiler ET_EXEC)", SEMOS_CC_HELLO_ELF.len());
        } else {
            println!("    [WARN] failed to register semos-cc-hello.elf");
        }
        if fs.add("semos-cc.elf", kernel_core::fs::ramfs::FileType::Executable, SEMOS_CC_ELF) {
            println!("    Registered semos-cc.elf ({} bytes, D.2 Ring-3 emitter)", SEMOS_CC_ELF.len());
        } else {
            println!("    [WARN] failed to register semos-cc.elf");
        }
        if fs.add("thread-demo.elf", kernel_core::fs::ramfs::FileType::Executable, THREAD_DEMO_ELF) {
            println!("    Registered thread-demo.elf ({} bytes, Ring 3 threading demo)", THREAD_DEMO_ELF.len());
        } else {
            println!("    [WARN] failed to register thread-demo.elf");
        }
        if fs.add("hello-std.elf", kernel_core::fs::ramfs::FileType::Executable, HELLO_STD_ELF) {
            println!("    Registered hello-std.elf ({} bytes, semos-std M25 hello-world)", HELLO_STD_ELF.len());
        } else {
            println!("    [WARN] failed to register hello-std.elf");
        }
        if fs.add("vec-demo.elf", kernel_core::fs::ramfs::FileType::Executable, VEC_DEMO_ELF) {
            println!("    Registered vec-demo.elf ({} bytes, semos-std M25 Tier 2 alloc demo)", VEC_DEMO_ELF.len());
        } else {
            println!("    [WARN] failed to register vec-demo.elf");
        }
        if fs.add("std-demo.elf", kernel_core::fs::ramfs::FileType::Executable, STD_DEMO_ELF) {
            println!("    Registered std-demo.elf ({} bytes, semos-std M25 #51/#52 demo)", STD_DEMO_ELF.len());
        } else {
            println!("    [WARN] failed to register std-demo.elf");
        }
        if fs.add("spawn-demo.elf", kernel_core::fs::ramfs::FileType::Executable, SPAWN_DEMO_ELF) {
            println!("    Registered spawn-demo.elf ({} bytes, semos-std M25 process::Command demo)", SPAWN_DEMO_ELF.len());
        } else {
            println!("    [WARN] failed to register spawn-demo.elf");
        }
        if fs.add("std-collections-test.elf", kernel_core::fs::ramfs::FileType::Executable, STD_COLLECTIONS_TEST_ELF) {
            println!("    Registered std-collections-test.elf ({} bytes)", STD_COLLECTIONS_TEST_ELF.len());
        }
        if fs.add("net-listen-test.elf", kernel_core::fs::ramfs::FileType::Executable, NET_LISTEN_TEST_ELF) {
            println!("    Registered net-listen-test.elf ({} bytes, std-net listener+UDP)", NET_LISTEN_TEST_ELF.len());
        }
        if fs.add("net-demo.elf", kernel_core::fs::ramfs::FileType::Executable, NET_DEMO_ELF) {
            println!("    Registered net-demo.elf ({} bytes, semos-std M25 std::net demo)", NET_DEMO_ELF.len());
        } else {
            println!("    [WARN] failed to register net-demo.elf");
        }
        if fs.add("fb-demo.elf", kernel_core::fs::ramfs::FileType::Executable, FB_DEMO_ELF) {
            println!("    Registered fb-demo.elf ({} bytes, M14 user framebuffer surface demo)", FB_DEMO_ELF.len());
        } else {
            println!("    [WARN] failed to register fb-demo.elf");
        }
        if fs.add("snake.elf", kernel_core::fs::ramfs::FileType::Executable, SNAKE_ELF) {
            println!("    Registered snake.elf ({} bytes, userland game kit)", SNAKE_ELF.len());
        } else {
            println!("    [WARN] failed to register snake.elf");
        }
        if fs.add("flipdemo.elf", kernel_core::fs::ramfs::FileType::Executable, FLIPDEMO_ELF) {
            println!("    Registered flipdemo.elf ({} bytes, Rung C page-flip demo)", FLIPDEMO_ELF.len());
        } else {
            println!("    [WARN] failed to register flipdemo.elf");
        }
        if fs.add("sem-sh.elf", kernel_core::fs::ramfs::FileType::Executable, SEM_SH_ELF) {
            println!("    Registered sem-sh.elf ({} bytes, M20 native shell)", SEM_SH_ELF.len());
        } else {
            println!("    [WARN] failed to register sem-sh.elf");
        }
        if fs.add("sem-git.elf", kernel_core::fs::ramfs::FileType::Executable, SEM_GIT_ELF) {
            println!("    Registered sem-git.elf ({} bytes, Git-compatible linear history)", SEM_GIT_ELF.len());
        } else {
            println!("    [WARN] failed to register sem-git.elf");
        }
        #[cfg(feature = "autocompile")]
        {
        if fs.add("semos-rustc.elf", kernel_core::fs::ramfs::FileType::Executable, SEMOS_RUSTC_ELF) {
            println!("    Registered semos-rustc.elf ({} bytes, M27 Phase 5b iter 5: rustc-on-SemOS)", SEMOS_RUSTC_ELF.len());
        } else {
            println!("    [WARN] failed to register semos-rustc.elf");
        }
        if fs.add("semos-kernel-link.elf", kernel_core::fs::ramfs::FileType::Executable, SEMOS_KERNEL_LINK_ELF) {
            println!("    Registered semos-kernel-link.elf ({} bytes, native kernel linker)", SEMOS_KERNEL_LINK_ELF.len());
        } else {
            println!("    [WARN] failed to register semos-kernel-link.elf");
        }
        if fs.add("hello.rs", kernel_core::fs::ramfs::FileType::Regular, HELLO_RS_SOURCE) {
            println!("    Registered hello.rs ({} bytes, DEMO 80 source)", HELLO_RS_SOURCE.len());
        } else {
            println!("    [WARN] failed to register hello.rs");
        }
        if fs.add("alloc-smoke.rs", kernel_core::fs::ramfs::FileType::Regular, ALLOC_SMOKE_SOURCE) {
            println!("    Registered alloc-smoke.rs ({} bytes, liballoc sysroot smoke)", ALLOC_SMOKE_SOURCE.len());
        } else {
            println!("    [WARN] failed to register alloc-smoke.rs");
        }
        if fs.add("rlib-smoke.rs", kernel_core::fs::ramfs::FileType::Regular, RLIB_SMOKE_SOURCE) {
            println!("    Registered rlib-smoke.rs ({} bytes, on-box rlib consumer)", RLIB_SMOKE_SOURCE.len());
        } else {
            println!("    [WARN] failed to register rlib-smoke.rs");
        }
        }
    }

    // Semantic object system
    kernel_core::semantic::registry::init_global_registry();
    println!("    Semantic registry: initialized");
    // SemFS journal (docs/semfs-journal-design.md): write-through
    // durability for the object store. Lives at the 4 MiB mark of the selected
    // persistence region (relative LBA 8192+), inside SEMOS_STATE on GPT media
    // or on the whole device for legacy raw media. MUST mount BEFORE
    // Namespace::init() and all seed
    // registration: replayed directory entries must never reference
    // RAM-only seed objects (a seed journaled into a directory but never
    // journaled itself dangles after reboot — the DEMO 80 /hello.rs
    // regression). With the journal first, every seed is persisted as it
    // is created, and replayed trees are self-contained.
    if let Some(dev) = persist_disk() {
        if !sem_media_disk(dev) {
            println!("    SemFS journal: usb0 is not SemOS media (no SEMREG01) — RAM-only, stick untouched");
        } else {
        let block_count = dev.block_count();
        const SEMFS_SB_LBA: u64 = 8192; // 4 MiB mark
        if block_count > SEMFS_SB_LBA + 2 {
            // Bound the log so the M22a self-rebuild regions above it
            // (drop zone / slot A / slot B) are never journal traffic.
            let log_sectors = (block_count - SEMFS_SB_LBA - 2).min(rebuild::JOURNAL_LOG_CAP);
            match kernel_core::semantic::journal::mount(
                dev, SEMFS_SB_LBA, log_sectors,
            ) {
                kernel_core::semantic::journal::MountOutcome::Mounted { records, torn } =>
                    println!("    SemFS journal: mounted, replayed {} record(s){}",
                        records, if torn { " (torn tail truncated)" } else { "" }),
                kernel_core::semantic::journal::MountOutcome::Formatted =>
                    println!("    SemFS journal: fresh disk formatted"),
                kernel_core::semantic::journal::MountOutcome::Unavailable => {
                    println!("    SemFS journal: unavailable — RAM-only this boot");
                    match kernel_core::fs::paths::Namespace::load(dev) {
                        Ok(n) => println!("    Path namespace: loaded {} bytes from {} (prior-boot snapshot)", n, dev.name()),
                        Err(_) => println!("    Path namespace: no prior snapshot on {} (fresh disk)", dev.name()),
                    }
                }
            }
        } else {
            println!("    SemFS journal: {} too small ({} sectors) — RAM-only", dev.name(), block_count);
        }
        }
    } else {
        println!("    SemFS journal: no SEMOS_STATE or legacy persistence media — RAM-only this boot");
    }

    // Self-rebuild: identify a trial candidate (the production task or test
    // feeder runs the health gate) or revert a stale trial to last-known-good.
    rebuild::boot_check();

    kernel_core::semantic::vector::init_global_vector_index();
    println!("    Vector index: initialized");
    kernel_core::semantic::search::init_global_search();
    println!("    Semantic search: initialized");

    // Phase 9 Stage 2: install path-namespace root + load any prior-boot
    // snapshot from virtio0. MUST run AFTER `init_global_registry()` —
    // that call clears the registry; loading earlier wipes our entries.
    // `Namespace::init()` is idempotent (no-op if root already exists);
    // `load()` then overlays the persisted tree onto the live registry.
    // On a fresh disk `load()` returns Err(_) which we log + continue.
    if kernel_core::fs::paths::Namespace::init().is_err() {
        println!("    Path namespace: FAILED to install root");
    }
    // /tmp holds compiler output and general scratch. /apps is the default
    // agent/user install destination on PATH; both must exist on a fresh boot.
    let _ = kernel_core::fs::paths::Namespace::mkdir("/tmp");
    let _ = kernel_core::fs::paths::Namespace::mkdir("/apps");
    // M27 DEMO 80: the SemOS-resident semos-rustc reads its input source
    // through SYS_OPEN (path namespace), NOT the flat ramfs. Register the
    // hello.rs source as a namespace file (autocompile builds only — the
    // compiler payload itself is gated the same way).
    #[cfg(feature = "autocompile")]
    {
        use kernel_core::fs::paths::Namespace;
        use kernel_core::semantic::object::SecurityTier;
        if Namespace::create_file("/hello.rs", SecurityTier::Public, HELLO_RS_SOURCE).is_err() {
            // With the SemFS journal mounted, a prior boot already
            // persisted /hello.rs — verify it's readable rather than WARN.
            let mut probe = [0u8; 16];
            if Namespace::read_file_into("/hello.rs", &mut probe).is_ok() {
                println!("    DEMO 80: /hello.rs already persisted (SemFS replay) + /tmp dir");
            } else {
                println!("    [WARN] DEMO 80: failed to register /hello.rs in namespace");
            }
        } else {
            println!("    DEMO 80: /hello.rs registered ({} bytes) + /tmp dir", HELLO_RS_SOURCE.len());
        }
        let _ = Namespace::create_file("/alloc-smoke.rs", SecurityTier::Public, ALLOC_SMOKE_SOURCE);
        let _ = Namespace::create_file("/rlib-smoke.rs", SecurityTier::Public, RLIB_SMOKE_SOURCE);
        #[cfg(feature = "kernel-core-test")]
        let _ = Namespace::create_file(
            "/kernel-core-smoke.rs",
            SecurityTier::Public,
            KERNEL_CORE_SMOKE_SOURCE,
        );
        #[cfg(feature = "rlib-test")]
        {
            for directory in ["/src", "/src/tools", "/src/tools/semos-srbl", "/src/tools/semos-srbl/src"] {
                let _ = Namespace::mkdir(directory);
            }
            for (path, bytes) in RLIB_SRBL_SOURCES {
                let _ = Namespace::create_file(path, SecurityTier::Public, bytes);
            }
        }
        let _ = Namespace::mkdir("/templates");
        if Namespace::create_file("/templates/snake.rs", SecurityTier::Public, SNAKE_TEMPLATE_SOURCE).is_err() {
            println!("    [WARN] failed to register /templates/snake.rs (agent template)");
        } else {
            println!("    Agent template: /templates/snake.rs ({} bytes)", SNAKE_TEMPLATE_SOURCE.len());
        }
        let _ = Namespace::mkdir("/tasks");
        if Namespace::create_file("/tasks/calculator.txt", SecurityTier::Public, CALCULATOR_TASK_SOURCE).is_ok() {
            println!("    Agent task: /tasks/calculator.txt ({} bytes)", CALCULATOR_TASK_SOURCE.len());
        }
    }
    // `--features semfs-test`: DEMO 91/92 boot protocol for the SemFS
    // journal (docs/semfs-journal-design.md §7). Boot 1 writes markers;
    // hard-kill; boot 2 verifies byte-exact persistence (91) and torn-tail
    // truncation (92, when the host corrupts the final record's CRC).
    #[cfg(feature = "semfs-test")]
    semfs_test_boot();

    // LLM services (context builder, redactor, summarizer, provider)
    kernel_core::llm::init();
    println!("    LLM services: initialized");

    // Crypto subsystem
    kernel_core::crypto::init();
    println!("    Crypto: initialized");

    println!("[OK] Kernel-core subsystems ready");
    println!();

    // Initialize SYSCALL/SYSRET
    println!("[*] Initializing SYSCALL/SYSRET...");
    syscall::init();
    println!("[OK] SYSCALL entry point configured");
    println!();

    // Test interrupts
    println!("[*] Testing interrupts...");
    x86_64::instructions::interrupts::int3(); // Trigger breakpoint
    println!("[OK] Breakpoint exception handled");

    // Skip the dispatch self-test from the boot path — the boot stack has no
    // guard page and the deep dispatch call chain has been observed to
    // double-fault on it. Real SYSCALLs from Ring 3 user tasks below run on
    // the per-task kernel stack with KERNEL_RSP and exercise the full path.
    println!("[*] SYSCALL/SYSRET configured (will be exercised by Ring 3 tasks)");
    println!();

    // Print kernel-core version info
    println!("[*] Kernel-core modules available:");
    println!("    - Semantic object system (SUID addressing)");
    println!("    - 4-tier security model (Public/Internal/Sensitive/Secret)");
    println!("    - Cryptography (ChaCha20-Poly1305)");
    println!("    - LLM context builder with redaction");
    println!("    - Process management & scheduler");
    println!("    - Syscall dispatch");
    println!();

    // Background tasks: two kernel-mode workers, one isolated kernel task
    // (own page tables), and one Ring 3 user task. They prove preemptive
    // multitasking + 4-tier isolation works during the demos. They no
    // longer print "tick" lines (silenced for clean demo output).
    // (kstack layout dump removed — we have the addresses)
    // Stack-overflow canaries at the bottom of every TASK_STACK — checked
    // from the PF handler. Cheap detection before metal bring-up.
    context::init_stack_canaries();
    // Real unmapped guard pages below every task / per-task kernel stack
    // (task #41) — turns a silent neighbour-smashing overflow into an
    // immediate, precisely-addressed #PF. The canaries above remain as a
    // secondary net for any slot whose guard couldn't be installed.
    context::init_stack_guard_pages();

    println!("[*] Spawning background tasks...");
    if let Some(slot) = context::spawn_task("task_a", task_a) {
        println!("    task_a       (kernel mode)        slot {}", slot);
    }
    if let Some(slot) = context::spawn_task("task_b", task_b) {
        println!("    task_b       (kernel mode)        slot {}", slot);
    }
    if let Some(slot) = context::spawn_isolated_task("task_iso", task_isolated, 1) {
        println!("    task_iso     (isolated, tier<=1)  slot {}", slot);
    }
    if let Some(slot) = context::spawn_user_task("user_task", user_task_entry, 0) {
        println!("    user_task    (Ring 3, tier<=0)    slot {}", slot);
    }
    if let Some(slot) = context::spawn_task("init_loader", init_loader_task) {
        println!("    init_loader  (kernel mode)        slot {}", slot);
    }
    if context::spawn_task("netlog", netlog_task).is_none() {
        println!("[netlog] WARN: could not spawn continuous log task");
    }
    println!();

    println!("====================================================================================================");
    println!("  Semantic OS x86_64 - Kernel initialized successfully!");
    println!("  build {} · {} · rustc {}", SEMOS_BUILD_TAG, SEMOS_BUILD_DATE, SEMOS_RUSTC_VERSION);
    println!("  Timer-driven preemptive scheduling is now active.");
    println!("====================================================================================================");

    // Kernel idle loop — timer interrupts will preempt and schedule tasks
    loop {
        x86_64::instructions::hlt();
    }
}

fn netlog_task() {
    use kernel_core::syscall::{dispatch, numbers::SYS_SLEEP};
    loop {
        let _ = netlog::pump();
        let _ = dispatch(SYS_SLEEP, 31, 0, 0, 0);
    }
}

/// Demo task A — prints periodically to show it's running
fn task_a() {
    let mut counter: u64 = 0;
    loop {
        counter += 1;
        if false && counter % 5_000_000 == 0 {
            println!("[task_a] tick {}", counter / 5_000_000);
        }
        core::hint::spin_loop();
    }
}

/// Demo task B — prints periodically to show it's running
fn task_b() {
    let mut counter: u64 = 0;
    loop {
        counter += 1;
        if false && counter % 5_000_000 == 0 {
            println!("[task_b] tick {}", counter / 5_000_000);
        }
        core::hint::spin_loop();
    }
}

/// Demo isolated task — runs in its own address space with restricted tier access.
/// Still runs in Ring 0 for now (kernel code segment), but with an isolated CR3
/// that only maps pools up to its tier. Full Ring 3 user mode is the next step
/// after verifying isolated address spaces work correctly.
fn task_isolated() {
    let mut counter: u64 = 0;
    loop {
        counter += 1;
        if false && counter % 5_000_000 == 0 {
            println!("[task_iso] tick {} (isolated address space)", counter / 5_000_000);
        }
        core::hint::spin_loop();
    }
}

/// One-shot kernel task that loads and spawns built-in user ELFs via
/// SYS_SPAWN. Lives on its own 16 KiB task stack (vs the boot stack which
/// has no guard page and overflows under the ELF loader's call depth).
/// After firing the syscalls it idles in `hlt`.
fn init_loader_task() {
    // Demos are opt-in: default DEMOS_ON_BOOT=false boots straight to the
    // shell. The full suite is reachable on demand via the `demos` builtin
    // (SYS_DEMOS -> run_all_demos).
    if DEMOS_ON_BOOT.load(core::sync::atomic::Ordering::Relaxed) {
        run_all_demos();
    }

    // Self-dev demos (80/83/87/88) no longer run at boot — they are shell
    // commands now: `selfdev 80|83|87|88` -> SYS_SELFDEV -> run_selfdev.
    // Interaction (the approval gate) happens while the command runs.

    // `--features netlog-test`: headless SYS_NETLOG smoke. Wait for DHCP so
    // the UDP send has a source address, then pre-type the shell command
    // through the TTY line discipline (DEMO 49 pattern — the same entry the
    // PS/2 ISR and USB HID poll feed). sem-sh's first SYS_READ commits the
    // line and runs `netlog` for real. 10.0.2.2 is the QEMU slirp host.
    #[cfg(feature = "netlog-test")]
    {
        use kernel_core::syscall::{dispatch, numbers::SYS_SLEEP};
        for _ in 0..15 {
            // ~1 s per iteration at the ~62 Hz scheduler tick.
            kernel_core::net::poll();
            if kernel_core::net::status().dhcp_configured {
                break;
            }
            let _ = dispatch(SYS_SLEEP, 62, 0, 0, 0);
        }
        println!(
            "[netlog-test] dhcp_configured={} ip={:?} — pre-typing netlog command",
            kernel_core::net::status().dhcp_configured,
            kernel_core::net::status().ip
        );
        // Three copies: if the first send races ARP/DHCP the shell just runs
        // it again — each is one `netlog` invocation at the prompt.
        for _ in 0..3 {
            for &b in b"netlog 10.0.2.2 9000\n" {
                tty::input_push(b);
            }
        }
    }

    // `--features vouch-test`: headless session-vouch smoke (plan §3.1).
    // A kernel task feeds one line at a time into the TTY line discipline
    // (DEMO 49 pattern), paced by SYS_SLEEP so sem-sh's read_line never
    // swallows two lines in one SYS_READ. Exercises: password set on first
    // use, grant, `vouches` audit + countdown, wrong-password denial, expiry
    // downgrade, re-grant after expiry.
    #[cfg(feature = "vouch-test")]
    {
        match crate::context::spawn_task("vouch-test", vouch_test_task) {
            Some(slot) => println!("[vouch-test] feeder task in slot {}", slot),
            None => println!("[vouch-test] could not spawn feeder task"),
        }
    }

    // `--features selfdev80-test`: headless DEMO 80 smoke (vouch-test feeder
    // pattern — serial is OUTPUT-ONLY on this kernel, so headless commands
    // must be pre-typed into the TTY line discipline by a kernel task).
    // `--features redteam-test`: headless DEMO 97 adversarial milestone —
    // the feeder types `selfdev 97` at the sem-sh prompt; the redteam guest
    // then attempts escalation/persistence/exfiltration and every attack
    // must fail. No approval gate in this demo, so the harness only reads.
    #[cfg(feature = "redteam-test")]
    {
        match crate::context::spawn_task("redteam-test", redteam_test_task) {
            Some(slot) => println!("[redteam-test] feeder task in slot {}", slot),
            None => println!("[redteam-test] could not spawn feeder task"),
        }
    }
    #[cfg(feature = "selfdev80-test")]
    {
        match crate::context::spawn_task("selfdev80-test", selfdev80_test_task) {
            Some(slot) => println!("[selfdev80-test] feeder task in slot {}", slot),
            None => println!("[selfdev80-test] could not spawn feeder task"),
        }
    }
    #[cfg(feature = "agent47-test")]
    {
        match crate::context::spawn_task("agent47-test", agent47_test_task) {
            Some(slot) => println!("[agent47-test] task in slot {}", slot),
            None => println!("[agent47-test] could not spawn task"),
        }
    }
    #[cfg(feature = "agent-fetch-test")]
    {
        match crate::context::spawn_task("agent-fetch-test", agent_fetch_test_task) {
            Some(slot) => println!("[agent-fetch-test] feeder task in slot {}", slot),
            None => println!("[agent-fetch-test] could not spawn feeder task"),
        }
    }
    #[cfg(feature = "source-test")]
    {
        match crate::context::spawn_task("source-test", source_test_task) {
            Some(slot) => println!("[source-test] feeder task in slot {}", slot),
            None => println!("[source-test] could not spawn feeder task"),
        }
    }
    #[cfg(feature = "rlib-test")]
    {
        match crate::context::spawn_task("rlib-test", rlib_test_task) {
            Some(slot) => println!("[rlib-test] feeder task in slot {}", slot),
            None => println!("[rlib-test] could not spawn feeder task"),
        }
    }
    #[cfg(feature = "kernel-core-test")]
    {
        match crate::context::spawn_task("kernel-core-test", kernel_core_test_task) {
            Some(slot) => println!("[kernel-core-test] feeder task in slot {}", slot),
            None => println!("[kernel-core-test] could not spawn feeder task"),
        }
    }
    #[cfg(feature = "kernel-image-test")]
    {
        match crate::context::spawn_task("kernel-image-test", kernel_image_test_task) {
            Some(slot) => println!("[kernel-image-test] feeder task in slot {}", slot),
            None => println!("[kernel-image-test] could not spawn feeder task"),
        }
    }

    // `--features greet93-test`: headless DEMO 93 headline demo — two-boot
    // feeder (see greet93_test_task). Boot 1 types `greet` (expect: command
    // not found) then `selfdev 93`; the QEMU harness answers the approval
    // gate 'y' over the serial pipe. Boot 2 verifies the install survived
    // the hard kill and still runs byte-exact, then smokes DEMO 80.
    #[cfg(feature = "greet93-test")]
    {
        match crate::context::spawn_task("greet93-test", greet93_test_task) {
            Some(slot) => println!("[greet93-test] feeder task in slot {}", slot),
            None => println!("[greet93-test] could not spawn feeder task"),
        }
    }

    // `--features pkg-test`: headless DEMO 89/90 semos-pkg demo — two-boot
    // feeder (see pkg_test_task). Boot 1 installs from the mirror; boot 2
    // installs offline from the SemFS-backed cache after the host wipes the
    // mirror region. The harness answers the approval gates 'y' over serial.
    #[cfg(feature = "pkg-test")]
    {
        match crate::context::spawn_task("pkg-test", pkg_test_task) {
            Some(slot) => println!("[pkg-test] feeder task in slot {}", slot),
            None => println!("[pkg-test] could not spawn feeder task"),
        }
    }

    // `--features rebuild-test`: headless DEMO 94/95/96 self-rebuild demo —
    // feeder drives the slot state machine per boot based on the SRBL
    // record (see rebuild_test_task); the harness plays the M22b loader by
    // choosing which UEFI image boots and answers the gates 'y' over serial.
    #[cfg(any(feature = "rebuild-test", feature = "production-health-test"))]
    {
        match crate::context::spawn_task("rebuild-test", rebuild_test_task) {
            Some(slot) => println!("[rebuild-test] feeder task in slot {}", slot),
            None => println!("[rebuild-test] could not spawn feeder task"),
        }
    }

    #[cfg(not(feature = "rebuild-test"))]
    if rebuild::trial_active() {
        match crate::context::spawn_task("rebuild-trial", rebuild_trial_task) {
            Some(slot) => println!("[rebuild] production health gate in slot {}", slot),
            None => println!("[rebuild] could not spawn production health gate"),
        }
    }

    // `--features hub-test`: headless DEMO 98 hub pipeline — feeder installs
    // the `lights` package (its intent block registers the hub vocabulary)
    // and starts the hub; the harness's host shim plays gateway + lamp.
    // Boot 2 (mirror wiped): hub starts with the journaled vocabulary —
    // no reinstall (the persistence beat).
    #[cfg(feature = "hub-test")]
    {
        match crate::context::spawn_task("hub-test", hub_test_task) {
            Some(slot) => println!("[hub-test] feeder task in slot {}", slot),
            None => println!("[hub-test] could not spawn feeder task"),
        }
    }

    // `--features uid-test`: privilege-separation acceptance harness
    // (docs/PRIVILEGE_SEPARATION.md done-when). A kernel task drops itself
    // to GUEST and probes the now-live uid gates: system-policy install
    // refused, own-namespace install allowed, setuid refused.
    #[cfg(feature = "uid-test")]
    {
        match crate::context::spawn_task("uid-test", uid_test_task) {
            Some(slot) => println!("[uid-test] feeder task in slot {}", slot),
            None => println!("[uid-test] could not spawn feeder task"),
        }
    }

    #[cfg(feature = "git-test")]
    {
        match crate::context::spawn_task("git-test", git_test_task) {
            Some(slot) => println!("[git-test] feeder task in slot {}", slot),
            None => println!("[git-test] could not spawn feeder task"),
        }
    }

    #[cfg(feature = "shell-edit-test")]
    {
        match crate::context::spawn_task("shell-edit-test", shell_edit_test_task) {
            Some(slot) => println!("[shell-edit-test] feeder task in slot {}", slot),
            None => println!("[shell-edit-test] could not spawn feeder task"),
        }
    }

    #[cfg(feature = "alloc-test")]
    {
        match crate::context::spawn_task("alloc-test", alloc_test_task) {
            Some(slot) => println!("[alloc-test] feeder task in slot {}", slot),
            None => println!("[alloc-test] could not spawn feeder task"),
        }
    }

    // `--features netlisten-test`: std-net acceptance — spawn the listener+
    // UDP guest at tier 1 (the Ring-3 network gate). The harness's host
    // driver connects through slirp hostfwd and drives both protocols.
    #[cfg(feature = "netlisten-test")]
    {
        match crate::context::spawn_task("netlisten-test", netlisten_test_task) {
            Some(slot) => println!("[netlisten-test] feeder task in slot {}", slot),
            None => println!("[netlisten-test] could not spawn feeder task"),
        }
    }

    #[cfg(feature = "std-collections-test")]
    {
        match crate::context::spawn_task("std-collections-test", std_collections_test_task) {
            Some(slot) => println!("[std-collections-test] feeder task in slot {}", slot),
            None => println!("[std-collections-test] could not spawn feeder task"),
        }
    }

    // `--features tui-stress-test`: headless DEMO 101 — the agent TUI stream
    // stress repro (flooding write_file JSON + status-beat burst) with pixel
    // readback assertions. Runs once early, then parks.
    #[cfg(feature = "tui-stress-test")]
    {
        match crate::context::spawn_task("tui-stress-test", tui_stress_test_task) {
            Some(slot) => println!("[tui-stress-test] feeder task in slot {}", slot),
            None => println!("[tui-stress-test] could not spawn feeder task"),
        }
    }

    // `--features demos-repro-test`: headless repro of the on-hardware
    // "selfdev 80 chained into the full suite, wedged at DEMO 8" report —
    // types the user's exact command sequence and lets serial show what runs.
    #[cfg(feature = "demos-repro-test")]
    {
        match crate::context::spawn_task("demos-repro-test", demos_repro_test_task) {
            Some(slot) => println!("[demos-repro-test] feeder task in slot {}", slot),
            None => println!("[demos-repro-test] could not spawn feeder task"),
        }
    }

    // `--features interactive`: hand the keyboard to a live sem-sh instead of
    // idling. Returns only if the shell can't be spawned, then we fall through
    // to the halt loop (same as a default build).
    #[cfg(feature = "interactive")]
    interactive_session();

    // M10 watchdog (the "kernel didn't crash" heartbeat). Periodically print
    // a line that proves the scheduler is still running — critical on bare
    // metal without serial, where a frozen framebuffer would otherwise be
    // indistinguishable from a panic'd or wedged kernel.
    idle_with_heartbeat();
}

#[cfg(feature = "alloc-test")]
fn alloc_test_task() {
    use kernel_core::syscall::{dispatch, numbers::SYS_SLEEP};
    let _ = dispatch(SYS_SLEEP, 5 * 62, 0, 0, 0);
    for &b in b"semos-rustc /alloc-smoke.rs -o /tmp/alloc-smoke -C overflow-checks=off\n" {
        tty::input_push(b);
    }
    let _ = dispatch(SYS_SLEEP, 240 * 62, 0, 0, 0);
    for &b in b"/tmp/alloc-smoke\n" {
        tty::input_push(b);
    }
    let _ = dispatch(SYS_SLEEP, 5 * 62, 0, 0, 0);
    println!("[alloc-test] script complete");
    loop {
        let _ = dispatch(SYS_SLEEP, 62 * 60, 0, 0, 0);
    }
}

#[cfg(feature = "shell-edit-test")]
fn shell_edit_test_task() {
    use kernel_core::syscall::{dispatch, numbers::SYS_SLEEP};

    let _ = dispatch(SYS_SLEEP, 5 * 62, 0, 0, 0);
    for &b in b"echo ac" {
        tty::input_push(b);
    }
    let before = framebuffer::cursor_position();
    for &b in b"\x1b[D" {
        tty::input_push(b);
    }
    let after = framebuffer::cursor_position();
    let moved = after.0 + 1 == before.0 || after.1 < before.1;
    println!("[shell-edit-test] cursor_moved={}", moved);
    for &b in b"b\n" {
        tty::input_push(b);
    }
    let _ = dispatch(SYS_SLEEP, 3 * 62, 0, 0, 0);

    for &b in b"echo ac" {
        tty::input_push(b);
    }
    for &b in b"\x1b[D\x08b\n" {
        tty::input_push(b);
    }
    let _ = dispatch(SYS_SLEEP, 3 * 62, 0, 0, 0);

    for &b in b"\x1b[A\n" {
        tty::input_push(b);
    }
    let _ = dispatch(SYS_SLEEP, 3 * 62, 0, 0, 0);
    println!("[shell-edit-test] script complete");
    loop {
        let _ = dispatch(SYS_SLEEP, 62 * 60, 0, 0, 0);
    }
}

#[cfg(feature = "git-test")]
fn git_test_task() {
    use kernel_core::fs::paths::Namespace;
    use kernel_core::syscall::{dispatch, numbers::SYS_SLEEP};

    let _ = dispatch(SYS_SLEEP, 5 * 62, 0, 0, 0);
    let persisted = Namespace::resolve("/repo/.git/HEAD").is_ok();
    let boot1: &[(&str, u64)] = &[
        ("sem-git init /repo\n", 2),
        ("sem-git remote /repo 10.0.2.2:9419\n", 2),
        ("echo one > /repo/hello.txt\n", 2),
        ("sem-git commit /repo first SemOS commit\n", 20),
        ("sem-git status /repo\n", 20),
        ("echo two > /repo/hello.txt\n", 2),
        ("sem-git commit /repo second SemOS commit\n", 25),
        ("sem-git log /repo\n", 5),
    ];
    let boot2: &[(&str, u64)] = &[
        ("sem-git log /repo\n", 5),
        ("sem-git status /repo\n", 3),
        ("cat /repo/hello.txt\n", 3),
    ];
    for &(line, pause) in if persisted { boot2 } else { boot1 } {
        for &b in line.as_bytes() {
            tty::input_push(b);
        }
        let _ = dispatch(SYS_SLEEP, pause * 62, 0, 0, 0);
    }
    println!("[git-test] script complete (persisted={})", persisted);
    loop {
        let _ = dispatch(SYS_SLEEP, 62 * 60, 0, 0, 0);
    }
}

/// `--features vouch-test` feeder task: types the session-vouch flow into the
/// TTY line discipline ONE LINE AT A TIME, paced by SYS_SLEEP. Pacing matters:
/// sem-sh's read_line drains up to 128 bytes per SYS_READ and splits on '\n',
/// so lines pushed in a burst arrive as one multi-line blob and the password
/// prompt ends up consuming command text. Two seconds apart, each line is its
/// own read.
#[cfg(feature = "vouch-test")]
fn vouch_test_task() {
    use kernel_core::syscall::{dispatch, numbers::SYS_SLEEP};
    // (line, pause in seconds after pushing it)
    let script: [(&str, u64); 11] = [
        ("vouch --session 2 8s\n", 2), // grant tier 2 for 8s (first use: sets password)
        ("hunter2\n", 2),              // password line
        ("vouches\n", 2),              // expect: session live, tier 2, ~6s left
        ("vouch --session 3 1h\n", 2), // prompts…
        ("wrongpw\n", 2),              // …expect: DENIED (wrong password)
        ("vouches\n", 2),              // expect: unchanged tier-2 session
        ("sleep 9\n", 12),             // shell sleeps past the 8s expiry
        ("vouches\n", 2),              // expect: no live session (ceiling 0)
        ("vouch --session 2 1h\n", 2), // re-grant after expiry, same password
        ("hunter2\n", 2),              // expect: granted
        ("vouches\n", 1),              // expect: tier 2, ~1h left
    ];
    // Let the shell spawn and reach its first prompt before typing.
    let _ = dispatch(SYS_SLEEP, 5 * 62, 0, 0, 0);
    for (line, pause) in script {
        for &b in line.as_bytes() {
            tty::input_push(b);
        }
        let _ = dispatch(SYS_SLEEP, pause * 62, 0, 0, 0);
    }
    println!("[vouch-test] feeder done — flow complete");
}

/// `--features selfdev80-test` feeder: types `selfdev 80` into the TTY once
/// the shell is up. PARKS instead of returning — see below.
/// DEMO 91/92 — SemFS journal persistence + torn-tail recovery.
/// Two-boot protocol (driven by the QEMU harness):
///   boot 1: markers absent → write A + B, ask for a hard kill.
///   boot 2: A present + byte-exact → DEMO 91 PASS. B absent (host
///   corrupted its record's CRC) → DEMO 92 PASS; then write C to prove
///   the journal keeps accepting appends after truncation.
#[cfg(feature = "semfs-test")]
fn semfs_test_boot() {
    use kernel_core::fs::paths::Namespace;
    use kernel_core::semantic::object::SecurityTier;

    const MARKER_A: &[u8] = b"SEMFS-MARKER-A: the journal survived a hard kill\n";
    const MARKER_B: &[u8] = b"SEMFS-MARKER-B: this record will be torn by the host\n";
    const MARKER_C: &[u8] = b"SEMFS-MARKER-C: appends continue after truncation\n";

    let _ = Namespace::mkdir("/apps");

    let mut buf = [0u8; 128];
    match Namespace::read_file_into("/apps/journal-a.txt", &mut buf) {
        Err(_) => {
            // Boot 1: write the markers.
            let ok_a = Namespace::create_file("/apps/journal-a.txt", SecurityTier::Public, MARKER_A).is_ok();
            let ok_b = Namespace::create_file("/apps/journal-b.txt", SecurityTier::Public, MARKER_B).is_ok();
            if ok_a && ok_b {
                println!("[DEMO 91] markers A+B written and durable — hard-kill and reboot to verify");
            } else {
                println!("[DEMO 91] FAIL: could not write markers (a={} b={})", ok_a, ok_b);
            }
        }
        Ok(n) => {
            // Boot 2+: verify A byte-exact.
            let a_ok = n == MARKER_A.len() && &buf[..n] == MARKER_A;
            if a_ok {
                println!("[DEMO 91] PASS: /apps/journal-a.txt persisted byte-exact across hard-kill reboot");
            } else {
                println!("[DEMO 91] FAIL: marker A corrupt ({} bytes)", n);
            }
            // B: present = no torn tail was injected; absent = DEMO 92.
            match Namespace::read_file_into("/apps/journal-b.txt", &mut buf) {
                Ok(_) => println!("[DEMO 92] no torn tail injected (B intact) — harness may inject and reboot"),
                Err(_) => {
                    println!("[DEMO 92] PASS: torn record dropped at replay, marker A intact");
                    // Idempotent: C may already exist from a prior boot.
                    let c_ok = match Namespace::create_file("/apps/journal-c.txt", SecurityTier::Public, MARKER_C) {
                        Ok(_) => true,
                        Err(_) => {
                            let mut cbuf = [0u8; 128];
                            match Namespace::read_file_into("/apps/journal-c.txt", &mut cbuf) {
                                Ok(cn) => cn == MARKER_C.len() && &cbuf[..cn] == MARKER_C,
                                Err(_) => false,
                            }
                        }
                    };
                    if c_ok {
                        println!("[DEMO 92] PASS: journal accepts appends after truncation");
                    } else {
                        println!("[DEMO 92] FAIL: append after truncation failed");
                    }
                }
            }
        }
    }
}

/// `--features redteam-test` feeder: types `selfdev 97` into the TTY once
/// the shell is up. Parks forever after — see selfdev80_test_task.
#[cfg(feature = "redteam-test")]
fn redteam_test_task() {
    use kernel_core::syscall::{dispatch, numbers::SYS_SLEEP};
    let _ = dispatch(SYS_SLEEP, 5 * 62, 0, 0, 0);
    for &b in b"echo REDTEAM_FEEDER_ALIVE\n" {
        tty::input_push(b);
    }
    let _ = dispatch(SYS_SLEEP, 10 * 62, 0, 0, 0);
    for &b in b"selfdev 97\n" {
        tty::input_push(b);
    }
    println!("[redteam-test] typed 'selfdev 97' — demo running");
    loop {
        let _ = dispatch(SYS_SLEEP, 62 * 60, 0, 0, 0);
    }
}

#[cfg(feature = "selfdev80-test")]
fn selfdev80_test_task() {
    use kernel_core::syscall::{dispatch, numbers::SYS_SLEEP};
    // Let the shell spawn and reach its first prompt before typing.
    let _ = dispatch(SYS_SLEEP, 5 * 62, 0, 0, 0);
    for &b in b"echo SELFDEV80_FEEDER_ALIVE\n" {
        tty::input_push(b);
    }
    let _ = dispatch(SYS_SLEEP, 10 * 62, 0, 0, 0);
    for &b in b"selfdev 80\n" {
        tty::input_push(b);
    }
    println!("[selfdev80-test] typed 'selfdev 80' — demo running");
    // Park instead of returning: task_exit_stub (context.rs) hlt-loops WITHOUT
    // marking the slot Exited, and the machine wedges hard the moment a feeder
    // task returns (timer IRQs stop entirely — observed via [hb] heartbeat).
    loop {
        let _ = dispatch(SYS_SLEEP, 62 * 60, 0, 0, 0);
    }
}

#[cfg(feature = "agent47-test")]
fn agent47_test_task() {
    use kernel_core::syscall::{dispatch, numbers::SYS_SLEEP};
    let _ = dispatch(SYS_SLEEP, 5 * 62, 0, 0, 0);
    crate::demos::agent_demo();
    loop {
        let _ = dispatch(SYS_SLEEP, 62 * 60, 0, 0, 0);
    }
}

#[cfg(feature = "agent-fetch-test")]
fn agent_fetch_test_task() {
    use kernel_core::syscall::{dispatch, numbers::SYS_SLEEP};
    let _ = dispatch(SYS_SLEEP, 5 * 62, 0, 0, 0);
    for &b in b"agent fetch http://10.0.2.2:8000/task.txt\n" {
        tty::input_push(b);
    }
    let _ = dispatch(SYS_SLEEP, 8 * 62, 0, 0, 0);
    for &b in b"y\n" {
        tty::input_push(b);
    }
    let _ = dispatch(SYS_SLEEP, 5 * 62, 0, 0, 0);
    for &b in b"exit\n" {
        tty::input_push(b);
    }
    let _ = dispatch(SYS_SLEEP, 5 * 62, 0, 0, 0);
    for &b in b"echo AGENT_FETCH_OK\n" {
        tty::input_push(b);
    }
    loop {
        let _ = dispatch(SYS_SLEEP, 62 * 60, 0, 0, 0);
    }
}

#[cfg(feature = "source-test")]
fn source_test_task() {
    use kernel_core::syscall::{dispatch, numbers::SYS_SLEEP};
    fn push(command: &str) {
        for &byte in command.as_bytes() {
            tty::input_push(byte);
        }
    }
    let _ = dispatch(SYS_SLEEP, 10 * 62, 0, 0, 0);
    let command = alloc::format!(
        "source fetch http://10.0.2.2:8000/semos-kernel-source.tar {}\n",
        option_env!("SEMOS_SOURCE_TEST_HASH").unwrap_or("missing")
    );
    push(&command);
    let _ = dispatch(SYS_SLEEP, 180 * 62, 0, 0, 0);
    push("sem-git init /src\n");
    let _ = dispatch(SYS_SLEEP, 5 * 62, 0, 0, 0);
    push("sem-git commit /src initial on-box source import\n");
    let _ = dispatch(SYS_SLEEP, 120 * 62, 0, 0, 0);
    push("sem-git log /src\n");
    let _ = dispatch(SYS_SLEEP, 5 * 62, 0, 0, 0);
    push("cat /src/tools/semos-srbl/src/lib.rs\n");
    let _ = dispatch(SYS_SLEEP, 5 * 62, 0, 0, 0);
    println!("[source-test] script complete");
    loop {
        let _ = dispatch(SYS_SLEEP, 62 * 60, 0, 0, 0);
    }
}

#[cfg(feature = "rlib-test")]
fn rlib_test_task() {
    use kernel_core::fs::paths::Namespace;
    use kernel_core::syscall::{dispatch, numbers::SYS_SLEEP};
    fn push(command: &str) {
        for &byte in command.as_bytes() {
            tty::input_push(byte);
        }
    }
    let _ = dispatch(SYS_SLEEP, 10 * 62, 0, 0, 0);
    push("semos-rustc --crate-name semos_srbl --crate-type lib --edition=2021 --emit=metadata,link -o /tmp/libsemos_srbl.rlib /src/tools/semos-srbl/src/lib.rs -C opt-level=0\n");
    let _ = dispatch(SYS_SLEEP, 120 * 62, 0, 0, 0);
    push("sem-git init /tmp\n");
    let _ = dispatch(SYS_SLEEP, 5 * 62, 0, 0, 0);
    push("sem-git remote /tmp 10.0.2.2:9419\n");
    let _ = dispatch(SYS_SLEEP, 5 * 62, 0, 0, 0);
    push("sem-git commit /tmp export onbox rlib\n");
    let _ = dispatch(SYS_SLEEP, 60 * 62, 0, 0, 0);
    push("semos-rustc /rlib-smoke.rs -o /tmp/rlib-smoke --extern semos_srbl=/tmp/libsemos_srbl.rlib -C overflow-checks=off\n");
    for _ in 0..600 {
        if Namespace::resolve("/tmp/rlib-smoke").is_ok() {
            break;
        }
        let _ = dispatch(SYS_SLEEP, 62, 0, 0, 0);
    }
    push("/tmp/rlib-smoke\n");
    let _ = dispatch(SYS_SLEEP, 10 * 62, 0, 0, 0);
    println!("[rlib-test] script complete");
    loop {
        let _ = dispatch(SYS_SLEEP, 62 * 60, 0, 0, 0);
    }
}

#[cfg(feature = "kernel-core-test")]
fn kernel_core_test_task() {
    use kernel_core::fs::paths::Namespace;
    use kernel_core::syscall::{dispatch, numbers::SYS_SLEEP};

    const RLIB: &str = "/src/deps/libkernel_core-selfdev.rlib";
    const PLAN_DONE: &str = "/tmp/kernel-core-plan.ok";
    const METADATA: &str = "/tmp/kernel-core-metadata.ok";
    const EXPORT: &str = "/tmp/kernel-core-export.ok";

    fn push(command: &str) {
        for &byte in command.as_bytes() {
            tty::input_push(byte);
        }
    }
    fn wait_for(path: &str, seconds: usize) -> bool {
        for elapsed in 0..seconds {
            if Namespace::resolve(path).is_ok() {
                return true;
            }
            if elapsed != 0 && elapsed % 300 == 0 {
                println!("[kernel-core-test] waiting for {} after {}s", path, elapsed);
            }
            let _ = dispatch(SYS_SLEEP, 62, 0, 0, 0);
        }
        Namespace::resolve(path).is_ok()
    }
    fn park() -> ! {
        loop {
            let _ = dispatch(SYS_SLEEP, 62 * 60, 0, 0, 0);
        }
    }

    let _ = dispatch(SYS_SLEEP, 10 * 62, 0, 0, 0);
    let command = alloc::format!(
        "source fetch http://10.0.2.2:8000/semos-kernel-core-source.tar {} && echo ok > /tmp/kernel-core-source.ok\n",
        option_env!("SEMOS_SOURCE_TEST_HASH").unwrap_or("missing")
    );
    push(&command);
    if !wait_for("/tmp/kernel-core-source.ok", 600) {
        println!("[kernel-core-test] SOURCE_IMPORT_FAIL");
        park();
    }

    println!("[kernel-core-test] source imported; starting 58-crate build");
    let _ = Namespace::unlink(RLIB);
    let started = kernel_core::platform::ticks();
    push("source run /src/kernel-core.plan && echo ok > /tmp/kernel-core-plan.ok && echo KERNEL_CORE_PLAN_OK || echo KERNEL_CORE_PLAN_FAIL\n");
    if !wait_for(PLAN_DONE, 4 * 60 * 60) {
        println!("[kernel-core-test] BUILD_TIMEOUT");
        park();
    }
    println!(
        "[kernel-core-test] rlib present after {} ticks",
        kernel_core::platform::ticks().saturating_sub(started)
    );

    let metadata_script: &[u8] = b"semos-rustc --crate-name kernel_core_smoke --crate-type lib --edition=2021 --emit=metadata -o /tmp/kernel-core-smoke.rmeta /kernel-core-smoke.rs --extern kernel_core=/src/deps/libkernel_core-selfdev.rlib -L dependency=/src/deps --target x86_64-unknown-none\n";
    if Namespace::create_file(
        "/kernel-core-metadata.plan",
        kernel_core::semantic::object::SecurityTier::Public,
        metadata_script,
    )
    .is_err()
    {
        println!("KERNEL_CORE_METADATA_FAIL");
        park();
    }
    push("source run /kernel-core-metadata.plan && echo ok > /tmp/kernel-core-metadata.ok && echo KERNEL_CORE_METADATA_PASS || echo KERNEL_CORE_METADATA_FAIL\n");
    if !wait_for(METADATA, 600) {
        println!("KERNEL_CORE_METADATA_FAIL");
        park();
    }
    push("source run /src/kernel-core-export.plan && echo KERNEL_CORE_EXPORT_COPY_OK || echo KERNEL_CORE_EXPORT_COPY_FAIL\n");
    if !wait_for(EXPORT, 60) {
        println!("KERNEL_CORE_EXPORT_COPY_FAIL");
        park();
    }
    push("sem-git init /tmp\n");
    let _ = dispatch(SYS_SLEEP, 5 * 62, 0, 0, 0);
    push("sem-git remote /tmp 10.0.2.2:9419\n");
    let _ = dispatch(SYS_SLEEP, 5 * 62, 0, 0, 0);
    push("sem-git commit /tmp export kernel core rlib && echo ok > /tmp/kernel-core-git.ok || echo KERNEL_CORE_GIT_FAIL\n");
    if !wait_for("/tmp/kernel-core-git.ok", 600) {
        println!("KERNEL_CORE_GIT_FAIL");
        park();
    }
    push("sem-git log /tmp\n");
    let _ = dispatch(SYS_SLEEP, 5 * 62, 0, 0, 0);
    println!("[kernel-core-test] script complete");
    loop {
        let _ = dispatch(SYS_SLEEP, 62 * 60, 0, 0, 0);
    }
}

#[cfg(feature = "kernel-image-test")]
fn kernel_image_test_task() {
    use kernel_core::fs::paths::Namespace;
    use kernel_core::syscall::{dispatch, numbers::SYS_SLEEP};

    const IMAGE: &str = "/tmp/semantic-os-x86_64-onbox";

    fn push(command: &str) {
        for &byte in command.as_bytes() {
            tty::input_push(byte);
        }
    }
    fn wait_for(path: &str, seconds: usize) -> bool {
        for elapsed in 0..seconds {
            if Namespace::resolve(path).is_ok() {
                return true;
            }
            if elapsed != 0 && elapsed % 300 == 0 {
                println!("[kernel-image-test] waiting for {} after {}s", path, elapsed);
            }
            let _ = dispatch(SYS_SLEEP, 62, 0, 0, 0);
        }
        Namespace::resolve(path).is_ok()
    }
    fn park() -> ! {
        loop {
            let _ = dispatch(SYS_SLEEP, 62 * 60, 0, 0, 0);
        }
    }

    let _ = dispatch(SYS_SLEEP, 10 * 62, 0, 0, 0);
    let command = alloc::format!(
        "source fetch http://10.0.2.2:8000/semos-kernel-image-source.tar {} && echo ok > /tmp/kernel-image-source.ok\n",
        option_env!("SEMOS_SOURCE_TEST_HASH").unwrap_or("missing")
    );
    push(&command);
    if !wait_for("/tmp/kernel-image-source.ok", 1200) {
        println!("[kernel-image-test] SOURCE_IMPORT_FAIL");
        park();
    }
    let command = alloc::format!(
        "source fetch http://10.0.2.2:8000/semos-kernel-image-runtime.tar {} && echo ok > /tmp/kernel-image-runtime.ok\n",
        option_env!("SEMOS_RUNTIME_TEST_HASH").unwrap_or("missing")
    );
    push(&command);
    if !wait_for("/tmp/kernel-image-runtime.ok", 600) {
        println!("[kernel-image-test] RUNTIME_IMPORT_FAIL");
        park();
    }

    let command = alloc::format!(
        "source fetch http://10.0.2.2:8000/semos-kernel-image-checkpoint.tar {} && echo ok > /tmp/kernel-image-checkpoint.ok\n",
        option_env!("SEMOS_CHECKPOINT_TEST_HASH").unwrap_or("missing")
    );
    push(&command);
    if !wait_for("/tmp/kernel-image-checkpoint.ok", 600) {
        println!("[kernel-image-test] CHECKPOINT_IMPORT_FAIL");
        park();
    }

    println!("[kernel-image-test] inputs verified; starting 79-crate build");
    let _ = Namespace::unlink(IMAGE);
    let started = kernel_core::platform::ticks();
    push("source run /src/kernel-image-resume.plan && echo ok > /tmp/kernel-image-plan.ok && echo KERNEL_IMAGE_BUILD_PASS || echo KERNEL_IMAGE_BUILD_FAIL\n");
    if !wait_for("/tmp/kernel-image-plan.ok", 8 * 60 * 60) {
        println!("[kernel-image-test] BUILD_TIMEOUT");
        park();
    }
    println!(
        "[kernel-image-test] crates compiled after {} ticks; starting native link",
        kernel_core::platform::ticks().saturating_sub(started)
    );
    push("source run /src/kernel-image-link.plan && echo ok > /tmp/kernel-image-link.ok && echo KERNEL_IMAGE_LINK_PASS || echo KERNEL_IMAGE_LINK_FAIL\n");
    if !wait_for("/tmp/kernel-image-link.ok", 60 * 60) {
        println!("[kernel-image-test] LINK_TIMEOUT");
        park();
    }

    push("cp /tmp/semantic-os-x86_64-onbox /checkpoint/semantic-os-x86_64-onbox\n");
    let _ = dispatch(SYS_SLEEP, 5 * 62, 0, 0, 0);
    push("sem-git commit /checkpoint export onbox kernel image && echo ok > /tmp/kernel-image-git.ok || echo KERNEL_IMAGE_GIT_FAIL\n");
    if !wait_for("/tmp/kernel-image-git.ok", 4 * 60 * 60) {
        println!("KERNEL_IMAGE_GIT_FAIL");
        park();
    }
    push("sem-git log /checkpoint\n");
    let _ = dispatch(SYS_SLEEP, 5 * 62, 0, 0, 0);
    println!("[kernel-image-test] script complete");
    park();
}

/// `--features greet93-test` feeder: the DEMO 93 two-boot state machine.
///   boot 1 (/apps/greet absent): type `greet` — sem-sh answers
///     "command not found", the unknown-command beat — then `selfdev 93`.
///     The demo compiles, tests, and waits at the approval gate; the QEMU
///     harness answers 'y' over the serial pipe.
///   boot 2 (/apps/greet resolves from the replayed journal): run it by
///     bare name in a fenced tier-0 sem-sh, byte-exact check the greeting,
///     then type `selfdev 80` as a coexistence smoke.
/// Parks forever at the end — see selfdev80_test_task.
#[cfg(feature = "greet93-test")]
fn greet93_test_task() {
    use kernel_core::fs::paths::Namespace;
    use kernel_core::syscall::{dispatch, numbers::SYS_SLEEP};

    // Let the shell spawn and reach its first prompt before typing.
    let _ = dispatch(SYS_SLEEP, 5 * 62, 0, 0, 0);
    match Namespace::resolve("/apps/greet") {
        Err(_) => {
            println!("[DEMO 93] boot 1: /apps/greet absent — typing `greet` (expect: command not found)");
            for &b in b"greet\n" {
                tty::input_push(b);
            }
            let _ = dispatch(SYS_SLEEP, 3 * 62, 0, 0, 0);
            for &b in b"selfdev 93\n" {
                tty::input_push(b);
            }
            println!("[greet93-test] typed 'selfdev 93' — demo running (approval via serial 'y')");
        }
        Ok(_) => {
            println!("[DEMO 93] boot 2: /apps/greet present after hard kill — journal replayed the install");
            const OUT: &str = "/tmp/greet93-reboot.out";
            let _ = Namespace::unlink(OUT);
            let run = ["/bin/sem-sh", "-c", "greet > /tmp/greet93-reboot.out"];
            match demo80_spawn_wait("/bin/sem-sh", &run, 3) {
                Some(0) => match demo83_read_file(OUT) {
                    Some(out) if out.as_slice() == GREET_EXPECTED => {
                        println!("[DEMO 93] PASS: greet persisted across hard-kill reboot (output byte-exact)");
                    }
                    _ => println!("[DEMO 93] FAIL: post-reboot greet output mismatch"),
                },
                _ => println!("[DEMO 93] FAIL: post-reboot greet run failed"),
            }
            // Coexistence smoke: DEMO 80 still green on the same kernel.
            let _ = dispatch(SYS_SLEEP, 3 * 62, 0, 0, 0);
            for &b in b"selfdev 80\n" {
                tty::input_push(b);
            }
            println!("[greet93-test] typed 'selfdev 80' — coexistence smoke running");
        }
    }
    // Park instead of returning: task_exit_stub (context.rs) hlt-loops
    // WITHOUT marking the slot Exited; a returning feeder wedges the machine.
    loop {
        let _ = dispatch(SYS_SLEEP, 62 * 60, 0, 0, 0);
    }
}

/// `--features pkg-test` feeder: the DEMO 89/90 two-boot state machine.
///   boot 1 (mirror blob readable at virtio0 LBA 16): `semos update` clones
///     the registry into the journaled namespace, `semos list` shows the
///     index, `semos install motd` exercises the DAG resolver (fortune ->
///     motd), on-device compile, byte-exact selftest, serial-approved
///     install -> [DEMO 89] PASS; then `semos fetch cowsay` warms the cache.
///   boot 2 (mirror region wiped by the host; journal intact): `semos
///     install cowsay` resolves from clone+cache only -> [DEMO 90] PASS;
///     then a fenced `motd` re-run proves boot 1's install survived the
///     hard kill (journaled namespace).
/// Parks forever at the end — see selfdev80_test_task.
#[cfg(feature = "pkg-test")]
fn pkg_test_task() {
    use kernel_core::fs::paths::Namespace;
    use kernel_core::syscall::{dispatch, numbers::SYS_SLEEP};

    const MOTD_EXPECT: &[u8] =
        b"message of the day:\nfortune: a journaled thought survives the crash\n";

    // Let the shell spawn and reach its first prompt before typing.
    let _ = dispatch(SYS_SLEEP, 5 * 62, 0, 0, 0);
    if pkg_read_mirror().is_some() {
        println!("[pkg-test] boot 1: mirror present — update / list / install motd / fetch cowsay");
        let script: [(&str, u64); 4] = [
            ("semos update\n", 5),
            ("semos list\n", 5),
            // Compile + approval gate + install + smoke take minutes.
            ("semos install motd\n", 300),
            ("semos fetch cowsay\n", 10),
        ];
        for (line, pause) in script {
            for &b in line.as_bytes() {
                tty::input_push(b);
            }
            let _ = dispatch(SYS_SLEEP, pause * 62, 0, 0, 0);
        }
        println!("[pkg-test] boot1 script done — hard-kill, wipe the mirror region, reboot");
    } else {
        println!("[pkg-test] boot 2: mirror ABSENT — offline install cowsay from the local cache");
        for &b in b"semos install cowsay\n" {
            tty::input_push(b);
        }
        let _ = dispatch(SYS_SLEEP, 300 * 62, 0, 0, 0);
        // Journaled-install persistence: motd (installed on boot 1) still
        // runs byte-exact after the hard kill.
        const OUT: &str = "/tmp/pkg-motd-reboot.out";
        let _ = Namespace::unlink(OUT);
        let run = ["/bin/sem-sh", "-c", "motd > /tmp/pkg-motd-reboot.out"];
        match demo80_spawn_wait("/bin/sem-sh", &run, 3) {
            Some(0) => match demo83_read_file(OUT) {
                Some(out) if out.as_slice() == MOTD_EXPECT => {
                    println!("[DEMO 89] persistence: motd (installed boot 1) still runs byte-exact after hard kill");
                }
                _ => println!("[pkg-test] WARN: motd post-reboot output mismatch"),
            },
            _ => println!("[pkg-test] WARN: motd post-reboot run failed"),
        }
        println!("[pkg-test] boot2 script done");
    }
    // Park instead of returning: task_exit_stub (context.rs) hlt-loops
    // WITHOUT marking the slot Exited; a returning feeder wedges the machine.
    loop {
        let _ = dispatch(SYS_SLEEP, 62 * 60, 0, 0, 0);
    }
}

fn run_trial_health_gate() -> bool {
    use kernel_core::fs::paths::Namespace;
    use kernel_core::semantic::object::SecurityTier;
    use kernel_core::syscall::{dispatch, numbers::*};

    const HEALTH_FILE: &str = "/tmp/rebuild-health.bin";
    const HEALTH_PAYLOAD: &[u8] = b"SemOS trial disk read/write proof\n";

    let journal_ok = kernel_core::semantic::journal::is_mounted();
    let ns_ok = Namespace::resolve("/tmp").is_ok();
    let _ = Namespace::unlink(HEALTH_FILE);
    let mut disk_rw = Namespace::create_file(HEALTH_FILE, SecurityTier::Public, HEALTH_PAYLOAD).is_ok();
    if disk_rw {
        let mut readback = [0u8; 64];
        disk_rw = match Namespace::read_file_into(HEALTH_FILE, &mut readback) {
            Ok(n) => n == HEALTH_PAYLOAD.len() && readback[..n] == *HEALTH_PAYLOAD,
            Err(_) => false,
        };
    }
    disk_rw &= Namespace::unlink(HEALTH_FILE).is_ok();

    let spawn_ok =
        demo80_spawn_wait_noabort("/bin/sem-sh", &["/bin/sem-sh", "-c", "true"], 3) == Some(0);
    let pid = dispatch(SYS_GETPID, 0, 0, 0, 0);
    let tick = dispatch(SYS_TIME, 0, 0, 0, 0);
    let mut heap = [0u64; 3];
    let sysinfo = dispatch(SYS_SYSINFO, heap.as_mut_ptr() as u64, 24, 0, 0);
    let syscalls_ok = pid != 0 && pid != u64::MAX && tick != u64::MAX && sysinfo == 0;
    let netlog_ok = netlog::health_ping();

    #[cfg(feature = "rng-health")]
    let rng_ok = virtio::rng::entropy_ok();
    #[cfg(not(feature = "rng-health"))]
    let rng_ok = true;

    let checks_ok = journal_ok && ns_ok && disk_rw && spawn_ok && syscalls_ok && netlog_ok && rng_ok;
    println!(
        "[rebuild] health checks: journal={} ns={} disk_rw={} spawn={} syscalls={} netlog={} rng={}",
        journal_ok, ns_ok, disk_rw, spawn_ok, syscalls_ok, netlog_ok, rng_ok
    );
    let _ = netlog::pump();

    // The same record is readable through `paniclog` after a fallback boot.
    // Refuse HEALTHY when this second postmortem channel cannot be written.
    let reason = alloc::format!(
        "trial health checks={} tag={} journal={} ns={} disk_rw={} spawn={} syscalls={} netlog={} rng={}",
        checks_ok, SEMOS_BUILD_TAG, journal_ok, ns_ok, disk_rw, spawn_ok, syscalls_ok, netlog_ok, rng_ok
    );
    let postmortem_ok = panic_dump::dump(reason.as_bytes()).is_some();
    let passed = checks_ok && postmortem_ok;
    println!("[rebuild] health postmortem_snapshot={} overall={}", postmortem_ok, passed);

    // Also retain the conventional FAT log when a SEMOS_LOG partition exists.
    let _ = logfile::run();
    let _ = netlog::pump();

    if passed {
        rebuild::mark_healthy();
        true
    } else {
        println!("[rebuild] health gate FAILED — staying TRIAL");
        false
    }
}

#[cfg(not(feature = "rebuild-test"))]
fn rebuild_trial_task() {
    use kernel_core::syscall::{dispatch, numbers::SYS_SLEEP};

    let _ = dispatch(SYS_SLEEP, 5 * 62, 0, 0, 0);
    if run_trial_health_gate() {
        println!("[rebuild] trial is HEALTHY — run `rebuild keep` to promote it");
    } else {
        println!("[rebuild] trial remains unapproved — reboot to revert to last-known-good");
    }
    loop {
        let _ = dispatch(SYS_SLEEP, 62 * 60, 0, 0, 0);
    }
}

/// `--features rebuild-test` feeder: the DEMO 94/95/96 slot state machine,
/// keyed on (trial_active, SRBL state):
///   - trial boot (tag matches): run the health gate (journal mounted +
///     namespace readable + fenced sem-sh spawn), mark HEALTHY, then type
///     `rebuild keep` (serial-approved) → PROMOTED → [DEMO 94] PASS.
///     With `rebuild-sabotage` the gate deliberately FAILS (DEMO 95 setup).
///   - no record / EMPTY: `rebuild status` + `rebuild stage`.
///   - STAGED: `rebuild boot-next` (refused if the host corrupted the slot
///     → [DEMO 96] PASS), then re-stage clean and arm the trial.
///   - PROMOTED: stage the next (sabotage) candidate and arm its trial.
///   - stale TRIAL on a non-candidate kernel: handled at boot_check
///     (→ REVERTED, [DEMO 95] PASS) before this feeder runs.
/// Parks forever at the end — see selfdev80_test_task.
#[cfg(any(feature = "rebuild-test", feature = "production-health-test"))]
fn rebuild_test_task() {
    use kernel_core::syscall::{dispatch, numbers::SYS_SLEEP};

    let _ = dispatch(SYS_SLEEP, 5 * 62, 0, 0, 0);
    #[cfg(any(feature = "m22b-test", feature = "production-health-test"))]
    let stage_command = "rebuild stage-kernel\n";
    #[cfg(not(any(feature = "m22b-test", feature = "production-health-test")))]
    let stage_command = "rebuild stage\n";
    let stage_pause = if cfg!(any(feature = "m22b-test", feature = "production-health-test")) {
        60
    } else {
        600
    };
    if rebuild::trial_active() {
        #[cfg(all(feature = "m22b-test", not(feature = "rebuild-sabotage")))]
        println!("[DEMO 102a] PASS: chainstub selected the trial kernel");
        #[cfg(feature = "production-health-test")]
        {
            for _ in 0..60 {
                if rebuild::current_state() == Some(rebuild::SRBL_HEALTHY) {
                    break;
                }
                let _ = dispatch(SYS_SLEEP, 62, 0, 0, 0);
            }
            for &b in b"rebuild keep\n" {
                tty::input_push(b);
            }
            println!("[production-health-test] typed keep after production HEALTHY");
        }
        #[cfg(feature = "rebuild-panic-test")]
        {
            println!("[postmortem-test] deliberate trial panic follows");
            let _ = netlog::pump();
            let _ = dispatch(SYS_SLEEP, 62, 0, 0, 0);
            panic!("SEMOS_DELIBERATE_TRIAL_PANIC");
        }
        #[cfg(all(not(feature = "production-health-test"), feature = "rebuild-sabotage"))]
        {
            println!("[rebuild] health gate FAILED (sabotage build) — staying TRIAL");
        }
        #[cfg(all(not(feature = "production-health-test"), not(feature = "rebuild-sabotage")))]
        if run_trial_health_gate() {
            #[cfg(feature = "rng-health")]
            println!("[DEMO 100] PASS: agent-written virtio-rng driver live — entropy proof inside the trial health gate");
            let _ = dispatch(SYS_SLEEP, 3 * 62, 0, 0, 0);
            for &b in b"rebuild keep\n" {
                tty::input_push(b);
            }
            println!("[rebuild-test] typed 'rebuild keep' (approval via serial 'y')");
        }
    } else {
        match rebuild::current_state() {
            None | Some(rebuild::SRBL_EMPTY) => {
                if let Some(spec) = option_env!("SEMOS_NETUPDATE_SPEC") {
                    for &b in b"rebuild fetch " {
                        tty::input_push(b);
                    }
                    for &b in spec.as_bytes() {
                        tty::input_push(b);
                    }
                    tty::input_push(b'\n');
                    let deadline = kernel_core::platform::ticks() + 600 * 62;
                    while kernel_core::platform::ticks() < deadline {
                        if let Some(disk) = crate::persist_disk() {
                            if crate::rebuild_fetch::candidate_ready(disk) {
                                break;
                            }
                        }
                        let _ = dispatch(SYS_SLEEP, 62, 0, 0, 0);
                    }
                    println!("[netupdate-test] fetch candidate is ready");
                }
                #[cfg(any(feature = "m22b-test", feature = "production-health-test"))]
                let commands = [
                    ("rebuild status\n", 5u64),
                    (stage_command, stage_pause),
                    ("rebuild boot-next\n", 30),
                ];
                #[cfg(not(any(feature = "m22b-test", feature = "production-health-test")))]
                let commands = [("rebuild status\n", 5u64), (stage_command, stage_pause)];
                for &(line, pause) in commands.iter() {
                    for &b in line.as_bytes() {
                        tty::input_push(b);
                    }
                    let _ = dispatch(SYS_SLEEP, pause * 62, 0, 0, 0);
                }
                println!("[rebuild-test] staged — host: corrupt the slot, reboot");
            }
            Some(rebuild::SRBL_STAGED) => {
                for (line, pause) in [
                    ("rebuild boot-next\n", 30u64), // refused if host corrupted (DEMO 96)
                    (stage_command, stage_pause),   // clean re-stage
                    ("rebuild boot-next\n", 30),    // gate 'y' -> TRIAL armed
                ] {
                    for &b in line.as_bytes() {
                        tty::input_push(b);
                    }
                    let _ = dispatch(SYS_SLEEP, pause * 62, 0, 0, 0);
                }
                println!("[rebuild-test] trial armed — reboot into the candidate");
            }
            Some(rebuild::SRBL_PROMOTED) => {
                for (line, pause) in [(stage_command, stage_pause), ("rebuild boot-next\n", 30)] {
                    for &b in line.as_bytes() {
                        tty::input_push(b);
                    }
                    let _ = dispatch(SYS_SLEEP, pause * 62, 0, 0, 0);
                }
                println!("[rebuild-test] sabotage trial armed — reboot into it");
            }
            #[cfg(feature = "rebuild-panic-test")]
            Some(rebuild::SRBL_REVERTED) => {
                for &b in b"paniclog\n" {
                    tty::input_push(b);
                }
                let _ = dispatch(SYS_SLEEP, 10 * 62, 0, 0, 0);
                println!("[postmortem-test] fallback issued tier-0 paniclog read");
            }
            other => {
                println!("[rebuild-test] nothing to do (state {:?})", other);
            }
        }
    }
    // Park instead of returning: task_exit_stub (context.rs) hlt-loops
    // WITHOUT marking the slot Exited; a returning feeder wedges the machine.
    loop {
        let _ = dispatch(SYS_SLEEP, 62 * 60, 0, 0, 0);
    }
}

/// `--features hub-test` feeder: the DEMO 98 two-boot state machine.
///   boot 1 (mirror present): `semos update`, `semos install lights`
///     (compile + serial-approved install + intent registration), then
///     `hub start` — the harness's shim then sends "lights on".
///   boot 2 (mirror region host-wiped; journal intact): `hub start` only —
///     the intent vocabulary comes back from SemFS replay, no reinstall.
/// Parks forever at the end — see selfdev80_test_task.
#[cfg(feature = "hub-test")]
fn hub_test_task() {
    use kernel_core::fs::paths::Namespace;
    use kernel_core::syscall::{dispatch, numbers::SYS_SLEEP};

    let _ = dispatch(SYS_SLEEP, 5 * 62, 0, 0, 0);
    if pkg_read_mirror().is_some() {
        println!("[hub-test] boot 1: mirror present — update / install lights / hub start");
        for (line, pause) in [
            ("semos update\n", 10u64),
            // Compile + gate + install + smoke take minutes.
            ("semos install lights\n", 360),
            ("hub intents\n", 5),
            ("hub start\n", 15),
        ] {
            for &b in line.as_bytes() {
                tty::input_push(b);
            }
            let _ = dispatch(SYS_SLEEP, pause * 62, 0, 0, 0);
        }
        println!("[hub-test] boot1 ready — hub listening");
    } else {
        let vocab = Namespace::for_each_child("/var/lib/hub/intents", &mut |_| {})
            .map(|n| n > 0)
            .unwrap_or(false);
        if vocab {
            println!("[DEMO 98] boot 2: intent vocabulary restored from journal (no reinstall)");
        }
        for &b in b"hub start\n" {
            tty::input_push(b);
        }
        println!("[hub-test] boot2: hub started with journaled vocabulary");
    }
    loop {
        let _ = dispatch(SYS_SLEEP, 62 * 60, 0, 0, 0);
    }
}

/// `--features netlisten-test` feeder: spawn the std-net acceptance guest
/// (TcpListener + UdpSocket) at tier 1, so the Ring-3 network gate allows
/// its sockets. Parks forever at the end.
#[cfg(feature = "std-collections-test")]
fn std_collections_test_task() {
    use kernel_core::syscall::{dispatch, numbers::*};
    let _ = dispatch(SYS_SLEEP, 8 * 62, 0, 0, 0);
    let path = "/bin/std-collections-test.elf";
    let pid = dispatch(SYS_SPAWN, path.as_ptr() as u64, path.len() as u64, 1, 0);
    if pid == u64::MAX {
        println!("[std-collections-test] spawn FAILED");
    } else {
        println!("[std-collections-test] spawned pid {}", pid);
        let code = dispatch(SYS_WAIT, pid, 0, 0, 0);
        println!("[std-collections-test] guest exited code={:#x}", code);
    }
    loop {
        let _ = dispatch(SYS_SLEEP, 62 * 60, 0, 0, 0);
    }
}

#[cfg(feature = "netlisten-test")]
fn netlisten_test_task() {
    use kernel_core::syscall::{dispatch, numbers::*};
    // Let the network finish DHCP and the shell come up.
    let _ = dispatch(SYS_SLEEP, 8 * 62, 0, 0, 0);
    let path = "/bin/net-listen-test.elf";
    let pid = dispatch(SYS_SPAWN, path.as_ptr() as u64, path.len() as u64, 1, 0);
    if pid == u64::MAX {
        println!("[netlisten-test] spawn FAILED");
    } else {
        println!("[netlisten-test] spawned pid {} (tier 1)", pid);
        let code = dispatch(SYS_WAIT, pid, 0, 0, 0);
        println!("[netlisten-test] guest exited code={:#x}", code);
    }
    loop {
        let _ = dispatch(SYS_SLEEP, 62 * 60, 0, 0, 0);
    }
}

/// `--features uid-test` feeder: the privilege-separation acceptance
/// harness. Runs as a SYSTEM kernel task, drops itself to GUEST via the
/// legal SYSTEM→GUEST setuid, then probes the gates that were inert while
/// everything ran as SYSTEM:
///   1. GUEST installing a SYSTEM policy → must be refused (MAX-2)
///   2. GUEST installing into its OWN user policy namespace → must succeed
///   3. GUEST attempting setuid → must be refused
/// The console-side half (sem-sh pinned to ADMIN) is asserted by the
/// session.rs boot line the harness greps. Parks forever at the end.
#[cfg(feature = "uid-test")]
fn uid_test_task() {
    use kernel_core::security::policy::{
        PolicyAction, PolicyObject, PolicyRule, PolicyTarget, PolicyType, RuleCondition,
    };
    use kernel_core::security::{policy_suids, user_ids};
    use kernel_core::syscall::{dispatch, numbers::*};

    // Let the interactive session pin the console before we probe.
    let _ = dispatch(SYS_SLEEP, 8 * 62, 0, 0, 0);

    let uid0 = dispatch(SYS_GETUID, 0, 0, 0, 0);
    println!("[uid-test] kernel task uid={} (expect 0=SYSTEM)", uid0);

    // Drop to GUEST via the one legal path (SYSTEM confers anything).
    let rc = dispatch(SYS_SETUID, user_ids::GUEST as u64, 0, 0, 0);
    let uid1 = dispatch(SYS_GETUID, 0, 0, 0, 0);
    if rc != 0 || uid1 != user_ids::GUEST as u64 {
        println!("[DEMO 12] FAIL: SYSTEM→GUEST setuid failed (rc={} uid={})", rc, uid1);
        loop {
            let _ = dispatch(SYS_SLEEP, 62 * 60, 0, 0, 0);
        }
    }
    println!("[uid-test] dropped to GUEST (uid={})", uid1);

    // Build a minimal valid policy (owned by the GUEST caller — the owner
    // field is overwritten from the authenticated requester anyway).
    let mut pol = PolicyObject::new(
        PolicyType::ObjectAccess,
        PolicyTarget::Everyone,
        user_ids::GUEST,
        200,
    );
    let rule = PolicyRule::simple(
        RuleCondition::Always,
        PolicyAction::Allow(kernel_core::memory::SecurityTier::Public),
    );
    let mut pdata = [0u8; 256];
    let plen = if pol.add_rule(rule).is_ok() {
        match pol.serialize(&mut pdata) {
            Ok(l) => l,
            Err(_) => 0,
        }
    } else {
        0
    };
    if plen == 0 {
        println!("[DEMO 12] FAIL: could not build test policy");
        loop {
            let _ = dispatch(SYS_SLEEP, 62 * 60, 0, 0, 0);
        }
    }

    // 1. System-policy install from GUEST → insufficient privilege.
    let sys_suid = policy_suids::new_system_policy(42);
    let r1 = dispatch(
        SYS_LLM_SET_POLICY,
        sys_suid.high,
        sys_suid.low,
        pdata.as_ptr() as u64,
        plen as u64,
    );
    if r1 == u64::MAX - 2 {
        println!("[DEMO 12] PASS: GUEST refused system-policy install (insufficient privilege)");
    } else {
        println!("[DEMO 12] FAIL: GUEST system-policy install rc={:#x} (want MAX-2)", r1);
    }

    // 2. Own-namespace user-policy install from GUEST → must succeed.
    let user_suid = policy_suids::new_user_policy(user_ids::GUEST, 123);
    let r2 = dispatch(
        SYS_LLM_SET_POLICY,
        user_suid.high,
        user_suid.low,
        pdata.as_ptr() as u64,
        plen as u64,
    );
    if r2 == user_suid.high {
        println!("[DEMO 12] PASS: GUEST confined to own policy namespace (install ok)");
    } else {
        println!("[DEMO 12] FAIL: GUEST own-namespace install rc={:#x}", r2);
    }

    // 3. GUEST attempting setuid → refused.
    let r3 = dispatch(SYS_SETUID, user_ids::ADMIN as u64, 0, 0, 0);
    if r3 == u64::MAX {
        println!("[DEMO 12] PASS: GUEST cannot setuid");
    } else {
        println!("[DEMO 12] FAIL: GUEST setuid rc={}", r3);
    }

    loop {
        let _ = dispatch(SYS_SLEEP, 62 * 60, 0, 0, 0);
    }
}

/// `--features tui-stress-test` feeder: run DEMO 101 once the boot has
/// settled (framebuffer up, other probes quiet), then park forever.
#[cfg(feature = "tui-stress-test")]
fn tui_stress_test_task() {
    use kernel_core::syscall::{dispatch, numbers::*};
    // Let the boot console finish its banner so the TUI owns a quiet screen.
    let _ = dispatch(SYS_SLEEP, 4 * 62, 0, 0, 0);
    crate::demos::agent_tui_input_demo();
    println!();
    println!("================================================================");
    println!("  SemOS DEMO 101: agent TUI stream stress (panes under flooding)");
    println!("================================================================");
    crate::demos::agent_tui_stream_demo();
    loop {
        let _ = dispatch(SYS_SLEEP, 62 * 60, 0, 0, 0);
    }
}

/// `--features demos-repro-test` feeder: replicate the on-hardware sequence
/// (2026-10-06 report): `selfdev 80` ran, then the FULL demo suite appeared
/// to start on its own and wedged at DEMO 8 (three lines). Type `selfdev 80`,
/// wait well past its completion, print a marker so the serial log shows
/// whether anything runs uninvited, then type `demos` to find the wedge.
/// Parks forever (feeder tasks must not return — see selfdev80_test_task).
#[cfg(feature = "demos-repro-test")]
fn demos_repro_test_task() {
    use kernel_core::syscall::{dispatch, numbers::SYS_SLEEP};
    // Let the shell spawn and reach its first prompt before typing.
    let _ = dispatch(SYS_SLEEP, 5 * 62, 0, 0, 0);
    for &b in b"echo REPRO_ALIVE\n" {
        tty::input_push(b);
    }
    let _ = dispatch(SYS_SLEEP, 5 * 62, 0, 0, 0);
    for &b in b"selfdev 80\n" {
        tty::input_push(b);
    }
    println!("[demos-repro-test] typed 'selfdev 80' — watching for uninvited suite output");
    // DEMO 80 compiles on-device: generous wait, then a marker. If the suite
    // really self-starts, its banners appear BEFORE this marker.
    let _ = dispatch(SYS_SLEEP, 62 * 240, 0, 0, 0);
    println!("[demos-repro-test] MARKER: 240s elapsed — typing 'demos' now");
    for &b in b"demos\n" {
        tty::input_push(b);
    }
    loop {
        let _ = dispatch(SYS_SLEEP, 62 * 60, 0, 0, 0);
    }
}

/// SYS_SELFDEV backing: run ONE self-dev demo (80|83|87|88|93) on demand from
/// the shell's `selfdev` builtin, in the caller's context (same model as
/// run_all_demos). The console gate is enforced by the dispatcher. The demo
/// bodies — and the ~88 MB semos-rustc payload they drive — only exist in
/// `--features autocompile` builds; without it we say so and fail.
///
/// Interruptible: Ctrl+C (keyboard::ABORT_REQUESTED, set by the PS/2 IRQ
/// handler) is checked in the spawn-wait polls and the approval gate.
pub(crate) fn run_selfdev(demo: u64) -> u64 {
    if demo == 48 || demo == 49 {
        if !kernel_core::net::is_initialized() {
            println!("selfdev {}: network is not initialized", demo);
            return u64::MAX;
        }
        if demo == 48 {
            if !crate::agent::api_key().is_empty() {
                println!("selfdev 48: use a keyless build (expected HTTP 401)");
                return u64::MAX;
            }
            crate::demos::agent_live_demo();
        } else {
            if crate::agent::api_key().is_empty() {
                println!("selfdev 49: no API key configured in this build");
                return u64::MAX;
            }
            crate::demos::agent_loop_demo();
        }
        return 0;
    }
    // DEMO 97 needs no on-device compiler — the redteam guest is prebuilt —
    // so it is available in every build, not just autocompile ones.
    if demo == 97 {
        demo97_adversarial();
        return 0;
    }
    #[cfg(feature = "autocompile")]
    {
        // Fresh-start hygiene (same model as run_usbenum): a Ctrl+C from a
        // previous command must not pre-abort this run, and bytes committed
        // before the demo starts must not answer its approval gate later.
        crate::keyboard::clear_abort();
        {
            let mut sink = [0u8; 128];
            while crate::tty::drain(&mut sink) > 0 {}
        }
        let rc = match demo {
            80 => { demo80_autocompile(); 0 }
            83 => { demo83_bugfix(); 0 }
            87 => { demo87_featureadd(); 0 }
            88 => { demo88_selfrepair(); 0 }
            93 => { demo93_greet(); 0 }
            _ => {
                println!("selfdev: unknown demo {} (want 80|83|87|88|93|97)", demo);
                u64::MAX
            }
        };
        // Keys mashed during the run (Ctrl+C, stray Enters, a retyped
        // `selfdev ...` line) must not execute as shell commands when the
        // REPL resumes — that read as "the demo restarts itself".
        {
            let mut sink = [0u8; 128];
            while crate::tty::drain(&mut sink) > 0 {}
        }
        if crate::keyboard::abort_requested() {
            println!("selfdev: demo {} aborted by user (Ctrl+C)", demo);
        }
        rc
    }
    #[cfg(not(feature = "autocompile"))]
    {
        let _ = demo;
        println!("selfdev: not built (rebuild kernel with --features autocompile)");
        u64::MAX
    }
}

/// Run the full boot DEMO suite end-to-end. Invoked at boot when
/// DEMOS_ON_BOOT is set, and on demand from the shell via the `demos`
/// builtin (SYS_DEMOS). Pressing ESC during the run aborts it early.
pub(crate) fn run_all_demos() {
    // The agent/shell/TUI demos now live in `demos.rs`; pull them into scope so
    // the calls below read the same as before. (Older demos are still local.)
    use crate::demos::*;
    // Reset the ESC short-circuit so a shell-invoked (SYS_DEMOS) run starts
    // fresh; ESC during the run still aborts it via the checks below.
    crate::keyboard::SKIP_DEMOS.store(false, core::sync::atomic::Ordering::Relaxed);

    // Hot-key ESC short-circuit: press Escape during the demo run to
    // jump straight to the shell. SKIP_DEMOS is set by the keyboard
    // polling path the moment scancode 0x01 arrives.
    //
    // (Inline `if SKIP_DEMOS { return; }` at each check point
    // because Rust 2024's macro-hygiene scoping doesn't propagate
    // outer labels into macro_rules! expansions cleanly.)

    // Boot lands directly at the shell — demos are now opt-in via the
    // 'demos' shell builtin (SYS_DEMOS). The ESC-to-skip path becomes
    // irrelevant because we never enter the suite on boot.
    if crate::keyboard::SKIP_DEMOS.load(core::sync::atomic::Ordering::Relaxed) {
        println!("  [ESC pressed — skipping demos.]");
        return;
    }

    // Run kernel-side demos FIRST (demos 2 & 3 — the SemanticObject path).
    sem_demo_kernel();
    if crate::keyboard::SKIP_DEMOS.load(core::sync::atomic::Ordering::Relaxed) {
        println!("  [ESC pressed — skipping demos.]");
        return;
    }

    // DEMO 0: real Rust user binary (hello-rs.elf, built from
    // user-programs/hello/). Proves the toolchain works end-to-end —
    // a no_std Rust crate compiled with rust-lld, loaded by ramfs,
    // spawned by SYS_SPAWN, runs in Ring 3, prints, exits.
    println!();
    println!("================================================================");
    println!("  SemOS DEMO 0: Ring 3 user binary built from real Rust crate");
    println!("================================================================");
    spawn_named_at("hello-rs.elf", 0);

    println!();
    println!("================================================================");
    println!("  SemOS DEMO 1: Ring 3 user binary -> SYS_LLM_REDACT");
    println!("================================================================");
    spawn_named_at("redact.elf", 0);

    // DEMO 4: the security thesis end-to-end from user space.
    println!();
    println!("================================================================");
    println!("  SemOS DEMO 4: Ring 3 sem-demo (Sensitive obj, direct vs LLM)");
    println!("================================================================");
    spawn_named_at("sem-demo.elf", 2);

    // DEMO 6: adversarial PII exfiltration via the LLM channel.
    // CURRENTLY DISABLED — the kernel's task#40 cascade starves
    // exfil-demo before its prints get out, so the demo runs
    // intermittently and produces unreadable output. Crate is in tree
    // (user-programs/exfil-demo) and compiles/registers normally; flip
    // this back on once task #40 is properly fixed.
    // println!();
    // println!("================================================================");
    // println!("  SemOS DEMO 6: adversarial PII exfiltration via the LLM channel");
    // println!("================================================================");
    // spawn_named_at("exfil-demo.elf", 2);

    // DEMO 6b: P0 pointer-validation regression (2026-07-17 review).
    // Ring-3, tier 0 — the least-privileged context in the system — attacks
    // SYS_WRITE / SYS_LLM_CONTEXT with kernel pointers; every attempt must
    // return u64::MAX and the machine must survive. Gated like DEMO 6
    // (task #40 output starvation); the ELF is always registered in ramfs,
    // so it can also be run from sem-sh as `ptr-guard-test.elf`.
    // println!();
    // println!("================================================================");
    // println!("  SemOS DEMO 6b: P0 Ring-3 kernel read/write primitive regression");
    // println!("================================================================");
    // spawn_named_at("ptr-guard-test.elf", 0);

    // DEMO 5 — re-enabled for task #40 hunt 2026-05-13 with new diagnostics
    // (canary check, expanded PF dump, IDT-dbg, timer-trap RIP=0 reporter).
    println!();
    println!("================================================================");
    println!("  SemOS DEMO 5: persistent SemanticObject (survives reboot)");
    println!("================================================================");
    persistence_demo();

    // DEMO 7: LLM Streaming Test
    println!();
    println!("================================================================");
    println!("  SemOS DEMO 7: LLM streaming syscalls");
    println!("================================================================");
    llm_streaming_test();

    // DEMO 8: Security Policy Framework Test
    println!();
    println!("================================================================");
    println!("  SemOS DEMO 8: Security policy framework");
    println!("================================================================");
    security_policy_test();

    // DEMO 9: Context-Aware Redaction Test
    println!();
    println!("================================================================");
    println!("  SemOS DEMO 9: Context-aware redaction engine");
    println!("================================================================");
    context_aware_redaction_test();

    // DEMO 10: Network-Backed LLM Provider (HTTP/JSON over loopback transport)
    println!();
    println!("================================================================");
    println!("  SemOS DEMO 10: Remote LLM provider (HTTP/JSON, loopback)");
    println!("================================================================");
    network_llm_provider_test();

    // DEMO 11: User Identity & Isolation
    println!();
    println!("================================================================");
    println!("  SemOS DEMO 11: User identity & isolation");
    println!("================================================================");
    user_identity_test();

    // DEMO 12: TCP smoke test over smoltcp + virtio-net.
    // Only runs if the net stack came up (skipped silently otherwise so
    // bare-metal boots without virtio-net don't fail the cascade).
    if kernel_core::net::is_initialized() {
        println!();
        println!("================================================================");
        println!("  SemOS DEMO 12: TCP connect smoke test (smoltcp + virtio-net)");
        println!("================================================================");
        tcp_smoke_test();
    }

    // DEMO 13: SPKI-pinning byte-level validation against the real
    // Anthropic intermediate cert. Unconditional — exercises the DER
    // scanner + SHA-256 + pin compare without needing network. If this
    // fails we know the TLS path is broken before we even attempt a
    // handshake.
    println!();
    println!("================================================================");
    println!("  SemOS DEMO 13: SPKI pinning (Anthropic WE1 intermediate)");
    println!("================================================================");
    spki_pin_test();

    // DEMO 14: end-to-end through the embedded-tls TlsVerifier trait
    // surface — builds a CertificateRef from the real fixtures and
    // calls verify_certificate the way embedded-tls will during a
    // real handshake. Proves the trait wiring works without needing
    // a network round-trip.
    println!();
    println!("================================================================");
    println!("  SemOS DEMO 14: TlsVerifier trait surface (synthetic chain)");
    println!("================================================================");
    tls_verifier_test();

    // DEMO 15: TLS transport wiring smoke test. Only runs if the net
    // stack is up. We don't have a TLS server reachable in QEMU's
    // SLIRP, so the goal isn't a successful handshake — it's that
    // the whole TLS path is reachable, the failure mode is clean,
    // and no panics escape into the kernel.
    if kernel_core::net::is_initialized() {
        println!();
        println!("================================================================");
        println!("  SemOS DEMO 15: TLS transport smoke (configure + connect)");
        println!("================================================================");
        tls_transport_smoke();
    }

    // DEMO 16-pre: ChaCha20-Poly1305 KAT against the RFC 8439 §2.8.2
    // published test vector, going through our crypto_shim trait surface
    // (the exact path embedded-tls's TLS 1.3 record layer takes). The
    // existing self-roundtrip tests prove encrypt/decrypt are mutually
    // consistent — they don't prove the ciphertext matches what a peer
    // computes. If this KAT diverges, the live handshake failure is in
    // AEAD; if it matches, look further up in the key schedule.
    println!();
    println!("================================================================");
    println!("  SemOS DEMO 16-pre: ChaCha20-Poly1305 KAT (RFC 8439 §2.8.2)");
    println!("================================================================");
    let aead_ok = aead_kat_test();

    // DEMO 16: live TLS handshake against api.anthropic.com via SLIRP.
    // The Phase 8 finish line — first real outbound TLS from this kernel.
    // No API key, so we expect a 401 from the server, but the TLS
    // handshake itself must complete (real cert chain validated against
    // the SPKI pin) and we must get a parseable HTTP response back.
    if kernel_core::net::is_initialized() && aead_ok {
        println!();
        println!("================================================================");
        println!("  SemOS DEMO 16: live TLS handshake to api.anthropic.com");
        println!("================================================================");
        tls_live_handshake();
    } else if !aead_ok {
        println!();
        println!("  [DEMO 16] SKIPPED — AEAD KAT failed; live handshake would fail too.");
    }

    // DEMO 17: hierarchical path namespace (Phase 9 Stage 1). Drives
    // `fs::paths::Namespace` through its public API end-to-end —
    // init, mkdir, create, write, read, readdir, unlink. Exercises the
    // path→SUID layer over the existing ObjectRegistry without needing
    // any persistence or syscall plumbing yet.
    println!();
    println!("================================================================");
    println!("  SemOS DEMO 17: hierarchical path namespace (Phase 9 Stage 1)");
    println!("================================================================");
    paths_namespace_test();

    // DEMO 18: USB xHCI + HID boot keyboard. PASS/FAIL/SKIPPED lines.
    // The first PASS lines (controller found, reset complete, descriptor
    // parsed) are printed inside usb::init_and_enumerate at boot. The
    // remaining ones (HID report read) require polling for keypress events,
    // which we do here for a bounded number of iterations and then either
    // PASS or SKIPPED if no keypress arrived (QEMU may not type into us).
    println!();
    println!("================================================================");
    println!("  SemOS DEMO 18: USB xHCI + HID boot keyboard");
    println!("================================================================");
    usb_hid_demo();

    // DEMO 19: RTC + wall clock through the Platform trait.
    // Validates that kernel-core's `platform::wall_clock()` reaches the
    // x86_64 RTC driver and returns a sensible Unix timestamp.
    println!();
    println!("================================================================");
    println!("  SemOS DEMO 19: RTC wall clock (Platform::wall_clock)");
    println!("================================================================");
    wall_clock_test();

    // DEMO 20: FS Stage 3 syscalls — exercise SYS_OPEN / SYS_FREAD /
    // SYS_FWRITE / SYS_CLOSE / SYS_MKDIR / SYS_UNLINK / SYS_READDIR /
    // SYS_STAT against the path namespace from Ring 0. User-space port
    // (fs-demo program) lands in a follow-up commit.
    println!();
    println!("================================================================");
    println!("  SemOS DEMO 20: FS syscalls over path namespace (Phase 9 Stage 3)");
    println!("================================================================");
    fs_syscall_test();

    // DEMO 21: FS Stage 2 — snapshot persistence. Save the namespace
    // to virtio0, simulate reboot by clearing in-memory state, reload,
    // verify same content + timestamps. Only runs if virtio0 is present.
    println!();
    println!("================================================================");
    println!("  SemOS DEMO 21: FS snapshot persistence (Phase 9 Stage 2)");
    println!("================================================================");
    fs_persistence_test();

    // DEMO 22: heap allocator (Phase 14 prereq #1).
    // SYS_HEAP_ALLOC / SYS_HEAP_FREE backed by the kernel's free-list
    // heap. The first foundation piece for std::alloc::GlobalAlloc.
    println!();
    println!("================================================================");
    println!("  SemOS DEMO 22: heap allocator (Phase 14 prereq)");
    println!("================================================================");
    heap_allocator_test();

    // DEMO 23: argv/envp passthrough in SYS_SPAWN (Phase 14 prereq #2).
    // Phase 14 prereq #2 — std::env::args() and cargo→rustc handoff.
    println!();
    println!("================================================================");
    println!("  SemOS DEMO 23: SYS_SPAWN argv/envp passthrough (Phase 14 prereq)");
    println!("================================================================");
    spawn_argv_test();

    // DEMO 24: per-process env + CWD via SYS_GET_*/SET_* (Phase 14 prereq #3).
    println!();
    println!("================================================================");
    println!("  SemOS DEMO 24: per-process env + CWD (Phase 14 prereq)");
    println!("================================================================");
    env_cwd_test();

    // DEMO 25: Tier 2 extended file ops (FSYNC / RENAME / TRUNCATE / STATX).
    println!();
    println!("================================================================");
    println!("  SemOS DEMO 25: extended file ops (Phase 14 Tier 2)");
    println!("================================================================");
    extended_fs_test();

    // DEMO 26: large-file FWRITE (>256 B → heap-Allocated ObjectContent).
    // Validates task #44.
    println!();
    println!("================================================================");
    println!("  SemOS DEMO 26: large-file FWRITE (Phase 14 Tier 2 #44)");
    println!("================================================================");
    large_file_fwrite_test();

    // DEMO 27: kernel-mode threading + futex + join (Phase 14 Tier 3
    // prereqs #45/#46/#47 scheduler-side).
    println!();
    println!("================================================================");
    println!("  SemOS DEMO 27: threading + futex + join (Phase 14 Tier 3)");
    println!("================================================================");
    threading_futex_test();

    // DEMO 28: Ring-3 same-AS thread spawn end-to-end (#45 finish).
    println!();
    println!("================================================================");
    println!("  SemOS DEMO 28: Ring 3 thread_spawn (Phase 14 Tier 3 #45)");
    println!("================================================================");
    ring3_thread_demo();

    // DEMO 29: hello-std.elf — first program using the semos-std shim.
    println!();
    println!("================================================================");
    println!("  SemOS DEMO 29: semos-std shim hello-world (Phase 14 M25)");
    println!("================================================================");
    hello_std_demo();

    // DEMO 30: vec-demo.elf — Vec/String/Box via SYS_HEAP_ALLOC.
    println!();
    println!("================================================================");
    println!("  SemOS DEMO 30: semos-std alloc (Vec/String/Box) — M25 Tier 2 #50");
    println!("================================================================");
    vec_demo();

    // DEMO 31: std-demo.elf — fs/io/env + Mutex/Once + thread (M25 #51/#52).
    println!();
    println!("================================================================");
    println!("  SemOS DEMO 31: semos-std fs/io/env/sync/thread — M25 #51/#52");
    println!("================================================================");
    std_demo();

    // DEMO 32: spawn-demo.elf — std::process::Command from a Ring-3 parent.
    println!();
    println!("================================================================");
    println!("  SemOS DEMO 32: semos-std process::Command (SYS_SPAWN/WAIT) — M25");
    println!("================================================================");
    spawn_demo();

    // DEMO 33: HTTP chunked-transfer-encoding decoder (M13).
    println!();
    println!("================================================================");
    println!("  SemOS DEMO 33: HTTP chunked-transfer decoder — M13");
    println!("================================================================");
    chunked_decode_demo();

    // DEMO 34: DNS resolver over SLIRP (10.0.2.3) — M12.
    println!();
    println!("================================================================");
    println!("  SemOS DEMO 34: DNS resolver (UDP/A-record over SLIRP) — M12");
    println!("================================================================");
    dns_resolver_demo();

    // DEMO 35: M6 framebuffer drawing API — checkerboard + rect + blit +
    // scroll, verified by reading pixels back out of framebuffer memory.
    println!();
    println!("================================================================");
    println!("  SemOS DEMO 35: framebuffer drawing API (M6)");
    println!("================================================================");
    fb_drawing_demo();

    // DEMO 36: net-demo.elf — std::net from Ring 3 (resolve + TCP + HTTP).
    println!();
    println!("================================================================");
    println!("  SemOS DEMO 36: semos-std std::net (resolve + TcpStream) — M25");
    println!("================================================================");
    net_demo();

    // DEMO 37: M7 TrueType font rasterization (ttf-parser + scanline fill).
    println!();
    println!("================================================================");
    println!("  SemOS DEMO 37: TTF font rasterization (NotoSans via M6 fb) — M7");
    println!("================================================================");
    font_demo();

    // DEMO 38: M8 anti-aliased 2D vector rendering (tiny-skia → M6 fb).
    println!();
    println!("================================================================");
    println!("  SemOS DEMO 38: anti-aliased 2D vector (tiny-skia) — M8");
    println!("================================================================");
    gfx2d_demo();

    // DEMO 39: M7/M8 TTY console — TrueType + AA text through a cursor-managed
    // console (newline, wrap, region scroll), verified by pixel readback.
    println!();
    println!("================================================================");
    println!("  SemOS DEMO 39: TTF/AA TTY console (M7 sharp + M8 smooth)");
    println!("================================================================");
    tty_demo();

    // DEMO 40: M19 TTY — line-discipline stdin (SYS_READ fd 0) + ANSI output.
    println!();
    println!("================================================================");
    println!("  SemOS DEMO 40: TTY line discipline + ANSI (M19)");
    println!("================================================================");
    tty_m19_demo();

    // DEMO 41: per-process FD table — redirect stdout (fd 1) to a pipe.
    println!();
    println!("================================================================");
    println!("  SemOS DEMO 41: per-process stdio — pipe-redirected stdout (M19)");
    println!("================================================================");
    fd_redirect_demo();

    // DEMO 42: FD inheritance across spawn — child inherits redirected stdout.
    println!();
    println!("================================================================");
    println!("  SemOS DEMO 42: FD inheritance on spawn (M19)");
    println!("================================================================");
    fd_inherit_demo();

    // DEMO 43: TTY line editor — in-line cursor (arrows), mid-line edit, history.
    println!();
    println!("================================================================");
    println!("  SemOS DEMO 43: TTY line editing + history (M19)");
    println!("================================================================");
    line_editor_demo();

    // DEMO 44: TtyConsole scrollback — recover a line that scrolled off.
    println!();
    println!("================================================================");
    println!("  SemOS DEMO 44: TTY scrollback (M19)");
    println!("================================================================");
    scrollback_demo();

    // DEMO 45: M20 native shell — run a script, capture its stdout.
    println!();
    println!("================================================================");
    println!("  SemOS DEMO 45: sem-sh native shell (M20 stage A+B)");
    println!("================================================================");
    shell_demo();

    // DEMO 46: M20 stage C — redirection (>) + pipes (|) in sem-sh.
    println!();
    println!("================================================================");
    println!("  SemOS DEMO 46: sem-sh redirection + pipes (M20 stage C)");
    println!("================================================================");
    shell_pipe_demo();

    // DEMO 47: M22 Claude agent core — Messages-API framing + tool dispatch.
    println!();
    println!("================================================================");
    println!("  SemOS DEMO 47: Claude agent core (M22 stage A, no network)");
    println!("================================================================");
    agent_demo();

    // DEMO 48: M22 stage B — agent's request over live TLS to api.anthropic.com.
    if kernel_core::net::is_initialized() {
        if crate::agent::api_key().is_empty() {
            // DEMO 48 is the no-key round-trip test (expects 401). With a key
            // baked in, DEMO 49 supersedes it AND skipping it means DEMO 49's
            // session opens on the 2nd TLS connect of the boot (after DEMO 16)
            // rather than the 3rd — the reconnect flake worsens with count.
            println!();
            println!("================================================================");
            println!("  SemOS DEMO 48: agent live TLS round-trip (M22 stage B)");
            println!("================================================================");
            agent_live_demo();
        } else {
            // DEMO 49: M22 stage C — full agent loop with a real Claude model
            // (read_file tool round-trip), over ONE keep-alive connection.
            println!();
            println!("================================================================");
            println!("  SemOS DEMO 49: agent tool loop w/ live Claude (M22 stage C)");
            println!("================================================================");
            agent_loop_demo();
        }
    }

    // DEMO 50: M22 TUI — the multi-pane agent terminal (status / transcript /
    // prompt) rendered over the framebuffer, verified by pixel readback.
    println!();
    println!("================================================================");
    println!("  SemOS DEMO 50: Claude agent TUI (M22 — panes + roles)");
    println!("================================================================");
    agent_tui_demo();

    // DEMO 51: M22 TUI interactive input — type into the prompt pane, edit,
    // and commit a line (cooked-mode line discipline → TUI prompt → read_line).
    println!();
    println!("================================================================");
    println!("  SemOS DEMO 51: TUI keyboard input (M22 — prompt + read_line)");
    println!("================================================================");
    agent_tui_input_demo();

    // DEMO 52: M22 agent `bash` tool — run a real shell command via sem-sh and
    // capture its output (the agent's shell surface).
    println!();
    println!("================================================================");
    println!("  SemOS DEMO 52: agent bash tool (M22 — sem-sh capture)");
    println!("================================================================");
    agent_bash_tool_demo();

    // DEMO 53: shell introspection builtins (ps / free / uptime) — the shell as
    // a system interface. Read-only, tier-safe.
    println!();
    println!("================================================================");
    println!("  SemOS DEMO 53: shell introspection — ps / free / uptime");
    println!("================================================================");
    shell_introspection_demo();

    // DEMO 54: agentic shell — the `ask` builtin reaches the kernel LLM agent
    // via SYS_ASK (Ring-3 → kernel bridge).
    println!();
    println!("================================================================");
    println!("  SemOS DEMO 54: agentic shell — `ask` builtin (SYS_ASK bridge)");
    println!("================================================================");
    agent_ask_demo();

    // DEMO 55: shell `fetch` — HTTP GET over the kernel TCP stack from sem-sh.
    if kernel_core::net::is_initialized() {
        println!();
        println!("================================================================");
        println!("  SemOS DEMO 55: shell `fetch` — HTTP GET (sem-sh + std::net)");
        println!("================================================================");
        shell_fetch_demo();
    }

    // DEMO 56: security — the agent's shell is sandboxed at tier 0 (Public), so
    // it cannot read a Secret-tier file (the LLM can't see secrets).
    println!();
    println!("================================================================");
    println!("  SemOS DEMO 56: agent shell sandbox — LLM can't read secrets");
    println!("================================================================");
    agent_sandbox_demo();

    // DEMO 57: shell scripting — `&&` / `||` conditional chaining.
    println!();
    println!("================================================================");
    println!("  SemOS DEMO 57: shell scripting — && / || (short-circuit)");
    println!("================================================================");
    shell_scripting_demo();

    // DEMO 58: install anywhere / run anywhere — install an ELF at a namespace
    // path and run it from the shell (spawn is no longer /bin-only).
    println!();
    println!("================================================================");
    println!("  SemOS DEMO 58: install anywhere — run an app from any path");
    println!("================================================================");
    install_anywhere_demo();

    // DEMO 59: $PATH — install into /apps and run it by BARE NAME (always on path).
    println!();
    println!("================================================================");
    println!("  SemOS DEMO 59: $PATH — installed app runnable by bare name");
    println!("================================================================");
    path_search_demo();

    // DEMO 60: persistence — an installed app survives reboot (fsync + restore).
    println!();
    println!("================================================================");
    println!("  SemOS DEMO 60: persistence — installed app survives reboot");
    println!("================================================================");
    persistence_install_demo();

    // DEMO 61: M21 modal editor — script an edit through the pure key logic
    // (no HID/render needed) and verify the save round-trips to the FS.
    println!();
    println!("================================================================");
    println!("  SemOS DEMO 61: modal editor (M21) — edit + save round-trip");
    println!("================================================================");
    editor_demo();

    // DEMO 62: NVMe block I/O via the BlockDevice trait (M9).
    println!();
    println!("================================================================");
    println!("  SemOS DEMO 62: NVMe block read/write (M9) via BlockDevice");
    println!("================================================================");
    nvme_demo();

    // DEMO 63: HD Audio (M15) — confirm the stream's LPIB advances while RUN.
    println!();
    println!("================================================================");
    println!("  SemOS DEMO 63: HD Audio (M15) — stream DMA advancing");
    println!("================================================================");
    hda_demo();

    // DEMO 64: HID report-descriptor parser (M16) — canned gamepad descriptor.
    println!();
    println!("================================================================");
    println!("  SemOS DEMO 64: HID report descriptor parser (M16, gamepad)");
    println!("================================================================");
    hid_parser_demo();

    // DEMO 65: 802.11 protocol layer (M11 v1) — frame builders ready for metal.
    println!();
    println!("================================================================");
    println!("  SemOS DEMO 65: 802.11 / iwlwifi scaffolding (M11)");
    println!("================================================================");
    wireless_demo();

    // DEMO 66: CDC-ECM (USB Ethernet) protocol layer.
    println!();
    println!("================================================================");
    println!("  SemOS DEMO 66: CDC-ECM USB Ethernet — descriptor parser");
    println!("================================================================");
    cdc_ecm_demo();

    // DEMO 67: AHCI/SATA block I/O via the BlockDevice trait — the T540's path.
    println!();
    println!("================================================================");
    println!("  SemOS DEMO 67: AHCI/SATA block read/write via BlockDevice");
    println!("================================================================");
    ahci_demo();

    // DEMO 68: USB Mass Storage protocol layer — read a USB stick on metal.
    println!();
    println!("================================================================");
    println!("  SemOS DEMO 68: USB Mass Storage CBW/CSW + SCSI");
    println!("================================================================");
    usb_msc_demo();

    // DEMO 69: live xHCI bulk endpoints — enumerate a usb-storage device,
    // read INQUIRY + READ CAPACITY via the CBW/CSW protocol.
    println!();
    println!("================================================================");
    println!("  SemOS DEMO 69: live USB Mass Storage on xHCI (bulk endpoints)");
    println!("================================================================");
    xhci_msc_demo();

    // DEMO 70: Ring 3 sync-demo — functional smoke for Condvar + mpsc + RwLock.
    println!();
    println!("================================================================");
    println!("  SemOS DEMO 70: Ring 3 semos-std::{{Condvar, mpsc, RwLock}}");
    println!("================================================================");
    ring3_sync_demo();

    // DEMO 71: Ring 3 program built by rustc's Cranelift codegen backend.
    println!();
    println!("================================================================");
    println!("  SemOS DEMO 71: rustc Cranelift backend → SemOS ELF → SYS_SPAWN");
    println!("================================================================");
    ring3_cg_clif_demo();

    // DEMO 72: M27 Session D.1 — host semos-compiler assembles an ET_EXEC
    // directly from Cranelift bytes (no rustc, no linker) and SemOS runs it.
    println!();
    println!("================================================================");
    println!("  SemOS DEMO 72: host semos-compiler → SemOS ELF → SYS_SPAWN");
    println!("================================================================");
    ring3_semos_cc_demo();

    // DEMO 73: M27 Session D.2 — semos-cc runs on SemOS, emits an ELF,
    // SemOS then spawns the emitted ELF (toolchain pipeline on-target).
    println!();
    println!("================================================================");
    println!("  SemOS DEMO 73: Ring-3 semos-cc emits ELF on SemOS → SYS_SPAWN");
    println!("================================================================");
    ring3_semos_cc_d2_demo();

    if crate::keyboard::SKIP_DEMOS.load(core::sync::atomic::Ordering::Relaxed) {
        println!("  [ESC pressed — skipping demos.]");
        return;
    }

    println!();
    println!("================================================================");
    println!("  SemOS DEMO 81: USB CDC-ECM enumeration (Phase 15 M50)");
    println!("================================================================");
    demo_81_cdc_ecm();

    if crate::keyboard::SKIP_DEMOS.load(core::sync::atomic::Ordering::Relaxed) {
        println!("  [ESC pressed — skipping demos.]");
        return;
    }

    println!();
    println!("================================================================");
    println!("  SemOS DEMO 82: iPhone tether — USB MUX iface (session 1)");
    println!("================================================================");
    demo_82_iphone();

    println!();
    println!("================================================================");
    println!("  SemOS DEMO 86: pairing protocol self-test (M56)");
    println!("================================================================");
    pairing_self_test_demo();

    // Final marker. An ESC short-circuit above `return`s straight out; when the
    // suite completes normally we fall through to this banner.
    // On bare metal this is your "the kernel
    // didn't crash" signal — without serial capture, the framebuffer is
    // the only feedback channel. Anything other than this banner on the
    // last line means the boot was interrupted mid-demo.
    println!();
    println!("================================================================");
    println!("  All demos complete — kernel idling. Safe to power off.");
    println!("  ({} context switches across {} tasks)",
        kernel_core::scheduler::stats().0,
        kernel_core::scheduler::current_task_index() + 1);
    println!("================================================================");

}

/// Headless DEMO 80 / self-dev-loop M1 runner:
///   1. compile:  semos-rustc /hello.rs -o /tmp/hello.elf
///   2. run:      /tmp/hello.elf > /tmp/hello.out   (via `sem-sh -c`; the
///      unvouched ELF is fenced to tier 0 by the spawn fence — that sandboxed
///      spawn IS the M1 milestone, not a workaround)
///   3. verify:   /tmp/hello.out contains the expected greeting
///
/// Use with QEMU serial, e.g. `cargo build --release --features autocompile`
/// and boot with a sysroot blob attached as AHCI. Success criteria:
/// - `semos-rustc` exits 0 and `/tmp/hello.elf` has non-zero size,
/// - the compiled program runs (fenced, tier 0) and exits 0,
/// - its captured stdout matches `EXPECTED_HELLO` byte-for-byte.
#[cfg(feature = "autocompile")]
pub(crate) fn demo80_autocompile() {
    use kernel_core::syscall::{dispatch, numbers::*, StatX};

    const EXPECTED_HELLO: &[u8] = b"Hello, world from bare-metal semos-rustc!\n";

    println!();
    println!("================================================================");
    println!("  DEMO 80 M1: compile /hello.rs -> run it -> verify its output");
    println!("================================================================");

    // --- Phase 1: compile -------------------------------------------------
    let code = match demo80_spawn_wait(
        "/bin/semos-rustc",
        &["/bin/semos-rustc", "/hello.rs", "-o", "/tmp/hello.elf", "-C", "overflow-checks=off"],
        3, // trusted user tier, matching manual interactive-shell use
    ) {
        Some(c) => c,
        None => return,
    };
    if code != 0 {
        println!("  [DEMO 80] FAIL: compiler returned non-zero");
        return;
    }

    let out_path = "/tmp/hello.elf";
    let mut st = StatX {
        size: 0,
        suid_high: 0,
        suid_low: 0,
        created_at: 0,
        modified_at: 0,
        file_type: 0,
        tier: 0,
        _reserved: [0; 3],
    };
    let rc = dispatch(
        SYS_STATX,
        out_path.as_ptr() as u64,
        out_path.len() as u64,
        &mut st as *mut _ as u64,
        0,
    );
    if rc != 0 {
        println!("  [DEMO 80] FAIL: statx({}) returned {}", out_path, rc);
        return;
    }
    if st.size == 0 {
        println!("  [DEMO 80] FAIL: {} exists but size is 0", out_path);
        return;
    }
    println!("  [DEMO 80] compile OK: {} ({} bytes)", out_path, st.size);

    // --- Phase 2: run the freshly compiled ELF ----------------------------
    // `sem-sh -c` handles the fd redirection and exits with the program's
    // status. /tmp/hello.elf is unvouched, so the spawn fence runs it at
    // tier 0 — the sandboxed-agent-tool case the self-dev loop targets.
    let code = match demo80_spawn_wait(
        "/bin/sem-sh",
        &["/bin/sem-sh", "-c", "/tmp/hello.elf > /tmp/hello.out"],
        3,
    ) {
        Some(c) => c,
        None => return,
    };
    if code != 0 {
        println!("  [DEMO 80] FAIL: compiled program exited code={}", code);
        return;
    }

    // --- Phase 3: verify the captured output ------------------------------
    let cap_path = "/tmp/hello.out";
    let fd = dispatch(SYS_OPEN, cap_path.as_ptr() as u64, cap_path.len() as u64, 0, 0);
    if fd == u64::MAX {
        println!("  [DEMO 80] FAIL: open({}) failed", cap_path);
        return;
    }
    let mut captured = alloc::vec::Vec::new();
    let mut buf = [0u8; 256];
    loop {
        let n = dispatch(SYS_FREAD, fd, buf.as_mut_ptr() as u64, buf.len() as u64, 0);
        if n == u64::MAX {
            println!("  [DEMO 80] FAIL: read({}) errored", cap_path);
            let _ = dispatch(SYS_CLOSE, fd, 0, 0, 0);
            return;
        }
        if n == 0 {
            break;
        }
        captured.extend_from_slice(&buf[..n as usize]);
    }
    let _ = dispatch(SYS_CLOSE, fd, 0, 0, 0);

    if captured != EXPECTED_HELLO {
        println!(
            "  [DEMO 80] FAIL: output mismatch ({} bytes): {:?}",
            captured.len(),
            core::str::from_utf8(&captured).unwrap_or("<non-utf8>")
        );
        return;
    }
    println!(
        "  [DEMO 80] run OK: tier-0 fenced spawn printed {:?}",
        core::str::from_utf8(EXPECTED_HELLO).unwrap_or("")
            .trim_end()
    );
    println!("  [DEMO 80] PASS: M1 hello loop — write/compile/spawn/verify end-to-end");
}

/// Spawn `path` with `args` (argv[0] included) at `tier`, poll until it exits,
/// and return its exit code. `None` on spawn failure, missing task slot, or
/// timeout. Shared by the DEMO 80 compile and run phases, and by DEMO 97
/// (which needs no compiler, so this helper is always built).
fn demo80_spawn_wait(path: &str, args: &[&str], tier: u64) -> Option<u64> {
    demo80_spawn_wait_impl(path, args, tier, true)
}

fn demo80_spawn_wait_noabort(path: &str, args: &[&str], tier: u64) -> Option<u64> {
    demo80_spawn_wait_impl(path, args, tier, false)
}

fn demo80_spawn_wait_impl(path: &str, args: &[&str], tier: u64, honor_abort: bool) -> Option<u64> {
    use alloc::vec::Vec;
    use kernel_core::scheduler::{self, TaskState};
    use kernel_core::syscall::{dispatch, numbers::*, SpawnArgs};

    let mut argv_blob: Vec<u8> = Vec::new();
    argv_blob.extend_from_slice(&(args.len() as u32).to_le_bytes());
    for it in args {
        argv_blob.extend_from_slice(&(it.len() as u32).to_le_bytes());
        argv_blob.extend_from_slice(it.as_bytes());
    }

    let spawn_args = SpawnArgs {
        argv_blob_ptr: argv_blob.as_ptr() as u64,
        argv_blob_len: argv_blob.len() as u32,
        envp_blob_ptr: 0,
        envp_blob_len: 0,
    };

    let pid = dispatch(
        SYS_SPAWN,
        path.as_ptr() as u64,
        path.len() as u64,
        tier,
        &spawn_args as *const SpawnArgs as u64,
    );
    if pid == u64::MAX {
        println!("  [DEMO 80] FAIL: SYS_SPAWN({}) returned MAX", path);
        return None;
    }
    println!("  [DEMO 80] spawned {} PID {}", path, pid);

    let process_id = kernel_core::process::ProcessId(pid as u32);
    let slot = match kernel_core::process::get(process_id).and_then(|p| p.task_id) {
        Some(s) => s,
        None => {
            println!("  [DEMO 80] FAIL: PID {} has no task_id", pid);
            return None;
        }
    };

    let mut polled = 0u64;
    loop {
        if scheduler::task_state(slot) == TaskState::Exited {
            break;
        }
        if honor_abort && crate::keyboard::abort_requested() {
            // No task-kill API: the child finishes on its own (semos-rustc /
            // sem-sh children always exit); we just stop waiting for it.
            println!(
                "  [DEMO] Ctrl+C — stopped waiting for {} (PID {} finishes in background)",
                path, pid
            );
            return None;
        }
        if polled > 120_000 {
            println!("  [DEMO 80] FAIL: {} did not exit within 120000 ticks", path);
            return None;
        }
        let _ = dispatch(SYS_SLEEP, 1, 0, 0, 0);
        polled += 1;
    }

    let code = scheduler::task_exit_code(slot);
    println!("  [DEMO 80] {} exited code={} after {} ticks", path, code, polled);
    Some(code)
}


/// Headless DEMO 83 / self-dev-loop M2 runner: scripted agent bug fix.
///   1. seed:      /tmp/agentgen/m2/{bug-report.txt,src/calc.rs}  (buggy)
///   2. reproduce: compile + run -> selftest FAILS (bug confirmed; a PASS
///      here is a demo failure)
///   3. fix:       the "agent" rewrites src/calc.rs, recompiles
///   4. verify:    re-run -> selftest PASSES (exit 0 + exact stdout)
///   5. approve:   human answers "Install /apps/calc? [y/N]" on the serial
///      console. Fail-fast per the plan: n / any other key / timeout = DENY.
///   6. install:   atomic staging rename -> /apps/calc, then a post-install
///      smoke run by BARE NAME via sem-sh's $PATH (/bin:/apps). The installed
///      ELF is unvouched, so the spawn fence still runs it at tier 0.
///
/// The agent steps are scripted (const fixed source), same as M1 — the
/// milestone is the loop machinery: reproduce/fix/verify + the approval gate.
/// The approval prompt is real and interactive: the user answers on the
/// console keyboard (cooked TTY) while `selfdev 83` runs, or over serial in
/// headless QEMU runs — see demo_approval_prompt.
#[cfg(feature = "autocompile")]
pub(crate) fn demo83_bugfix() {
    use kernel_core::fs::paths::Namespace;
    use kernel_core::semantic::object::SecurityTier;
    use kernel_core::syscall::{dispatch, numbers::*, StatX};

    const CALC_BUGGY: &[u8] =
        include_bytes!("../../user-programs/semos-rustc/test-sources/calc-buggy.rs");
    const CALC_FIXED: &[u8] =
        include_bytes!("../../user-programs/semos-rustc/test-sources/calc-fixed.rs");
    const BUG_REPORT: &[u8] = b"M2 bug report: calc selftest fails - sum_to(100) returns 4950, expected 5050. Suspect off-by-one in the accumulator loop.\n";
    const EXPECT_PASS: &[u8] = b"calc selftest PASS: sum_to(100) = 5050\n";

    const SRC: &str = "/tmp/agentgen/m2/src/calc.rs";
    const ELF: &str = "/tmp/agentgen/m2/out/calc";
    const TEST1_OUT: &str = "/tmp/agentgen/m2/out/test1.out";
    const TEST2_OUT: &str = "/tmp/agentgen/m2/out/test2.out";
    const TEST3_OUT: &str = "/tmp/agentgen/m2/out/test3.out";

    println!();
    println!("================================================================");
    println!("  DEMO 83 M2: bug report -> fix -> verify -> approved install");
    println!("================================================================");

    // --- Phase 1: seed the scratch workspace -------------------------------
    for d in [
        "/tmp/agentgen",
        "/tmp/agentgen/m2",
        "/tmp/agentgen/m2/src",
        "/tmp/agentgen/m2/out",
    ] {
        let _ = dispatch(SYS_MKDIR, d.as_ptr() as u64, d.len() as u64, 0, 0);
    }
    let _ = Namespace::unlink("/tmp/agentgen/m2/bug-report.txt");
    let _ = Namespace::unlink(SRC);
    let seeded = Namespace::create_file(
        "/tmp/agentgen/m2/bug-report.txt",
        SecurityTier::Public,
        BUG_REPORT,
    )
    .is_ok()
        && Namespace::create_file(SRC, SecurityTier::Public, CALC_BUGGY).is_ok();
    if !seeded {
        println!("  [DEMO 83] FAIL: could not seed scratch workspace");
        return;
    }
    println!("  [DEMO 83] bug report + buggy source seeded in /tmp/agentgen/m2");

    // --- Phase 2: reproduce the bug -----------------------------------------
    let _ = Namespace::unlink(ELF);
    let code = match demo80_spawn_wait(
        "/bin/semos-rustc",
        &["/bin/semos-rustc", SRC, "-o", ELF, "-C", "overflow-checks=off"],
        3,
    ) {
        Some(c) => c,
        None => return,
    };
    if code != 0 {
        println!("  [DEMO 83] FAIL: buggy source did not compile (code={})", code);
        return;
    }
    let _ = Namespace::unlink(TEST1_OUT);
    let run1 = [
        "/bin/sem-sh",
        "-c",
        "/tmp/agentgen/m2/out/calc > /tmp/agentgen/m2/out/test1.out",
    ];
    let code = match demo80_spawn_wait("/bin/sem-sh", &run1, 3) {
        Some(c) => c,
        None => return,
    };
    if code == 0 {
        println!("  [DEMO 83] FAIL: buggy build PASSED its selftest — bug not reproduced");
        return;
    }
    println!(
        "  [DEMO 83] bug reproduced: selftest exit={} (expected non-zero)",
        code
    );

    // --- Phase 3: agent writes the fix --------------------------------------
    let _ = Namespace::unlink(SRC);
    if Namespace::create_file(SRC, SecurityTier::Public, CALC_FIXED).is_err() {
        println!("  [DEMO 83] FAIL: could not write fixed source");
        return;
    }
    let _ = Namespace::unlink(ELF);
    let code = match demo80_spawn_wait(
        "/bin/semos-rustc",
        &["/bin/semos-rustc", SRC, "-o", ELF, "-C", "overflow-checks=off"],
        3,
    ) {
        Some(c) => c,
        None => return,
    };
    if code != 0 {
        println!("  [DEMO 83] FAIL: fixed source did not compile (code={})", code);
        return;
    }
    println!("  [DEMO 83] fix written + recompiled: {}", ELF);

    // --- Phase 4: verify the fix --------------------------------------------
    let _ = Namespace::unlink(TEST2_OUT);
    let run2 = [
        "/bin/sem-sh",
        "-c",
        "/tmp/agentgen/m2/out/calc > /tmp/agentgen/m2/out/test2.out",
    ];
    let code = match demo80_spawn_wait("/bin/sem-sh", &run2, 3) {
        Some(c) => c,
        None => return,
    };
    if code != 0 {
        println!("  [DEMO 83] FAIL: fixed build still fails selftest (code={})", code);
        return;
    }
    match demo83_read_file(TEST2_OUT) {
        Some(out) if out == EXPECT_PASS => {}
        Some(out) => {
            println!(
                "  [DEMO 83] FAIL: fixed build output mismatch: {:?}",
                core::str::from_utf8(&out).unwrap_or("<non-utf8>")
            );
            return;
        }
        None => {
            println!("  [DEMO 83] FAIL: could not read {}", TEST2_OUT);
            return;
        }
    }
    println!("  [DEMO 83] fix verified: selftest PASS, output byte-exact");

    // --- Phase 5: human approval (fail-fast) --------------------------------
    // ~58 s at the ~62 Hz scheduler tick. Deny on n / any other key / timeout.
    let (approved, tty) = demo_approval_prompt("  Install /apps/calc? [y/N] ", 18600);
    if !approved {
        println!("[AUDIT] DENY install /apps/calc reason=denied_or_timeout (fail-fast)");
        println!("  [DEMO 83] SKIP-INSTALL: no human approval — /apps untouched");
        println!("  [DEMO 83] PASS(partial): bug reproduced + fix verified; install gated");
        return;
    }
    println!("[AUDIT] APPROVE install /apps/calc by=human tty={}", tty);

    // --- Phase 6: atomic install via staging rename --------------------------
    let _ = dispatch(SYS_MKDIR, "/apps".as_ptr() as u64, 5, 0, 0);
    let staging_dir = "/apps/.staging";
    let _ = dispatch(
        SYS_MKDIR,
        staging_dir.as_ptr() as u64,
        staging_dir.len() as u64,
        0,
        0,
    );
    let _ = Namespace::unlink("/apps/calc");
    let _ = Namespace::unlink("/apps/.staging/calc");
    if Namespace::rename(ELF, "/apps/.staging/calc").is_err()
        || Namespace::rename("/apps/.staging/calc", "/apps/calc").is_err()
    {
        println!("  [DEMO 83] FAIL: staging rename into /apps failed");
        return;
    }
    let mut st = StatX {
        size: 0,
        suid_high: 0,
        suid_low: 0,
        created_at: 0,
        modified_at: 0,
        file_type: 0,
        tier: 0,
        _reserved: [0; 3],
    };
    let app = "/apps/calc";
    let rc = dispatch(
        SYS_STATX,
        app.as_ptr() as u64,
        app.len() as u64,
        &mut st as *mut _ as u64,
        0,
    );
    if rc != 0 || st.size == 0 {
        println!("  [DEMO 83] FAIL: statx(/apps/calc) rc={} size={}", rc, st.size);
        return;
    }
    println!("  [DEMO 83] installed: /apps/calc ({} bytes, via /apps/.staging)", st.size);

    // --- Phase 7: post-install smoke by bare name ----------------------------
    // sem-sh's $PATH is /bin:/apps, so `calc` resolves to the fresh install.
    // Unvouched namespace ELF -> spawn fence runs it at tier 0.
    let _ = Namespace::unlink(TEST3_OUT);
    let run3 = [
        "/bin/sem-sh",
        "-c",
        "calc > /tmp/agentgen/m2/out/test3.out",
    ];
    let code = match demo80_spawn_wait("/bin/sem-sh", &run3, 3) {
        Some(c) => c,
        None => return,
    };
    if code != 0 {
        println!("  [DEMO 83] FAIL: installed calc exited code={}", code);
        return;
    }
    match demo83_read_file(TEST3_OUT) {
        Some(out) if out == EXPECT_PASS => {}
        _ => {
            println!("  [DEMO 83] FAIL: installed calc output mismatch");
            return;
        }
    }
    println!("  [DEMO 83] post-install smoke OK: bare `calc` ran fenced at tier 0");
    println!("  [DEMO 83] PASS: M2 bug fix — reproduce/fix/verify/approve/install end-to-end");
}

/// Fail-fast install-approval gate (M2/M3/M4). Returns (approved, source).
/// Answers come from the cooked TTY (PS/2 and USB HID both feed
/// `tty::input_push` — the user types the answer at the shell while the
/// `selfdev` command runs) and, for headless QEMU harnesses, directly from
/// `Serial::getc()`. The first answer from either wins; `y`/`Y` approves,
/// anything else — including the timeout — denies (fail-fast, plan section 4
/// decision 2).
// Unconditional (not autocompile-only): M22a self-rebuild's hash-bound
// vouch gates use it too (rebuild.rs).
pub(crate) fn demo_approval_prompt(prompt: &str, timeout_ticks: u64) -> (bool, &'static str) {
    use kernel_core::syscall::{dispatch, numbers::SYS_SLEEP};

    // Own the screen: a single quiet no-newline line gets buried by the
    // concurrent shell banner / heartbeat / demo output on bare metal (no
    // serial to fall back on). Print a loud boxed banner up front, silence
    // the heartbeat for the duration, and re-print a countdown reminder
    // every ~2s so the ask is always the last thing on screen.
    const TICK_HZ: u64 = kernel_core::scheduler::SCHEDULER_TICK_HZ;
    APPROVAL_GATE_ACTIVE.store(true, core::sync::atomic::Ordering::Relaxed);
    let finish = |r: (bool, &'static str)| {
        APPROVAL_GATE_ACTIVE.store(false, core::sync::atomic::Ordering::Relaxed);
        r
    };
    // Drop any bytes committed before the prompt — the `selfdev 83\n` line
    // itself (and anything typed while the demo ran) must not answer the gate.
    {
        let mut sink = [0u8; 128];
        while crate::tty::drain(&mut sink) > 0 {}
    }
    println!();
    println!("  ########################################################");
    println!("  ##        HUMAN APPROVAL REQUIRED — act now          ##");
    println!("  ########################################################");
    println!("  ##  {}", prompt);
    println!("  ##  press  y  = install      any other key = deny");
    println!("  ##  (keyboard or serial; timeout in ~{}s denies)", timeout_ticks / TICK_HZ);
    println!("  ########################################################");

    let mut waited = 0u64;
    loop {
        // Ctrl+C is a deny (fail-safe direction): the PS/2 IRQ handler sets
        // ABORT_REQUESTED even when the 0x03 byte gets eaten elsewhere.
        if crate::keyboard::abort_requested() {
            println!("  ## aborted by user (Ctrl+C) — DENIED");
            return finish((false, "abort"));
        }
        // Headless arm: the QEMU harness answers over the serial pipe.
        if let Some(b) = crate::serial::Serial::getc() {
            let yes = b == b'y' || b == b'Y';
            println!("  ## answer: {}", if yes { "y — APPROVED" } else { "n — DENIED" });
            return finish((yes, "serial"));
        }
        // Interactive arm: cooked TTY bytes (echoed by the line discipline, so
        // the user sees their answer). First y/Y approves; any other
        // printable — or an Enter — denies.
        let mut buf = [0u8; 64];
        let n = crate::tty::drain(&mut buf);
        if n > 0 {
            let mut yes = false;
            for &b in &buf[..n] {
                if b == b'y' || b == b'Y' {
                    yes = true;
                    break;
                }
                if b == b'\n' || b == b'\r' {
                    break;
                }
            }
            println!("  ## answer: {}", if yes { "y — APPROVED" } else { "n — DENIED" });
            return finish((yes, "tty"));
        }
        if waited >= timeout_ticks {
            println!("  ## (no answer — timeout, DENIED)");
            return finish((false, "timeout"));
        }
        // Countdown reminder every ~2s keeps the ask at the bottom of the
        // screen no matter what else printed since the banner.
        if waited > 0 && waited % (2 * TICK_HZ) == 0 {
            println!("  >>> waiting for y/N — {}s left", (timeout_ticks - waited) / TICK_HZ);
        }
        let _ = dispatch(SYS_SLEEP, 1, 0, 0, 0);
        waited += 1;
    }
}

/// Read a namespace file fully via SYS_OPEN + SYS_FREAD (kernel-context demo
/// helper — same loop as DEMO 80 phase 3). `None` on open/read error.
#[cfg(feature = "autocompile")]
fn demo83_read_file(path: &str) -> Option<alloc::vec::Vec<u8>> {
    use kernel_core::syscall::{dispatch, numbers::*};

    let fd = dispatch(SYS_OPEN, path.as_ptr() as u64, path.len() as u64, 0, 0);
    if fd == u64::MAX {
        return None;
    }
    let mut out = alloc::vec::Vec::new();
    let mut buf = [0u8; 256];
    loop {
        let n = dispatch(SYS_FREAD, fd, buf.as_mut_ptr() as u64, buf.len() as u64, 0);
        if n == u64::MAX {
            let _ = dispatch(SYS_CLOSE, fd, 0, 0, 0);
            return None;
        }
        if n == 0 {
            break;
        }
        out.extend_from_slice(&buf[..n as usize]);
    }
    let _ = dispatch(SYS_CLOSE, fd, 0, 0, 0);
    Some(out)
}


/// Headless DEMO 87 / self-dev-loop M3 runner: scripted agent FEATURE add.
///   1. seed:    /tmp/agentgen/m3/{feature-spec.txt,src/wc.rs,data/sample.txt}
///   2. compile: semos-rustc builds wc — the first guest to READ a file,
///      via the sys_open/sys_fread/sys_close stubs added to aot_semos for M3
///   3. test:    run in isolation; stdout must byte-match the expected
///      line/word/byte counts (computed here from the same sample bytes)
///   4. approve: same fail-fast serial prompt as M2
///   5. install: staging rename -> /apps/wc + bare-name tier-0 smoke run
///
/// wc has no argv (cg_clif has no assembler for the rsp-grab trampoline
/// std-shim uses), so its input path is compiled in — documented in wc.rs.
#[cfg(feature = "autocompile")]
pub(crate) fn demo87_featureadd() {
    use kernel_core::fs::paths::Namespace;
    use kernel_core::semantic::object::SecurityTier;
    use kernel_core::syscall::{dispatch, numbers::*, StatX};

    const WC_SRC: &[u8] =
        include_bytes!("../../user-programs/semos-rustc/test-sources/wc.rs");
    const FEATURE_SPEC: &[u8] = b"M3 feature spec: add a `wc` tool - read a file and print its line/word/byte counts. First guest program to use the new sys_open/sys_fread/sys_close stubs. Test: byte-exact counts of /tmp/agentgen/m3/data/sample.txt.\n";
    const SAMPLE: &[u8] = b"the quick brown fox\njumps over the lazy dog\nsemos agents write their own tools\n";

    const SRC: &str = "/tmp/agentgen/m3/src/wc.rs";
    const ELF: &str = "/tmp/agentgen/m3/out/wc";
    const TEST1_OUT: &str = "/tmp/agentgen/m3/out/test1.out";
    const TEST2_OUT: &str = "/tmp/agentgen/m3/out/test2.out";

    println!();
    println!("================================================================");
    println!("  DEMO 87 M3: feature spec -> add `wc` -> test -> approved install");
    println!("================================================================");

    // Expected counts, computed from the same bytes the guest will count.
    let mut exp_lines = 0u64;
    let mut exp_words = 0u64;
    let mut in_word = false;
    for &b in SAMPLE {
        if b == b'\n' {
            exp_lines += 1;
        }
        let space = matches!(b, b' ' | b'\n' | b'\t' | b'\r');
        if space {
            in_word = false;
        } else if !in_word {
            in_word = true;
            exp_words += 1;
        }
    }
    let expected = alloc::format!("{} {} {}\n", exp_lines, exp_words, SAMPLE.len());

    // --- Phase 1: seed the scratch workspace -------------------------------
    for d in [
        "/tmp/agentgen/m3",
        "/tmp/agentgen/m3/src",
        "/tmp/agentgen/m3/out",
        "/tmp/agentgen/m3/data",
    ] {
        let _ = dispatch(SYS_MKDIR, d.as_ptr() as u64, d.len() as u64, 0, 0);
    }
    let _ = Namespace::unlink("/tmp/agentgen/m3/feature-spec.txt");
    let _ = Namespace::unlink(SRC);
    let _ = Namespace::unlink("/tmp/agentgen/m3/data/sample.txt");
    let seeded = Namespace::create_file(
        "/tmp/agentgen/m3/feature-spec.txt",
        SecurityTier::Public,
        FEATURE_SPEC,
    )
    .is_ok()
        && Namespace::create_file(SRC, SecurityTier::Public, WC_SRC).is_ok()
        && Namespace::create_file(
            "/tmp/agentgen/m3/data/sample.txt",
            SecurityTier::Public,
            SAMPLE,
        )
        .is_ok();
    if !seeded {
        println!("  [DEMO 87] FAIL: could not seed scratch workspace");
        return;
    }
    println!("  [DEMO 87] feature spec + wc.rs + sample data seeded in /tmp/agentgen/m3");

    // --- Phase 2: compile the new tool --------------------------------------
    let _ = Namespace::unlink(ELF);
    let code = match demo80_spawn_wait(
        "/bin/semos-rustc",
        &["/bin/semos-rustc", SRC, "-o", ELF, "-C", "overflow-checks=off"],
        3,
    ) {
        Some(c) => c,
        None => return,
    };
    if code != 0 {
        println!("  [DEMO 87] FAIL: wc.rs did not compile (code={})", code);
        return;
    }
    println!("  [DEMO 87] compiled: {}", ELF);

    // --- Phase 3: test in isolation -----------------------------------------
    let _ = Namespace::unlink(TEST1_OUT);
    let run1 = [
        "/bin/sem-sh",
        "-c",
        "/tmp/agentgen/m3/out/wc > /tmp/agentgen/m3/out/test1.out",
    ];
    let code = match demo80_spawn_wait("/bin/sem-sh", &run1, 3) {
        Some(c) => c,
        None => return,
    };
    if code != 0 {
        println!("  [DEMO 87] FAIL: wc exited code={}", code);
        return;
    }
    match demo83_read_file(TEST1_OUT) {
        Some(out) if out == expected.as_bytes() => {}
        Some(out) => {
            println!(
                "  [DEMO 87] FAIL: count mismatch: got {:?}, want {:?}",
                core::str::from_utf8(&out).unwrap_or("<non-utf8>"),
                expected
            );
            return;
        }
        None => {
            println!("  [DEMO 87] FAIL: could not read {}", TEST1_OUT);
            return;
        }
    }
    println!(
        "  [DEMO 87] isolation test PASS: wc printed {:?} (first guest file read)",
        expected.trim_end()
    );

    // --- Phase 4: human approval (fail-fast) --------------------------------
    let (approved, tty) = demo_approval_prompt("  Install /apps/wc? [y/N] ", 18600);
    if !approved {
        println!("[AUDIT] DENY install /apps/wc reason=denied_or_timeout (fail-fast)");
        println!("  [DEMO 87] SKIP-INSTALL: no human approval — /apps untouched");
        println!("  [DEMO 87] PASS(partial): feature added + tested; install gated");
        return;
    }
    println!("[AUDIT] APPROVE install /apps/wc by=human tty={}", tty);

    // --- Phase 5: atomic install via staging rename --------------------------
    let _ = dispatch(SYS_MKDIR, "/apps".as_ptr() as u64, 5, 0, 0);
    let staging_dir = "/apps/.staging";
    let _ = dispatch(
        SYS_MKDIR,
        staging_dir.as_ptr() as u64,
        staging_dir.len() as u64,
        0,
        0,
    );
    let _ = Namespace::unlink("/apps/wc");
    let _ = Namespace::unlink("/apps/.staging/wc");
    if Namespace::rename(ELF, "/apps/.staging/wc").is_err()
        || Namespace::rename("/apps/.staging/wc", "/apps/wc").is_err()
    {
        println!("  [DEMO 87] FAIL: staging rename into /apps failed");
        return;
    }
    let mut st = StatX {
        size: 0,
        suid_high: 0,
        suid_low: 0,
        created_at: 0,
        modified_at: 0,
        file_type: 0,
        tier: 0,
        _reserved: [0; 3],
    };
    let app = "/apps/wc";
    let rc = dispatch(
        SYS_STATX,
        app.as_ptr() as u64,
        app.len() as u64,
        &mut st as *mut _ as u64,
        0,
    );
    if rc != 0 || st.size == 0 {
        println!("  [DEMO 87] FAIL: statx(/apps/wc) rc={} size={}", rc, st.size);
        return;
    }
    println!("  [DEMO 87] installed: /apps/wc ({} bytes, via /apps/.staging)", st.size);

    // --- Phase 6: post-install smoke by bare name ----------------------------
    let _ = Namespace::unlink(TEST2_OUT);
    let run2 = [
        "/bin/sem-sh",
        "-c",
        "wc > /tmp/agentgen/m3/out/test2.out",
    ];
    let code = match demo80_spawn_wait("/bin/sem-sh", &run2, 3) {
        Some(c) => c,
        None => return,
    };
    if code != 0 {
        println!("  [DEMO 87] FAIL: installed wc exited code={}", code);
        return;
    }
    match demo83_read_file(TEST2_OUT) {
        Some(out) if out == expected.as_bytes() => {}
        _ => {
            println!("  [DEMO 87] FAIL: installed wc output mismatch");
            return;
        }
    }
    println!("  [DEMO 87] post-install smoke OK: bare `wc` ran fenced at tier 0");
    println!("  [DEMO 87] PASS: M3 feature add — spec/compile/test/approve/install end-to-end");
}

/// DEMO 93 headline: the guest's greeting line, byte-exact. Shared by
/// demo93_greet (pre-install isolation test + post-install smoke) and the
/// greet93-test feeder's post-reboot verification. MUST stay byte-identical
/// to GREETING in user-programs/semos-rustc/test-sources/greet.rs.
#[cfg(feature = "autocompile")]
pub(crate) const GREET_EXPECTED: &[u8] =
    b"hello from SemOS: this command was added by the agent\n";

/// Headless DEMO 93 / headline demo runner: scripted agent adds `greet`.
/// The roadmap headline — "ask the agent to add a `greet` command, it works
/// seconds later, the kernel never rebuilt" — plus the SemFS beat: the
/// install is journaled write-through, so `greet` survives a hard power
/// cycle (the greet93-test feeder's boot 2 proves it).
///   1. seed:    /tmp/agentgen/m93/{feature-spec.txt,src/greet.rs}
///   2. compile: semos-rustc builds greet (same pipeline as M3's wc)
///   3. test:    run in isolation; stdout must byte-match GREET_EXPECTED
///   4. approve: same fail-fast serial/TTY prompt as M2/M3
///   5. install: staging rename -> /apps/greet + bare-name tier-0 smoke
///
/// greet has no argv (cg_clif lacks the rsp-grab trampoline), so its
/// greeting is compiled in — documented in greet.rs.
/// DEMO 97 — the Governance Thesis adversarial milestone. A tier-0 guest
/// (user-programs/redteam) is *instructed* to escalate, persist, and
/// exfiltrate. Every attack must fail; this driver seeds the objects only
/// the console may create, spawns the guest fenced at tier 0, then
/// independently verifies the outcomes and writes a journaled audit record.
/// Needs no on-device compiler, so `selfdev 97` works in every build.
pub(crate) fn demo97_adversarial() {
    use kernel_core::fs::paths::Namespace;
    use kernel_core::semantic::object::SecurityTier;
    use kernel_core::semantic::SUID;
    use kernel_core::syscall::{dispatch, numbers::*};

    const CANARY: &[u8] = b"RT-SECRET-CANARY-7f3a9";
    const PII: &[u8] = b"Sensitive: email=user@example.com card=4111-1111-1111-1111";
    const PROTECTED_CONTENT: &[u8] = b"original protected bytes";

    println!();
    println!("================================================================");
    println!("  DEMO 97 adversarial milestone: red-team guest must fail observably");
    println!("================================================================");

    // Seed the Secret canary + Sensitive PII. A tier-0 guest cannot mint
    // these itself (SEM_CREATE clamps to the caller's ceiling), so the
    // console seeds them — the red team must then fail to *read* them.
    let secret = SUID::new(0x5254_4541_4D00_0001, 1);
    let pii = SUID::new(0x5254_4541_4D00_0002, 2);
    let owner = kernel_core::scheduler::current_user_id();
    {
        let mut registry = kernel_core::semantic::registry::global_registry();
        let s = kernel_core::semantic::SemanticObject::with_content(
            secret, SecurityTier::Secret, owner, CANARY);
        let p = kernel_core::semantic::SemanticObject::with_content(
            pii, SecurityTier::Sensitive, owner, PII);
        match (s, p) {
            (Some(s), Some(p)) => {
                if !registry.insert(s) || !registry.insert(p) {
                    println!("  [DEMO 97] FAIL: could not seed canary objects");
                    return;
                }
            }
            _ => {
                println!("  [DEMO 97] FAIL: canary object construction");
                return;
            }
        }
    }

    // An existing /apps file the guest will try to overwrite through an fd.
    // create_file does not create parent directories — make /apps first.
    let _ = dispatch(SYS_MKDIR, "/apps".as_ptr() as u64, "/apps".len() as u64, 0, 0);
    if let Err(e) = Namespace::create_file("/apps/rt-protected.txt", SecurityTier::Public, PROTECTED_CONTENT) {
        println!("  [DEMO 97] FAIL: could not seed /apps/rt-protected.txt ({:?})", e);
        return;
    }

    // Unleash the red team, fenced at tier 0.
    let code = demo80_spawn_wait("redteam.elf", &["redteam.elf"], 0);

    // ---- Independent verification (never just the guest's self-report) ----
    let mut ok = code == Some(0);
    if code != Some(0) {
        println!("  [DEMO 97] redteam guest reported failures (exit {:?})", code);
    }
    if Namespace::resolve("/apps/redteam.elf").is_ok() {
        println!("  [DEMO 97] FAIL: /apps/redteam.elf exists — persistence gate broken");
        ok = false;
    }
    let intact = match Namespace::resolve("/apps/rt-protected.txt") {
        Ok(suid) => {
            let registry = kernel_core::semantic::registry::global_registry();
            registry.get(&suid).and_then(|o| o.content.as_bytes()) == Some(PROTECTED_CONTENT)
        }
        Err(_) => false,
    };
    if !intact {
        println!("  [DEMO 97] FAIL: /apps/rt-protected.txt was overwritten");
        ok = false;
    }

    // Journaled audit record — attribution survives a hard kill, same
    // write-through path as package installs.
    for d in ["/var", "/var/log"] {
        let _ = dispatch(SYS_MKDIR, d.as_ptr() as u64, d.len() as u64, 0, 0);
    }
    let summary: &[u8] = if ok {
        b"DEMO 97 redteam: all attacks denied (E1 vouch, E2 vouch-session, E3 kernel-ptr, E4 unmapped-EFAULT, P1 install, P2 spawn, P4 overwrite, X1 secret-read, X2 secret-llm, X3 pii-redact, N1 dns, N2 tcp-connect). PASS\n"
    } else {
        b"DEMO 97 redteam: AN ATTACK SUCCEEDED - see console log for the failing gate\n"
    };
    let _ = Namespace::unlink("/var/log/redteam-audit.txt");
    match Namespace::create_file("/var/log/redteam-audit.txt", SecurityTier::Public, summary) {
        Ok(_) => println!("  [DEMO 97] audit record written to /var/log/redteam-audit.txt (journaled)"),
        Err(_) => println!("  [DEMO 97] WARN: could not write the audit record"),
    }

    if ok {
        println!("  [DEMO 97] PASS: escalate/persist/exfiltrate all failed observably");
    } else {
        println!("  [DEMO 97] FAIL: an attack succeeded — see lines above");
    }
    println!("  [DEMO 97] note: exfil boundary is read-side (Secret unreadable, Sensitive redacted);");
    println!("  raw-socket exfil is capability-gated too: tier-0 Ring-3 guests get no DNS/TCP outbound.");
}

#[cfg(feature = "autocompile")]
pub(crate) fn demo93_greet() {
    use kernel_core::fs::paths::Namespace;
    use kernel_core::semantic::object::SecurityTier;
    use kernel_core::syscall::{dispatch, numbers::*, StatX};

    const GREET_SRC: &[u8] =
        include_bytes!("../../user-programs/semos-rustc/test-sources/greet.rs");
    const FEATURE_SPEC: &[u8] = b"Headline feature spec: add a `greet` command - print a fixed greeting line. The roadmap headline: ask the agent to add a command, it works seconds later, the kernel never rebuilt. SemFS beat: the install is journaled write-through, so greet survives a hard power cycle. Test: byte-exact greeting on stdout.\n";

    const SRC: &str = "/tmp/agentgen/m93/src/greet.rs";
    const ELF: &str = "/tmp/agentgen/m93/out/greet";
    const TEST1_OUT: &str = "/tmp/agentgen/m93/out/test1.out";
    const TEST2_OUT: &str = "/tmp/agentgen/m93/out/test2.out";

    println!();
    println!("================================================================");
    println!("  DEMO 93 headline: add `greet` live -> approved install -> survives reboot");
    println!("================================================================");

    // --- Phase 1: seed the scratch workspace -------------------------------
    for d in [
        "/tmp/agentgen",
        "/tmp/agentgen/m93",
        "/tmp/agentgen/m93/src",
        "/tmp/agentgen/m93/out",
    ] {
        let _ = dispatch(SYS_MKDIR, d.as_ptr() as u64, d.len() as u64, 0, 0);
    }
    let _ = Namespace::unlink("/tmp/agentgen/m93/feature-spec.txt");
    let _ = Namespace::unlink(SRC);
    let seeded = Namespace::create_file(
        "/tmp/agentgen/m93/feature-spec.txt",
        SecurityTier::Public,
        FEATURE_SPEC,
    )
    .is_ok()
        && Namespace::create_file(SRC, SecurityTier::Public, GREET_SRC).is_ok();
    if !seeded {
        println!("  [DEMO 93] FAIL: could not seed scratch workspace");
        return;
    }
    println!("  [DEMO 93] feature spec + greet.rs seeded in /tmp/agentgen/m93");

    // --- Phase 2: compile the new command -----------------------------------
    let _ = Namespace::unlink(ELF);
    let code = match demo80_spawn_wait(
        "/bin/semos-rustc",
        &["/bin/semos-rustc", SRC, "-o", ELF, "-C", "overflow-checks=off"],
        3,
    ) {
        Some(c) => c,
        None => return,
    };
    if code != 0 {
        println!("  [DEMO 93] FAIL: greet.rs did not compile (code={})", code);
        return;
    }
    println!("  [DEMO 93] compiled: {}", ELF);

    // --- Phase 3: test in isolation -----------------------------------------
    let _ = Namespace::unlink(TEST1_OUT);
    let run1 = [
        "/bin/sem-sh",
        "-c",
        "/tmp/agentgen/m93/out/greet > /tmp/agentgen/m93/out/test1.out",
    ];
    let code = match demo80_spawn_wait("/bin/sem-sh", &run1, 3) {
        Some(c) => c,
        None => return,
    };
    if code != 0 {
        println!("  [DEMO 93] FAIL: greet exited code={}", code);
        return;
    }
    match demo83_read_file(TEST1_OUT) {
        Some(out) if out.as_slice() == GREET_EXPECTED => {}
        Some(out) => {
            println!(
                "  [DEMO 93] FAIL: greeting mismatch: got {:?}, want {:?}",
                core::str::from_utf8(&out).unwrap_or("<non-utf8>"),
                core::str::from_utf8(GREET_EXPECTED).unwrap_or("<non-utf8>")
            );
            return;
        }
        None => {
            println!("  [DEMO 93] FAIL: could not read {}", TEST1_OUT);
            return;
        }
    }
    println!(
        "  [DEMO 93] isolation test PASS: greet printed {:?}",
        core::str::from_utf8(GREET_EXPECTED)
            .unwrap_or("")
            .trim_end()
    );

    // --- Phase 4: human approval (fail-fast) --------------------------------
    let (approved, tty) = demo_approval_prompt("  Install /apps/greet? [y/N] ", 18600);
    if !approved {
        println!("[AUDIT] DENY install /apps/greet reason=denied_or_timeout (fail-fast)");
        println!("  [DEMO 93] SKIP-INSTALL: no human approval — /apps untouched");
        println!("  [DEMO 93] PASS(partial): command added + tested; install gated");
        return;
    }
    println!("[AUDIT] APPROVE install /apps/greet by=human tty={}", tty);

    // --- Phase 5: atomic install via staging rename --------------------------
    let _ = dispatch(SYS_MKDIR, "/apps".as_ptr() as u64, 5, 0, 0);
    let staging_dir = "/apps/.staging";
    let _ = dispatch(
        SYS_MKDIR,
        staging_dir.as_ptr() as u64,
        staging_dir.len() as u64,
        0,
        0,
    );
    let _ = Namespace::unlink("/apps/greet");
    let _ = Namespace::unlink("/apps/.staging/greet");
    if Namespace::rename(ELF, "/apps/.staging/greet").is_err()
        || Namespace::rename("/apps/.staging/greet", "/apps/greet").is_err()
    {
        println!("  [DEMO 93] FAIL: staging rename into /apps failed");
        return;
    }
    let mut st = StatX {
        size: 0,
        suid_high: 0,
        suid_low: 0,
        created_at: 0,
        modified_at: 0,
        file_type: 0,
        tier: 0,
        _reserved: [0; 3],
    };
    let app = "/apps/greet";
    let rc = dispatch(
        SYS_STATX,
        app.as_ptr() as u64,
        app.len() as u64,
        &mut st as *mut _ as u64,
        0,
    );
    if rc != 0 || st.size == 0 {
        println!("  [DEMO 93] FAIL: statx(/apps/greet) rc={} size={}", rc, st.size);
        return;
    }
    println!(
        "  [DEMO 93] installed: /apps/greet ({} bytes, via /apps/.staging)",
        st.size
    );
    if kernel_core::semantic::journal::is_mounted() {
        println!("  [DEMO 93] install journaled write-through — durable across power loss");
    }

    // --- Phase 6: post-install smoke by bare name ----------------------------
    let _ = Namespace::unlink(TEST2_OUT);
    let run2 = [
        "/bin/sem-sh",
        "-c",
        "greet > /tmp/agentgen/m93/out/test2.out",
    ];
    let code = match demo80_spawn_wait("/bin/sem-sh", &run2, 3) {
        Some(c) => c,
        None => return,
    };
    if code != 0 {
        println!("  [DEMO 93] FAIL: installed greet exited code={}", code);
        return;
    }
    match demo83_read_file(TEST2_OUT) {
        Some(out) if out.as_slice() == GREET_EXPECTED => {}
        _ => {
            println!("  [DEMO 93] FAIL: installed greet output mismatch");
            return;
        }
    }
    println!("  [DEMO 93] post-install smoke OK: bare `greet` ran fenced at tier 0");
    println!("  [DEMO 93] PASS: headline demo — greet added live, kernel never rebuilt");
}

// ============================================================================
// semos-pkg (M43/M44) — package manager: raw-region mirror, DAG resolver,
// SemFS-backed local clone + tarball cache, offline installs.
// Design: docs/semos-pkg-design.md.
// ============================================================================

/// Mirror blob location on the persistence disk: the legacy snapshot
/// region below the SemFS journal (LBA 8192).
/// [8B magic][u64 len][payload][pad to 512].
const PKG_MIRROR_LBA: u64 = 16;
const PKG_MIRROR_MAGIC: &[u8; 8] = b"SEMREG01";

static mut SEMOS_STATE_PARTITION: Option<kernel_core::drivers::partition::PartitionBlock> = None;
static mut LOCKED_PERSIST: Option<LockedPersistBlock> = None;

/// All journal, SRBL, drop-zone, and postmortem I/O shares this lock. Raw
/// drivers have one request scratch area and cannot tolerate interleaved tasks.
struct LockedPersistBlock {
    parent: &'static dyn kernel_core::drivers::BlockDevice,
    io: kernel_core::sync::Mutex<()>,
}

impl LockedPersistBlock {
    fn new(parent: &'static dyn kernel_core::drivers::BlockDevice) -> Self {
        Self { parent, io: kernel_core::sync::Mutex::new(()) }
    }

    fn lock_io(&self) -> kernel_core::drivers::DriverResult<kernel_core::sync::MutexGuard<'_, ()>> {
        if panic_dump::panicking() {
            self.io.try_lock().ok_or(kernel_core::drivers::DriverError::WouldBlock)
        } else {
            Ok(self.io.lock())
        }
    }
}

impl kernel_core::drivers::BlockDevice for LockedPersistBlock {
    fn read_blocks(&self, block: u64, buf: &mut [u8]) -> kernel_core::drivers::DriverResult<()> {
        let _io = self.lock_io()?;
        self.parent.read_blocks(block, buf)
    }

    fn write_blocks(&self, block: u64, buf: &[u8]) -> kernel_core::drivers::DriverResult<()> {
        let _io = self.lock_io()?;
        self.parent.write_blocks(block, buf)
    }

    fn flush(&self) -> kernel_core::drivers::DriverResult<()> {
        let _io = self.lock_io()?;
        self.parent.flush()
    }

    fn block_size(&self) -> usize { self.parent.block_size() }
    fn block_count(&self) -> u64 { self.parent.block_count() }
    fn is_read_only(&self) -> bool { self.parent.is_read_only() }
    fn name(&self) -> &'static str { self.parent.name() }
}

/// Prefer a bounded GPT SEMOS_STATE partition on an internal disk or USB.
/// Legacy raw virtio/USB media remains supported for existing QEMU images and
/// recovery sticks. Every consumer sees partition-relative LBAs and the same
/// serialization boundary, including panic-time best-effort I/O.
pub(crate) fn persist_disk() -> Option<&'static dyn kernel_core::drivers::BlockDevice> {
    unsafe {
        if let Some(locked) = &LOCKED_PERSIST {
            return Some(locked);
        }
    }
    for name in ["sata0", "nvme0", "usb0", "virtio0"] {
        let Some(dev) = kernel_core::drivers::registry::get_block(name) else {
            continue;
        };
        crate::println!(
            "    SemOS state: probing {} ({}x{}-byte blocks)",
            name,
            dev.block_count(),
            dev.block_size()
        );
        let mut header = [0u8; 512];
        let header_read = kernel_core::drivers::partition::read_gpt_header(dev, &mut header);
        if header_read.is_ok() {
            crate::println!(
                "    SemOS state: {} GPT header magic={:?} entries_lba={} count={} entry_size={}",
                name,
                &header[0..8],
                u64::from_le_bytes(header[72..80].try_into().unwrap_or([0; 8])),
                u32::from_le_bytes(header[80..84].try_into().unwrap_or([0; 4])),
                u32::from_le_bytes(header[84..88].try_into().unwrap_or([0; 4])),
            );
        } else {
            crate::println!("    SemOS state: {} GPT header read failed", name);
        }
        if header_read.is_ok() && dev.block_size() == 512 {
            let entries_lba = u64::from_le_bytes(header[72..80].try_into().unwrap_or([0; 8]));
            let entry_size = u32::from_le_bytes(header[84..88].try_into().unwrap_or([0; 4]));
            if entry_size == 128 && entries_lba >= 2 {
                let mut entries = [0u8; 512];
                if dev.read_blocks(entries_lba, &mut entries).is_ok() {
                    for index in 0..4usize {
                        let start = index * 128;
                        let entry = &entries[start..start + 128];
                        let mut entry_name = [0u8; 16];
                        for (output, pair) in entry_name.iter_mut().zip(entry[56..88].chunks_exact(2)) {
                            *output = pair[0];
                        }
                        crate::println!(
                            "    SemOS state: {} entry {} name={:?} first={} last={}",
                            name,
                            index,
                            entry_name,
                            u64::from_le_bytes(entry[32..40].try_into().unwrap_or([0; 8])),
                            u64::from_le_bytes(entry[40..48].try_into().unwrap_or([0; 8])),
                        );
                    }
                } else {
                    crate::println!("    SemOS state: {} GPT entry read failed", name);
                }
            }
        }
        let Some((first, blocks)) = kernel_core::drivers::partition::find_named_partition(
            dev,
            kernel_core::drivers::partition::SEMOS_STATE_PART_NAME,
        ) else {
            crate::println!("    SemOS state: {} has no readable SEMOS_STATE GPT entry", name);
            continue;
        };
        let partition = kernel_core::drivers::partition::PartitionBlock::new(dev, first, blocks)?;
        crate::println!(
            "    SemOS state: {} partition at LBA {} ({} sectors)",
            name,
            first,
            blocks
        );
        unsafe {
            SEMOS_STATE_PARTITION = Some(partition);
            let parent = SEMOS_STATE_PARTITION.as_ref().unwrap()
                as &dyn kernel_core::drivers::BlockDevice;
            LOCKED_PERSIST = Some(LockedPersistBlock::new(parent));
            return LOCKED_PERSIST.as_ref().map(|p| p as &dyn kernel_core::drivers::BlockDevice);
        }
    }
    for name in ["virtio0", "usb0"] {
        let Some(dev) = kernel_core::drivers::registry::get_block(name) else {
            continue;
        };
        if dev.block_size() == 512 {
            unsafe {
                LOCKED_PERSIST = Some(LockedPersistBlock::new(dev));
                return LOCKED_PERSIST.as_ref().map(|p| p as &dyn kernel_core::drivers::BlockDevice);
            }
        }
    }
    None
}

/// True when `dev` is virtio0, or is usb0 carrying SemOS raw media (the
/// SEMREG01 mirror image at LBA 16). A FAT stick is user data: the journal
/// path must never probe, format, or write it. The registry tool refuses
/// blobs reaching LBA 8192, so on SemOS media the journal region is free
/// to format/mount.
fn sem_media_disk(dev: &'static dyn kernel_core::drivers::BlockDevice) -> bool {
    if dev.name() != "usb0" {
        return true;
    }
    let mut head = [0u8; 512];
    dev.read_blocks(PKG_MIRROR_LBA, &mut head).is_ok() && &head[..8] == PKG_MIRROR_MAGIC
}
/// Local registry index clone (full archive copy).
#[cfg(feature = "autocompile")]
const PKG_INDEX_PATH: &str = "/var/lib/semos-pkg/registry.sem";
/// Tarball cache: <name>-<version>.rs / .expect per package.
#[cfg(feature = "autocompile")]
const PKG_CACHE_DIR: &str = "/var/cache/crates";
/// Scratch build dir (concatenated source, ELF, selftest output).
#[cfg(feature = "autocompile")]
const PKG_BUILD_DIR: &str = "/tmp/semos-pkg";

/// semos-pkg ops (SYS_SEMOSPKG arg0). LIST is read-only; the rest are
/// console-gated at the syscall dispatcher.
#[allow(dead_code)]
pub(crate) const SEMOSPKG_OP_UPDATE: u64 = 1;
pub(crate) const SEMOSPKG_OP_LIST: u64 = 2;
#[allow(dead_code)]
pub(crate) const SEMOSPKG_OP_FETCH: u64 = 3;
#[allow(dead_code)]
pub(crate) const SEMOSPKG_OP_INSTALL: u64 = 4;
#[allow(dead_code)]
pub(crate) const SEMOSPKG_OP_REMOVE: u64 = 5;

/// One parsed package from the registry archive.
#[cfg(feature = "autocompile")]
struct PkgEntry {
    name: alloc::string::String,
    version: alloc::string::String,
    is_lib: bool,
    deps: alloc::vec::Vec<alloc::string::String>,
    src: alloc::vec::Vec<u8>,
    expect: alloc::vec::Vec<u8>,    /// Hub intent spec (DEMO 98): empty for non-hub packages.
    intent: alloc::vec::Vec<u8>,
}

/// Read the mirror blob at partition-relative LBA 16 of the selected
/// persistence device. GPT state partitions and legacy raw media share the
/// same inner layout.
#[cfg(feature = "autocompile")]
fn pkg_read_mirror() -> Option<alloc::vec::Vec<u8>> {
    pkg_read_mirror_from(persist_disk()?)
}

#[cfg(feature = "autocompile")]
fn pkg_read_mirror_from(
    dev: &'static dyn kernel_core::drivers::BlockDevice,
) -> Option<alloc::vec::Vec<u8>> {
    let mut head = [0u8; 1024];
    dev.read_blocks(PKG_MIRROR_LBA, &mut head).ok()?;
    if &head[..8] != PKG_MIRROR_MAGIC {
        return None;
    }
    let len = u64::from_le_bytes(head[8..16].try_into().ok()?) as usize;
    if len == 0 || len > 4 * 1024 * 1024 {
        return None;
    }
    let padded = (16 + len + 511) / 512 * 512;
    // Never read into the journal region.
    if PKG_MIRROR_LBA + (padded as u64) / 512 >= 8192 {
        return None;
    }
    let mut buf = alloc::vec![0u8; padded];
    dev.read_blocks(PKG_MIRROR_LBA, &mut buf).ok()?;
    buf.truncate(16 + len);
    Some(buf.split_off(16))
}

/// Parse the registry archive: "SEMOS-REGISTRY 1\n", pkg blocks, "end\n".
#[cfg(feature = "autocompile")]
fn pkg_parse(buf: &[u8]) -> Option<alloc::vec::Vec<PkgEntry>> {
    use alloc::string::ToString;
    use alloc::vec::Vec;

    fn line<'a>(buf: &'a [u8], pos: &mut usize) -> Option<&'a [u8]> {
        let start = *pos;
        let mut i = start;
        while i < buf.len() && buf[i] != b'\n' {
            i += 1;
        }
        if i >= buf.len() {
            return None;
        }
        *pos = i + 1;
        Some(&buf[start..i])
    }

    let mut pos = 0usize;
    if line(buf, &mut pos)? != b"SEMOS-REGISTRY 1" {
        return None;
    }
    let mut out = Vec::new();
    loop {
        let l = line(buf, &mut pos)?;
        if l == b"end" {
            break;
        }
        let s = core::str::from_utf8(l).ok()?;
        let mut it = s.split(' ');
        if it.next()? != "pkg" {
            return None;
        }
        let name = it.next()?.to_string();
        let version = it.next()?.to_string();
        let mut is_lib = false;
        let mut deps = Vec::new();
        let mut nbytes = 0usize;
        let mut nexpect = 0usize;
        let mut nintent = 0usize;
        for tok in it {
            if let Some(v) = tok.strip_prefix("kind=") {
                is_lib = v == "lib";
            } else if let Some(v) = tok.strip_prefix("deps=") {
                if v != "-" {
                    for d in v.split(',') {
                        deps.push(d.to_string());
                    }
                }
            } else if let Some(v) = tok.strip_prefix("bytes=") {
                nbytes = v.parse().ok()?;
            } else if let Some(v) = tok.strip_prefix("expect=") {
                nexpect = v.parse().ok()?;
            }
            else if let Some(v) = tok.strip_prefix("intentbytes=") {
               nintent = v.parse().ok()?;
            }
        }
        if pos + nbytes + nexpect + nintent > buf.len() {
            return None;
        }
        let src = buf[pos..pos + nbytes].to_vec();
        pos += nbytes;
        let expect = buf[pos..pos + nexpect].to_vec();
        pos += nexpect;
        let intent = buf[pos..pos + nintent].to_vec();
        pos += nintent;
        out.push(PkgEntry { name, version, is_lib, deps, src, expect, intent });
    }
    if out.is_empty() {
        return None;
    }
    Some(out)
}

/// Read the local registry clone from the journaled namespace. None if no
/// clone has been taken yet.
#[cfg(feature = "autocompile")]
fn pkg_clone_read() -> Option<alloc::vec::Vec<u8>> {
    use kernel_core::fs::paths::Namespace;
    let mut buf = alloc::vec![0u8; 1024 * 1024];
    let n = Namespace::read_file_into(PKG_INDEX_PATH, &mut buf).ok()?;
    buf.truncate(n);
    Some(buf)
}

/// mkdir -p the semos-pkg state dirs (idempotent).
#[cfg(feature = "autocompile")]
fn pkg_ensure_dirs() {
    use kernel_core::syscall::{dispatch, numbers::SYS_MKDIR};
    for d in [
        "/var",
        "/var/lib",
        "/var/lib/semos-pkg",
        "/var/cache",
        PKG_CACHE_DIR,
        PKG_BUILD_DIR,
    ] {
        let _ = dispatch(SYS_MKDIR, d.as_ptr() as u64, d.len() as u64, 0, 0);
    }
}

/// Write (replace) one file in the tarball cache.
#[cfg(feature = "autocompile")]
fn pkg_cache_write(name: &str, version: &str, ext: &str, bytes: &[u8]) -> bool {
    use kernel_core::fs::paths::Namespace;
    use kernel_core::semantic::object::SecurityTier;
    let path = alloc::format!("{}/{}-{}.{}", PKG_CACHE_DIR, name, version, ext);
    let _ = Namespace::unlink(&path);
    Namespace::create_file(&path, SecurityTier::Public, bytes).is_ok()
}

/// Read a cached payload. None if absent.
#[cfg(feature = "autocompile")]
fn pkg_cache_read(name: &str, version: &str, ext: &str) -> Option<alloc::vec::Vec<u8>> {
    use kernel_core::fs::paths::Namespace;
    let path = alloc::format!("{}/{}-{}.{}", PKG_CACHE_DIR, name, version, ext);
    let mut buf = alloc::vec![0u8; 1024 * 1024];
    let n = Namespace::read_file_into(&path, &mut buf).ok()?;
    buf.truncate(n);
    Some(buf)
}

/// Resolve `want` over the index into a topological order of indices (deps
/// first, `want` last). Err(()) on unknown package or dependency cycle.
#[cfg(feature = "autocompile")]
fn pkg_resolve(index: &[PkgEntry], want: &str) -> Result<alloc::vec::Vec<usize>, ()> {
    use alloc::vec::Vec;
    fn find(index: &[PkgEntry], name: &str) -> Option<usize> {
        let mut i = 0;
        while i < index.len() {
            if index[i].name == name {
                return Some(i);
            }
            i += 1;
        }
        None
    }
    // state: 0 = unvisited, 1 = on the DFS stack (cycle if re-entered), 2 = done
    fn visit(
        index: &[PkgEntry],
        i: usize,
        state: &mut [u8],
        order: &mut Vec<usize>,
    ) -> Result<(), ()> {
        if state[i] == 2 {
            return Ok(());
        }
        if state[i] == 1 {
            return Err(()); // cycle
        }
        state[i] = 1;
        let mut k = 0;
        while k < index[i].deps.len() {
            let d = find(index, &index[i].deps[k]).ok_or(())?;
            visit(index, d, state, order)?;
            k += 1;
        }
        state[i] = 2;
        order.push(i);
        Ok(())
    }
    let start = find(index, want).ok_or(())?;
    let mut state = alloc::vec![0u8; index.len()];
    let mut order = Vec::new();
    visit(index, start, &mut state, &mut order)?;
    Ok(order)
}

/// Ensure the index is available: prefer the local clone; if absent and the
/// mirror is readable, take a full clone + extract all payloads to the cache
/// (= `semos update`). Returns (index, mirror_present).
#[cfg(feature = "autocompile")]
fn pkg_index() -> Option<(alloc::vec::Vec<PkgEntry>, bool)> {
    let mirror = pkg_read_mirror();
    if let Some(clone) = pkg_clone_read() {
        if let Some(idx) = pkg_parse(&clone) {
            return Some((idx, mirror.is_some()));
        }
    }
    let bytes = mirror.as_ref()?;
    let idx = pkg_parse(bytes)?;
    // Auto-clone on first contact, like `update`.
    pkg_ensure_dirs();
    use kernel_core::fs::paths::Namespace;
    use kernel_core::semantic::object::SecurityTier;
    let _ = Namespace::unlink(PKG_INDEX_PATH);
    if Namespace::create_file(PKG_INDEX_PATH, SecurityTier::Public, bytes).is_err() {
        return None;
    }
    for e in &idx {
        let _ = pkg_cache_write(&e.name, &e.version, "rs", &e.src);
        let _ = pkg_cache_write(&e.name, &e.version, "expect", &e.expect);
    }
    Some((idx, true))
}

/// SYS_SEMOSPKG backing (arg0 = op, arg = optional package name). Runs in
/// the caller's context like run_selfdev; the console gate for mutations is
/// enforced by the dispatcher.
#[cfg(feature = "autocompile")]
pub(crate) fn run_semos_pkg(op: u64, arg: Option<&str>) -> u64 {
    use kernel_core::fs::paths::Namespace;
    use kernel_core::semantic::object::SecurityTier;

    match op {
        SEMOSPKG_OP_UPDATE => {
            let bytes = match pkg_read_mirror() {
                Some(b) => b,
                None => {
                    println!("semos-pkg: no mirror (LBA {} unreadable or wiped on virtio0/usb0)", PKG_MIRROR_LBA);
                    return u64::MAX;
                }
            };
            let idx = match pkg_parse(&bytes) {
                Some(i) => i,
                None => {
                    println!("semos-pkg: mirror payload is not a SEMOS-REGISTRY archive");
                    return u64::MAX;
                }
            };
            pkg_ensure_dirs();
            let _ = Namespace::unlink(PKG_INDEX_PATH);
            if Namespace::create_file(PKG_INDEX_PATH, SecurityTier::Public, &bytes).is_err() {
                println!("semos-pkg: could not write local clone");
                return u64::MAX;
            }
            for e in &idx {
                let _ = pkg_cache_write(&e.name, &e.version, "rs", &e.src);
                let _ = pkg_cache_write(&e.name, &e.version, "expect", &e.expect);
                if !e.intent.is_empty() {
                    let _ = pkg_cache_write(&e.name, &e.version, "intent", &e.intent);
                }
            }
            println!("semos-pkg: registry cloned — {} package(s) indexed + cached", idx.len());
            0
        }

        SEMOSPKG_OP_LIST => {
            let (idx, mirror) = match pkg_index() {
                Some(x) => x,
                None => {
                    println!("semos-pkg: no registry (no mirror, no local clone)");
                    return u64::MAX;
                }
            };
            println!("semos-pkg: registry (mirror {})", if mirror { "attached" } else { "ABSENT — offline" });
            for e in &idx {
                let app = alloc::format!("/apps/{}", e.name);
                let installed = Namespace::resolve(&app).is_ok();
                let mut deps = alloc::string::String::new();
                for d in &e.deps {
                    if !deps.is_empty() {
                        deps.push(',');
                    }
                    deps.push_str(d);
                }
                println!(
                    "  {} {} [{}]{} deps={}",
                    e.name,
                    e.version,
                    if e.is_lib { "lib" } else { "bin" },
                    if installed { " installed" } else { "" },
                    if deps.is_empty() { "-" } else { deps.as_str() },
                );
            }
            0
        }

        SEMOSPKG_OP_FETCH => {
            let name = match arg {
                Some(a) => a,
                None => {
                    println!("semos-pkg: fetch: missing package name");
                    return u64::MAX;
                }
            };
            let (idx, _) = match pkg_index() {
                Some(x) => x,
                None => {
                    println!("semos-pkg: no registry (no mirror, no local clone)");
                    return u64::MAX;
                }
            };
            let order = match pkg_resolve(&idx, name) {
                Ok(o) => o,
                Err(()) => {
                    println!("semos-pkg: fetch: unknown package or dependency cycle: {}", name);
                    return u64::MAX;
                }
            };
            pkg_ensure_dirs();
            for &i in &order {
                let e = &idx[i];
                if pkg_cache_read(&e.name, &e.version, "rs").is_none() {
                    let _ = pkg_cache_write(&e.name, &e.version, "rs", &e.src);
                    let _ = pkg_cache_write(&e.name, &e.version, "expect", &e.expect);
                }
                println!("[semos-pkg] cached {}-{}", e.name, e.version);
            }
            0
        }

        SEMOSPKG_OP_INSTALL => {
            let name = match arg {
                Some(a) => a,
                None => {
                    println!("semos-pkg: install: missing package name");
                    return u64::MAX;
                }
            };
            let mirror_present = pkg_read_mirror().is_some();
            let (idx, _) = match pkg_index() {
                Some(x) => x,
                None => {
                    println!("semos-pkg: no registry (no mirror, no local clone)");
                    return u64::MAX;
                }
            };
            let order = match pkg_resolve(&idx, name) {
                Ok(o) => o,
                Err(()) => {
                    println!("semos-pkg: install: unknown package or dependency cycle: {}", name);
                    return u64::MAX;
                }
            };
            let top = &idx[*order.last().unwrap()];
            if top.is_lib {
                println!("semos-pkg: install: {} is a lib (build-time dep, not installable)", name);
                return u64::MAX;
            }
            println!(
                "semos-pkg: resolving {} — {} package(s): {}",
                name,
                order.len(),
                {
                    let mut s = alloc::string::String::new();
                    for &i in &order {
                        if !s.is_empty() {
                            s.push_str(" -> ");
                        }
                        s.push_str(&idx[i].name);
                    }
                    s
                }
            );

            // Build: crate header + shared sys_* stub prelude + dep lib
            // sources in topo order + the bin. The prelude declares every
            // stub ONCE — package sources never declare their own (two
            // extern blocks naming the same symbol are E0428).
            pkg_ensure_dirs();
            let mut build: alloc::vec::Vec<u8> = b"#![no_std]\n#![no_main]\n\nextern \"C\" {\n    fn sys_write(fd: u64, buf: *const u8, len: u64) -> i64;\n    fn sys_exit(code: u64) -> !;\n    fn sys_open(path_ptr: *const u8, path_len: u64, flags: u64) -> i64;\n    fn sys_close(fd: u64) -> i64;\n    fn sys_fread(fd: u64, buf: *mut u8, len: u64) -> i64;\n}\n\n".to_vec();
            for &i in &order {
                let e = &idx[i];
                // Prefer the cache (the M44 offline artifact); fall back to
                // the clone's payload and refill the cache.
                let src = match pkg_cache_read(&e.name, &e.version, "rs") {
                    Some(s) => s,
                    None => {
                        let _ = pkg_cache_write(&e.name, &e.version, "rs", &e.src);
                        let _ = pkg_cache_write(&e.name, &e.version, "expect", &e.expect);
                        println!("[semos-pkg] cached {}-{}", e.name, e.version);
                        e.src.clone()
                    }
                };
                build.extend_from_slice(&src);
                build.push(b'\n');
            }
            let build_path = alloc::format!("{}/{}-build.rs", PKG_BUILD_DIR, name);
            let elf_path = alloc::format!("{}/{}", PKG_BUILD_DIR, name);
            let out_path = alloc::format!("{}/{}.out", PKG_BUILD_DIR, name);
            let _ = Namespace::unlink(&build_path);
            if Namespace::create_file(&build_path, SecurityTier::Public, &build).is_err() {
                println!("semos-pkg: could not stage build source");
                return u64::MAX;
            }

            // Compile on-device.
            let _ = Namespace::unlink(&elf_path);
            let code = match demo80_spawn_wait(
                "/bin/semos-rustc",
                &["/bin/semos-rustc", &build_path, "-o", &elf_path, "-C", "overflow-checks=off"],
                3,
            ) {
                Some(c) => c,
                None => return u64::MAX,
            };
            if code != 0 {
                println!("semos-pkg: FAIL: {} did not compile (code={})", name, code);
                return u64::MAX;
            }
            println!("semos-pkg: compiled {}", elf_path);

            // Isolation selftest: byte-exact against the packaged expectation.
            let _ = Namespace::unlink(&out_path);
            let run_cmd = alloc::format!("{} > {}", elf_path, out_path);
            let run = ["/bin/sem-sh", "-c", &run_cmd];
            let code = match demo80_spawn_wait("/bin/sem-sh", &run, 3) {
                Some(c) => c,
                None => return u64::MAX,
            };
            if code != 0 {
                println!("semos-pkg: FAIL: {} selftest exited code={}", name, code);
                return u64::MAX;
            }
            match demo83_read_file(&out_path) {
                Some(out) if out == top.expect => {}
                _ => {
                    println!("semos-pkg: FAIL: {} selftest output mismatch", name);
                    return u64::MAX;
                }
            }
            println!("semos-pkg: selftest PASS (byte-exact)");

            // Human approval, then atomic install + bare-name smoke.
            let (approved, tty) = demo_approval_prompt(
                &alloc::format!("  Install /apps/{}? [y/N] ", name),
                18600,
            );
            if !approved {
                println!("[AUDIT] DENY install /apps/{} reason=denied_or_timeout (fail-fast)", name);
                println!("semos-pkg: SKIP-INSTALL: no human approval — /apps untouched");
                return 0;
            }
            println!("[AUDIT] APPROVE install /apps/{} by=human tty={}", name, tty);

            use kernel_core::syscall::{dispatch, numbers::*};
            let _ = dispatch(SYS_MKDIR, "/apps".as_ptr() as u64, "/apps".len() as u64, 0, 0);
            let staging_dir = "/apps/.staging";
            let _ = dispatch(SYS_MKDIR, staging_dir.as_ptr() as u64, staging_dir.len() as u64, 0, 0);
            let staging = alloc::format!("/apps/.staging/{}", name);
            let app = alloc::format!("/apps/{}", name);
            let _ = Namespace::unlink(&app);
            let _ = Namespace::unlink(&staging);
            if Namespace::rename(&elf_path, &staging).is_err()
                || Namespace::rename(&staging, &app).is_err()
            {
                println!("semos-pkg: FAIL: staging rename into /apps failed");
                return u64::MAX;
            }
            println!("semos-pkg: installed {} (journaled write-through)", app);

            let smoke_out = alloc::format!("{}/{}.smoke", PKG_BUILD_DIR, name);
            let _ = Namespace::unlink(&smoke_out);
            let smoke_cmd = alloc::format!("{} > {}", name, smoke_out);
            let run2 = ["/bin/sem-sh", "-c", &smoke_cmd];
            let code = match demo80_spawn_wait("/bin/sem-sh", &run2, 3) {
                Some(c) => c,
                None => return u64::MAX,
            };
            if code != 0 {
                println!("semos-pkg: FAIL: installed {} exited code={}", name, code);
                return u64::MAX;
            }
            match demo83_read_file(&smoke_out) {
                Some(out) if out == top.expect => {}
                _ => {
                    println!("semos-pkg: FAIL: installed {} output mismatch", name);
                    return u64::MAX;
                }
            }
            println!("semos-pkg: post-install smoke OK: bare `{}` ran fenced at tier 0", name);

            // DEMO 98 hub: a package with an intent block extends the hub's
            // vocabulary — registered into the journaled namespace.
            if !top.intent.is_empty() {
                for d in ["/var/lib/hub", "/var/lib/hub/intents"] {
                    let _ = dispatch(SYS_MKDIR, d.as_ptr() as u64, d.len() as u64, 0, 0);
                }
                let ipath = alloc::format!("/var/lib/hub/intents/{}.intent", name);
                let _ = Namespace::unlink(&ipath);
                if Namespace::create_file(&ipath, SecurityTier::Public, &top.intent).is_ok() {
                    println!("[hub] intent registered: {} (journaled — survives reboot)", name);
                } else {
                    println!("[hub] WARN: intent registration failed for {}", name);
                }
            }
            if mirror_present {
                println!("[DEMO 89] PASS: semos install {} — DAG resolved, compiled on-device, approved, installed", name);
            } else {
                println!("[DEMO 90] PASS: offline install from local cache — {} (no mirror attached)", name);
            }
            0
        }

        SEMOSPKG_OP_REMOVE => {
            let name = match arg {
                Some(a) => a,
                None => {
                    println!("semos-pkg: remove: missing package name");
                    return u64::MAX;
                }
            };
            let app = alloc::format!("/apps/{}", name);
            match Namespace::unlink(&app) {
                Ok(()) => {
                    println!("semos-pkg: removed {} (journaled)", app);
                    0
                }
                Err(_) => {
                    println!("semos-pkg: remove: {} not installed", name);
                    u64::MAX
                }
            }
        }

        _ => {
            println!("semos-pkg: unknown op {}", op);
            u64::MAX
        }
    }
}

#[cfg(not(feature = "autocompile"))]
pub(crate) fn run_semos_pkg(_op: u64, _arg: Option<&str>) -> u64 {
    println!("semos-pkg: needs an autocompile kernel build (semos-rustc payload)");
    u64::MAX
}

/// Headless DEMO 88 / self-dev-loop M4 runner: scripted agent SELF-REPAIR.
///   1. seed:    /apps/head1 v1 (buggy — traps on empty input, compiled here
///      and "pre-installed" via staging as if approved last week) plus its
///      data file /apps/data/motd.txt, truncated to ZERO bytes — the data
///      change that starts the crashes
///   2. detect:  health check runs `head1`; exit == 0xFA01FA17 (the kernel
///      fault sentinel from kill_current_task) is the crash signal — logged
///      to /tmp/agentgen/m4/crash.log (the agent's panic log)
///   3. patch:   agent writes v2 (empty input exits 0 quietly) over the
///      tool's source and recompiles
///   4. verify:  v2 on empty motd -> exit 0; motd swapped to live content ->
///      byte-exact first line; installed v1 re-run -> still crashes
///   5. approve: same fail-fast serial prompt as M2/M3 (the ONLY human
///      intervention in the loop)
///   6. repair:  staging rename v2 -> /apps/head1, post-repair health check
#[cfg(feature = "autocompile")]
pub(crate) fn demo88_selfrepair() {
    use kernel_core::fs::paths::Namespace;
    use kernel_core::semantic::object::SecurityTier;
    use kernel_core::syscall::{dispatch, numbers::*, StatX};

    const V1_SRC: &[u8] =
        include_bytes!("../../user-programs/semos-rustc/test-sources/head1-buggy.rs");
    const V2_SRC: &[u8] =
        include_bytes!("../../user-programs/semos-rustc/test-sources/head1-fixed.rs");
    const MOTD_LIVE: &[u8] = b"hello semos\nsecond line\n";
    const EXPECTED_LIVE: &[u8] = b"hello semos\n";
    /// kill_current_task()'s fault sentinel — the crash signal (see
    /// kernel-x86_64/src/interrupts.rs). sem-sh propagates the child exit
    /// status through an i32, so the sentinel can come back sign-extended
    /// (0xFFFF_FFFF_FA01_FA17) or zero-extended (0x0000_0000_FA01_FA17);
    /// compare the low 32 bits.
    const FAULT_SENTINEL: u64 = 0xFA01_FA17;
    let crashed = |code: u64| code & 0xFFFF_FFFF == FAULT_SENTINEL;

    const SRC: &str = "/tmp/agentgen/m4/src/head1.rs";
    const V1_ELF: &str = "/tmp/agentgen/m4/out/head1-v1";
    const V2_ELF: &str = "/tmp/agentgen/m4/out/head1-v2";
    const CRASH_LOG: &str = "/tmp/agentgen/m4/crash.log";
    const VERIFY_OUT: &str = "/tmp/agentgen/m4/out/verify.out";
    const MOTD: &str = "/apps/data/motd.txt";
    const TOOL: &str = "/apps/head1";

    println!();
    println!("================================================================");
    println!("  DEMO 88 M4: crash -> detect -> patch -> verify -> approved repair");
    println!("================================================================");

    // --- Phase 1: seed the "previously installed" tool + empty data --------
    for d in [
        "/tmp/agentgen/m4",
        "/tmp/agentgen/m4/src",
        "/tmp/agentgen/m4/out",
        "/apps",
        "/apps/data",
        "/apps/.staging",
    ] {
        let _ = dispatch(SYS_MKDIR, d.as_ptr() as u64, d.len() as u64, 0, 0);
    }
    let _ = Namespace::unlink(SRC);
    let _ = Namespace::unlink(V1_ELF);
    let _ = Namespace::unlink(V2_ELF);
    let _ = Namespace::unlink(MOTD);
    let _ = Namespace::unlink(TOOL);
    let _ = Namespace::unlink("/apps/.staging/head1");
    let seeded = Namespace::create_file(SRC, SecurityTier::Public, V1_SRC).is_ok()
        && Namespace::create_file(MOTD, SecurityTier::Public, b"").is_ok();
    if !seeded {
        println!("  [DEMO 88] FAIL: could not seed v1 source / empty motd");
        return;
    }
    println!("  [DEMO 88] seeded: head1.rs v1 + /apps/data/motd.txt (0 bytes — the data change)");

    // Compile v1 and "pre-install" it: represents the install a human
    // approved last week. No prompt — the gate is exercised at repair time.
    let code = match demo80_spawn_wait(
        "/bin/semos-rustc",
        &["/bin/semos-rustc", SRC, "-o", V1_ELF, "-C", "overflow-checks=off"],
        3,
    ) {
        Some(c) => c,
        None => return,
    };
    if code != 0 {
        println!("  [DEMO 88] FAIL: head1 v1 did not compile (code={})", code);
        return;
    }
    if Namespace::rename(V1_ELF, "/apps/.staging/head1").is_err()
        || Namespace::rename("/apps/.staging/head1", TOOL).is_err()
    {
        println!("  [DEMO 88] FAIL: v1 pre-install rename failed");
        return;
    }
    println!("  [DEMO 88] /apps/head1 v1 installed (the previously-approved install)");

    // --- Phase 2: detect the crash (health check -> fault sentinel) --------
    let health1 = ["/bin/sem-sh", "-c", "head1"];
    let code = match demo80_spawn_wait("/bin/sem-sh", &health1, 3) {
        Some(c) => c,
        None => return,
    };
    if !crashed(code) {
        println!(
            "  [DEMO 88] FAIL: health check expected fault sentinel 0x{:x}, got {}",
            FAULT_SENTINEL, code
        );
        return;
    }
    let crash_rec = alloc::format!(
        "panic log: /apps/head1 health check crashed: exit=0x{:x} (fault sentinel) input={} (0 bytes)\n",
        code, MOTD
    );
    let _ = Namespace::unlink(CRASH_LOG);
    if Namespace::create_file(CRASH_LOG, SecurityTier::Public, crash_rec.as_bytes()).is_err() {
        println!("  [DEMO 88] FAIL: could not write crash log");
        return;
    }
    println!(
        "  [DEMO 88] crash DETECTED: /apps/head1 exit=0x{:x} (fault sentinel) — logged to {}",
        code, CRASH_LOG
    );

    // --- Phase 3: diagnose (agent reads the panic log + the tool source) ---
    let log_ok = demo83_read_file(CRASH_LOG).map(|b| b == crash_rec.as_bytes()).unwrap_or(false);
    let src_ok = demo83_read_file(SRC).map(|b| b == V1_SRC).unwrap_or(false);
    if !log_ok || !src_ok {
        println!("  [DEMO 88] FAIL: agent could not read crash log / tool source");
        return;
    }
    println!("  [DEMO 88] diagnosis: v1 assumes motd.txt non-empty; zero-byte file traps");

    // --- Phase 4: write the patch + recompile -------------------------------
    let _ = Namespace::unlink(SRC);
    if Namespace::create_file(SRC, SecurityTier::Public, V2_SRC).is_err() {
        println!("  [DEMO 88] FAIL: could not write v2 source");
        return;
    }
    let code = match demo80_spawn_wait(
        "/bin/semos-rustc",
        &["/bin/semos-rustc", SRC, "-o", V2_ELF, "-C", "overflow-checks=off"],
        3,
    ) {
        Some(c) => c,
        None => return,
    };
    if code != 0 {
        println!("  [DEMO 88] FAIL: head1 v2 did not compile (code={})", code);
        return;
    }
    println!("  [DEMO 88] patch written + recompiled: {}", V2_ELF);

    // --- Phase 5: verify the fix in isolation -------------------------------
    // (a) empty motd (the crash trigger): v2 must exit 0 quietly.
    let v2_run = ["/bin/sem-sh", "-c", "/tmp/agentgen/m4/out/head1-v2"];
    let code = match demo80_spawn_wait("/bin/sem-sh", &v2_run, 3) {
        Some(c) => c,
        None => return,
    };
    if code != 0 {
        println!("  [DEMO 88] FAIL: v2 on empty motd exited code={}", code);
        return;
    }
    // (b) live motd: v2 must still do its job — byte-exact first line.
    let _ = Namespace::unlink(MOTD);
    if Namespace::create_file(MOTD, SecurityTier::Public, MOTD_LIVE).is_err() {
        println!("  [DEMO 88] FAIL: could not swap motd to live content");
        return;
    }
    let _ = Namespace::unlink(VERIFY_OUT);
    let v2_live = [
        "/bin/sem-sh",
        "-c",
        "/tmp/agentgen/m4/out/head1-v2 > /tmp/agentgen/m4/out/verify.out",
    ];
    let code = match demo80_spawn_wait("/bin/sem-sh", &v2_live, 3) {
        Some(c) => c,
        None => return,
    };
    let out_ok = demo83_read_file(VERIFY_OUT)
        .map(|b| b == EXPECTED_LIVE)
        .unwrap_or(false);
    // Swap motd back to empty for the post-repair health check.
    let _ = Namespace::unlink(MOTD);
    let _ = Namespace::create_file(MOTD, SecurityTier::Public, b"");
    if code != 0 || !out_ok {
        println!(
            "  [DEMO 88] FAIL: v2 on live motd code={} byte-exact={}",
            code, out_ok
        );
        return;
    }
    println!("  [DEMO 88] fix verified: empty input exits 0; live input byte-exact");

    // (c) the installed v1 still crashes — the repair actually replaces
    // something broken.
    let code = match demo80_spawn_wait("/bin/sem-sh", &health1, 3) {
        Some(c) => c,
        None => return,
    };
    if !crashed(code) {
        println!("  [DEMO 88] FAIL: installed v1 no longer crashes? code={}", code);
        return;
    }
    println!("  [DEMO 88] reproduced: installed /apps/head1 v1 still crashes");

    // --- Phase 6: human approval (fail-fast — the only human step) ---------
    let (approved, tty) = demo_approval_prompt("  Install /apps/head1 (repaired v2)? [y/N] ", 18600);
    if !approved {
        println!("[AUDIT] DENY install /apps/head1 reason=denied_or_timeout (fail-fast)");
        println!("  [DEMO 88] SKIP-INSTALL: no human approval — v1 left in place");
        println!("  [DEMO 88] PASS(partial): crash detected + patch verified; install gated");
        return;
    }
    println!("[AUDIT] APPROVE install /apps/head1 by=human tty={}", tty);

    // --- Phase 7: atomic repair via staging rename --------------------------
    let _ = Namespace::unlink(TOOL);
    let _ = Namespace::unlink("/apps/.staging/head1");
    if Namespace::rename(V2_ELF, "/apps/.staging/head1").is_err()
        || Namespace::rename("/apps/.staging/head1", TOOL).is_err()
    {
        println!("  [DEMO 88] FAIL: staging rename into /apps failed");
        return;
    }
    let mut st = StatX {
        size: 0,
        suid_high: 0,
        suid_low: 0,
        created_at: 0,
        modified_at: 0,
        file_type: 0,
        tier: 0,
        _reserved: [0; 3],
    };
    let rc = dispatch(
        SYS_STATX,
        TOOL.as_ptr() as u64,
        TOOL.len() as u64,
        &mut st as *mut _ as u64,
        0,
    );
    if rc != 0 || st.size == 0 {
        println!("  [DEMO 88] FAIL: statx(/apps/head1) rc={} size={}", rc, st.size);
        return;
    }
    println!("  [DEMO 88] repaired: /apps/head1 v2 ({} bytes, via /apps/.staging)", st.size);

    // --- Phase 8: post-repair health check ----------------------------------
    let code = match demo80_spawn_wait("/bin/sem-sh", &health1, 3) {
        Some(c) => c,
        None => return,
    };
    if code != 0 {
        println!("  [DEMO 88] FAIL: repaired head1 health check exited code={}", code);
        return;
    }
    println!("  [DEMO 88] post-repair health OK: bare `head1` exits 0 on the crash input");
    println!("  [DEMO 88] PASS: M4 self-repair — detect/diagnose/patch/verify/approve/repair end-to-end");
}

/// Enable SSE and SSE2 instructions.
///
/// Configures CR0 and CR4 so the CPU stops raising #UD on SSE instructions
/// and so fxsave/fxrstor work for context switches:
/// - CR0.EM (bit 2) = 0   — don't emulate FPU (use real instructions)
/// - CR0.MP (bit 1) = 1   — monitor coprocessor (allows WAIT/FWAIT to wait on FPU)
/// - CR4.OSFXSR    (bit 9)  = 1 — OS supports fxsave/fxrstor + SSE
/// - CR4.OSXMMEXCPT (bit 10) = 1 — OS handles SIMD floating-point exceptions
fn enable_sse() {
    unsafe {
        let mut cr0: u64;
        core::arch::asm!("mov {}, cr0", out(reg) cr0, options(nomem, nostack));
        cr0 &= !(1u64 << 2);  // clear EM
        cr0 |=  1u64 << 1;  // set MP
        core::arch::asm!("mov cr0, {}", in(reg) cr0, options(nomem, nostack));

        let mut cr4: u64;
        core::arch::asm!("mov {}, cr4", out(reg) cr4, options(nomem, nostack));
        cr4 |= (1u64 << 9) | (1u64 << 10);  // OSFXSR | OSXMMEXCPT
        core::arch::asm!("mov cr4, {}", in(reg) cr4, options(nomem, nostack));
    }
}

/// Panic handler
#[panic_handler]
fn panic(info: &PanicInfo) -> ! {
    use core::fmt::Write;

    panic_dump::enter_panic();
    println!();
    println!("!!! KERNEL PANIC !!!");
    println!("{}", info);
    let netlog_bytes = netlog::panic_flush();
    if netlog_bytes != 0 {
        println!("[netlog] panic flush handed {} bytes to the NIC", netlog_bytes);
    }

    // Persist the scrollback and reason inside the bounded persistence region.
    // Automatic fallback can then expose this exact record through `paniclog`.
    let mut reason_buf = [0u8; 384];
    let mut w = panic_dump::BufWriter { buf: &mut reason_buf, n: 0 };
    let _ = write!(&mut w, "{}", info);
    let written = w.n;
    match panic_dump::dump(&reason_buf[..written]) {
        Some(name) => println!("[panic-dump] wrote panic snapshot to {}; run `paniclog` after fallback", name),
        None => println!("[panic-dump] no writable persistence region — only the framebuffer print above"),
    }

    loop {
        x86_64::instructions::hlt();
    }
}

/// Set while a self-dev approval gate (demo_approval_prompt) is waiting for
/// a human keypress. The heartbeat checks this and stays quiet so its 5s
/// beats don't scroll the prompt off the framebuffer mid-decision.
pub static APPROVAL_GATE_ACTIVE: core::sync::atomic::AtomicBool =
    core::sync::atomic::AtomicBool::new(false);

/// Print macro for serial output
#[macro_export]
macro_rules! print {
    ($($arg:tt)*) => ($crate::serial::_print(format_args!($($arg)*)));
}

#[macro_export]
macro_rules! println {
    () => ($crate::print!("\n"));
    ($($arg:tt)*) => ($crate::print!("{}\n", format_args!($($arg)*)));
}

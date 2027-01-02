//! Platform trait implementation for x86_64
//!
//! Bridges kernel-core's Platform trait to x86_64 hardware:
//! - serial_write → COM1 16550 UART
//! - ticks → PIT timer tick counter
//! - halt → HLT instruction
//! - address space / ELF loading → paging + context modules

use kernel_core::Platform;

/// x86_64 platform implementation
pub struct X86Platform;

const HEAP_SIZE: usize = 1536 * 1024 * 1024;
#[repr(C, align(16))]
struct HeapArena([u8; HEAP_SIZE]);
static mut HEAP_ARENA: HeapArena = HeapArena([0u8; HEAP_SIZE]);

/// Return scanout to the GOP buffer (offset 0) if a flip left it on the
/// back buffer — the console lives in buffer 0, so a crashed game must
/// never leave the screen pointing at game pixels.
fn fb_unflip() {
    let scan = crate::framebuffer::scanout_offset();
    if scan != 0 {
        let _ = crate::display::modeset::flip_scanout(0, scan as u32);
    }
    if scan != 0 || crate::framebuffer::draw_offset() != 0 {
        crate::framebuffer::note_flip(0, 0);
    }
}

impl Platform for X86Platform {
    fn serial_write(&self, s: &str) {
        crate::serial::_print(format_args!("{}", s));
    }

    fn ticks(&self) -> u64 {
        crate::interrupts::get_ticks()
    }

    fn halt(&self) {
        x86_64::instructions::hlt();
    }

    fn heap_arena(&self) -> Option<(*mut u8, usize)> {
        Some((&raw mut HEAP_ARENA as *mut u8, HEAP_SIZE))
    }

    fn stdin_read(&self, buf: &mut [u8]) -> usize {
        crate::tty::drain(buf)
    }

    fn schedule(&self) {
        let restore_interrupts = x86_64::instructions::interrupts::are_enabled();
        crate::context::schedule();
        if restore_interrupts {
            x86_64::instructions::interrupts::enable();
        }
    }

    fn user_range_mapped(&self, _cr3: u64, addr: u64, size: u64) -> bool {
        // Walk every page of the range in the ACTIVE address space (the
        // syscall caller's own tables — syscalls don't switch CR3). Any
        // unmapped or kernel-only page means the whole range is refused.
        if size == 0 { return false; }
        let start = addr & !0xFFF;
        let end = match addr.checked_add(size - 1) {
            Some(e) => e & !0xFFF,
            None => return false,
        };
        let mut page = start;
        loop {
            if !crate::paging::user_page_mapped(page) { return false; }
            if page >= end { break; }
            page += 0x1000;
        }
        true
    }

    fn random_bytes(&self, buf: &mut [u8]) -> Result<(), ()> {
        crate::rng::fill_bytes(buf)
    }

    fn wall_clock(&self) -> Option<u64> {
        crate::rtc::unix_time()
    }

    fn setup_user_argv(
        &self,
        space: u64,
        stack_top: u64,
        argv: &[&[u8]],
        envp: &[&[u8]],
    ) -> Option<u64> {
        // NOTE: we no longer early-return for empty argv/envp. Always
        // emit at least a minimal SysV layout (argc=0, argv NULL, envp
        // NULL) so the user runtime can unconditionally read argc at
        // [rsp] without first having to prove a layout exists. The
        // empty layout is 24 bytes (argc + argv-NULL + envp-NULL), well
        // inside the top stack page. M25 #51 (argv parsing) depends on
        // this guarantee.
        // Bound native compiler invocations without allowing unbounded input.
        const MAX_ITEMS: usize = 128;
        const MAX_STR_BYTES: usize = 8192;
        const MAX_LAYOUT_BYTES: usize = 16 * 1024;
        if argv.len() > MAX_ITEMS || envp.len() > MAX_ITEMS { return None; }
        for s in argv.iter().chain(envp.iter()) {
            if s.len() > MAX_STR_BYTES { return None; }
        }

        // Step 1: compute total string-data size (each string +
        // 1-byte null terminator).
        let mut str_bytes: usize = 0;
        for s in argv.iter().chain(envp.iter()) { str_bytes += s.len() + 1; }

        // Step 2: compute pointer-array size.
        //   argc(8) + argv ptrs(8 * (argc+1, +1 for NULL)) +
        //   envp ptrs(8 * (envc+1))
        let ptr_bytes = 8 + 8 * (argv.len() + 1) + 8 * (envp.len() + 1);

        // Total layout, with 16-byte alignment slop.
        let total = str_bytes + ptr_bytes + 16;
        if total > MAX_LAYOUT_BYTES { return None; }

        // Step 3: assemble the layout in a kernel-side scratch buffer,
        // then page-translate the top of the new user stack and copy
        // it across. Doing it in two halves (build + copy) keeps the
        // logic clear and lets us bail before any writes.
        let mut scratch = [0u8; MAX_LAYOUT_BYTES];
        // Pack into scratch starting from the END (the bytes we want
        // at the highest addresses come first in our buffer-from-end
        // perspective).
        //
        // Layout in scratch (low→high address) BEFORE we shift to user
        // space: we mirror what'll be on the user stack.
        //
        //   scratch[0..ptr_bytes]                  pointer area
        //     [argc][argv[0]..argv[N-1]][NULL][envp[0]..envp[M-1]][NULL]
        //   scratch[ptr_bytes..ptr_bytes+str_bytes] string data
        //
        // Then we copy this to (user_top - total), and the user RSP
        // points to scratch[0]'s equivalent on the user stack.

        // Where on the user stack does our layout START (low end)?
        let layout_base_user_virt = (stack_top - total as u64) & !0xF;
        // Where do strings start within scratch (low end)?
        let strings_base_user_virt = layout_base_user_virt + ptr_bytes as u64;

        // Fill pointer area in scratch.
        let mut cursor = 0usize;
        // argc
        scratch[cursor..cursor+8].copy_from_slice(&(argv.len() as u64).to_le_bytes());
        cursor += 8;
        // argv ptrs (each points into the string-data region)
        let mut str_cursor = strings_base_user_virt;
        for s in argv.iter() {
            scratch[cursor..cursor+8].copy_from_slice(&str_cursor.to_le_bytes());
            cursor += 8;
            str_cursor += (s.len() + 1) as u64;
        }
        // argv terminator
        scratch[cursor..cursor+8].copy_from_slice(&0u64.to_le_bytes());
        cursor += 8;
        // envp ptrs
        for s in envp.iter() {
            scratch[cursor..cursor+8].copy_from_slice(&str_cursor.to_le_bytes());
            cursor += 8;
            str_cursor += (s.len() + 1) as u64;
        }
        // envp terminator
        scratch[cursor..cursor+8].copy_from_slice(&0u64.to_le_bytes());
        cursor += 8;

        // String data
        for s in argv.iter().chain(envp.iter()) {
            scratch[cursor..cursor+s.len()].copy_from_slice(s);
            cursor += s.len();
            scratch[cursor] = 0; // null terminator
            cursor += 1;
        }

        // Step 4: copy scratch[0..cursor] to user-space at layout_base_user_virt.
        // The user stack page is mapped into `space` (the new process's cr3);
        // we translate page-by-page via walk_pml4_for and write through the
        // kernel's identity-map window.
        let bytes_to_write = cursor;
        let mut written = 0usize;
        while written < bytes_to_write {
            let user_virt = layout_base_user_virt + written as u64;
            let phys = crate::paging::walk_pml4_for(space, user_virt)?;
            let page_off = (user_virt & 0xFFF) as usize;
            let chunk = (4096 - page_off).min(bytes_to_write - written);
            unsafe {
                let dst = crate::paging::phys_to_virt(phys & !0xFFF) as *mut u8;
                core::ptr::copy_nonoverlapping(
                    scratch.as_ptr().add(written),
                    dst.add(page_off),
                    chunk,
                );
            }
            written += chunk;
        }

        Some(layout_base_user_virt)
    }

    fn reap_slot(&self, slot: usize) {
        // Free the slot's AddressSpace (PML4 + subtables) and zero its
        // saved cr3. Called from alloc_task_slot at the moment of
        // reusing an Exited slot.
        //
        // CRITICAL (M25 #45/#52): a Ring-3 *thread* shares its parent's
        // cr3. If we blindly destroy this slot's cr3 we'd free the page
        // tables out from under the still-running parent (or sibling
        // threads). So only destroy the address space when NO other
        // live slot still uses this cr3 — i.e. this is the last task in
        // the address space. Otherwise just detach this slot's cr3.
        unsafe {
            let contexts = &raw mut crate::context::CONTEXTS;
            if slot >= crate::context::CONTEXTS.len() {
                return;
            }
            let dying_cr3 = (*contexts)[slot].cr3;
            if dying_cr3 == 0 {
                return;
            }
            // Scan for any OTHER slot that is alive and shares this cr3.
            let tasks = &raw const kernel_core::scheduler::TASKS;
            let mut shared = false;
            for i in 0..kernel_core::scheduler::MAX_TASKS {
                if i == slot {
                    continue;
                }
                let st = (*tasks)[i].state;
                let alive = !matches!(
                    st,
                    kernel_core::scheduler::TaskState::Empty
                        | kernel_core::scheduler::TaskState::Exited
                );
                if alive && (*contexts)[i].cr3 == dying_cr3 {
                    shared = true;
                    break;
                }
            }
            (*contexts)[slot].cr3 = 0; // detach regardless
            if !shared {
                crate::serial::_print(format_args!(
                    "[address-space] reap slot={} cr3=0x{:x} public_free={}\n",
                    slot,
                    dying_cr3,
                    crate::memory::free_frames(kernel_core::memory::SecurityTier::Public)
                ));
                crate::context::destroy_address_space(dying_cr3);
                crate::serial::_print(format_args!(
                    "[address-space] destroyed slot={} cr3=0x{:x} public_free={}\n",
                    slot,
                    dying_cr3,
                    crate::memory::free_frames(kernel_core::memory::SecurityTier::Public)
                ));
            }
        }
    }

    fn alloc_frame(&self, tier: u8) -> Option<u64> {
        use kernel_core::memory::SecurityTier;
        let tier = match tier {
            0 => SecurityTier::Public,
            1 => SecurityTier::Internal,
            2 => SecurityTier::Sensitive,
            3 => SecurityTier::Secret,
            _ => return None,
        };
        crate::memory::alloc(tier)
    }

    fn free_frame(&self, addr: u64) -> bool {
        crate::memory::free(addr)
    }

    fn create_address_space(&self, max_tier: u8) -> Option<u64> {
        let space = crate::paging::create_process_address_space(max_tier)?;
        let cr3 = space.cr3;
        crate::context::store_address_space(space);
        Some(cr3)
    }

    fn reclaim_address_spaces(&self) -> usize {
        crate::context::reclaim_dead_address_spaces()
    }

    fn tty_suppress(&self, on: bool) -> u64 {
        crate::tty::SUPPRESS_TTY_INPUT
            .store(on, core::sync::atomic::Ordering::Release);
        0
    }

    fn reset_tty_flags(&self) {
        crate::tty::SUPPRESS_TTY_INPUT.store(false, core::sync::atomic::Ordering::Release);
        if !crate::KERNEL_FULLSCREEN_APP_ACTIVE.load(core::sync::atomic::Ordering::Acquire) {
            crate::FULLSCREEN_APP_ACTIVE.store(false, core::sync::atomic::Ordering::Release);
        }
        fb_unflip();
    }

    fn enable_interrupts(&self) {
        x86_64::instructions::interrupts::enable();
    }

    fn abort_requested(&self) -> bool {
        crate::pump_keyboard();
        crate::keyboard::abort_requested()
            || crate::keyboard::SKIP_DEMOS.load(core::sync::atomic::Ordering::Relaxed)
    }

    fn clear_abort(&self) {
        crate::keyboard::clear_abort();
        crate::keyboard::SKIP_DEMOS.store(false, core::sync::atomic::Ordering::Relaxed);
    }

    fn llm_ask(&self, prompt: &[u8], out: &mut [u8]) -> usize {
        // The agent's network path is wall-clock bounded (TLS idle timeout),
        // which needs the timer to advance — and a multi-second call shouldn't
        // freeze the scheduler. Enable interrupts for the duration; iretq
        // restores the caller's (Ring-3, IF=1) flags on return.
        x86_64::instructions::interrupts::enable();
        let p = core::str::from_utf8(prompt).unwrap_or("");
        crate::agent::ask(p, out)
    }

    fn run_agent_tui(&self, flags: u64, initial_prompt: Option<&str>) -> u64 {
        // The TUI's read_line + the network ask both need the timer advancing
        // (keyboard pump cadence, TLS idle timeout); enable interrupts for the
        // session. iretq restores the Ring-3 caller's flags on return.
        x86_64::instructions::interrupts::enable();
        crate::agent::run_interactive(flags, initial_prompt)
    }

    fn run_editor(&self, path_ptr: u64, path_len: u64) -> u64 {
        // The editor's keyboard pump + sleep cadence need the timer; enable
        // interrupts for the session (iretq restores the Ring-3 caller's flags).
        x86_64::instructions::interrupts::enable();
        let bytes = match unsafe { kernel_core::syscall::read_caller_slice(path_ptr, path_len) } {
            Some(b) => b,
            None => return 2,
        };
        let path = core::str::from_utf8(bytes).unwrap_or("");
        if path.is_empty() {
            return 2;
        }
        crate::editor::run(path)
    }

    fn run_usbinfo(&self) -> u64 {
        // PCI register reads are quick; no need to enable interrupts.
        crate::usb::xhci::print_usbinfo()
    }

    fn run_demos(&self) -> u64 {
        // Runs the whole boot suite in the caller's context (like the agent/edit
        // TUIs). Some demos spawn Ring-3 ELFs and touch the framebuffer; running
        // them post-boot from the shell is the intended `demos` builtin path.
        crate::run_all_demos();
        0
    }

    fn run_selfdev(&self, demo: u64) -> u64 {
        // One self-dev demo in the caller's context (same model as run_demos).
        crate::run_selfdev(demo)
    }

    fn run_semospkg(&self, op: u64, name: Option<&str>) -> u64 {
        // One semos-pkg op in the caller's context (same model as selfdev).
        crate::run_semos_pkg(op, name)
    }

    fn run_rebuild(&self, op: u64, spec: Option<&str>) -> u64 {
        // One self-rebuild slot op in the caller's context.
        crate::rebuild::run_rebuild(op, spec)
    }

    fn run_hub(&self, op: u64) -> u64 {
        // One hub op in the caller's context.
        crate::hub::run_hub(op)
    }

    fn run_pair(&self, qr_ptr: u64, qr_len: u64) -> u64 {
        // The console gate is enforced by the dispatcher; here we just run the
        // handshake (TCP + crypto + SAS confirm) in the caller's context.
        crate::pairing_host::run_pair(qr_ptr, qr_len)
    }

    fn run_netlog(&self, target_ptr: u64, target_len: u64) -> u64 {
        crate::netlog::run(target_ptr, target_len)
    }

    fn read_panic_log(&self, out_ptr: u64, out_len: u64) -> u64 {
        let Some(record) = crate::panic_dump::read_last() else {
            return u64::MAX;
        };
        crate::println!("[paniclog] recovered {} bytes from persistent snapshot", record.len());
        if record.len() as u64 > out_len {
            return u64::MAX - 1;
        }
        if unsafe { kernel_core::syscall::write_to_caller(out_ptr, &record) } {
            record.len() as u64
        } else {
            u64::MAX
        }
    }

    fn run_paired_list(&self) -> u64 {
        crate::pairing_host::run_paired_list()
    }

    fn run_unpair(&self, id_ptr: u64, id_len: u64) -> u64 {
        crate::pairing_host::run_unpair(id_ptr, id_len)
    }

    fn run_wifi_scan(&self) -> u64 {
        // The scan is poll-based (busy-wait drain), so no interrupts needed.
        match crate::wireless::iwlwifi_device::device() {
            Some(dev) => dev.scan_and_list() as u64,
            None => {
                crate::println!("[wifi] no wireless device on this machine");
                0
            }
        }
    }

    fn run_wifi_connect(&self, idx: u64, pass_ptr: u64, pass_len: u64) -> u64 {
        // Read the password from the caller's buffer (range-validated for
        // Ring-3 callers). Bound the length defensively. An empty password
        // (open network) is legal — the slice helper rejects zero-length
        // ranges, so special-case it.
        let len = (pass_len as usize).min(63);
        let pass: &[u8] = if len == 0 {
            &[]
        } else {
            match unsafe { kernel_core::syscall::read_caller_slice(pass_ptr, len as u64) } {
                Some(p) => p,
                None => return u64::MAX,
            }
        };
        match crate::wireless::iwlwifi_device::device() {
            Some(dev) => dev.connect(idx as usize, pass) as u64,
            None => {
                crate::println!("[wifi] no wireless device on this machine");
                0
            }
        }
    }

    fn run_usbenum(&self) -> u64 {
        // The port-reset wait loops use kernel_core::platform::ticks() to
        // measure ~48ms wall time. Without interrupts enabled, the timer
        // ISR never fires, ticks() stays constant, and the loops never
        // exit. The syscall iretq restores the Ring-3 caller's flags on
        // return, so this only enables interrupts for the duration of
        // enumerate_ports.
        x86_64::instructions::interrupts::enable();
        // Fresh start — a Ctrl+C from a previous command shouldn't abort
        // this one before it begins. The user can Ctrl+C again to stop it.
        crate::keyboard::clear_abort();
        let n = crate::usb::xhci::enumerate_ports() as u64;
        if crate::keyboard::abort_requested() {
            crate::println!("usbenum: aborted (Ctrl+C)");
            return n;
        }
        // Companion-EHCI bus too (W540 USB-2 jacks; iPhone hot-plug).
        // Incremental: re-scan only what changed, preserving the live
        // ipheth data path + untouched devices. Falls back to a full
        // scan when the device table is empty or anything is unclear.
        n + crate::usb::ehci::enumerate_incremental() as u64
    }

    fn run_netinfo(&self) -> u64 {
        let s = kernel_core::net::status();
        crate::println!("netinfo:");
        crate::println!(
            "  stack={} device={} link={} registered_devices={}",
            if s.initialized { "UP" } else { "DOWN" },
            s.device_name,
            if s.link_up { "UP" } else { "DOWN" },
            kernel_core::drivers::registry::net_count(),
        );
        crate::println!(
            "  MAC={:02X}:{:02X}:{:02X}:{:02X}:{:02X}:{:02X}",
            s.mac[0], s.mac[1], s.mac[2], s.mac[3], s.mac[4], s.mac[5]
        );
        crate::println!(
            "  IPv4={}.{}.{}.{}/{} gateway={}.{}.{}.{} DNS={}.{}.{}.{}",
            s.ip[0], s.ip[1], s.ip[2], s.ip[3], s.prefix_len,
            s.gateway[0], s.gateway[1], s.gateway[2], s.gateway[3],
            s.dns[0], s.dns[1], s.dns[2], s.dns[3],
        );
        crate::println!(
            "  DHCP started={} lease={} polls={} worked={}",
            if s.dhcp_started { "yes" } else { "no" },
            if s.dhcp_configured { "yes" } else { "no" },
            s.poll_calls,
            s.poll_worked,
        );

        if kernel_core::drivers::registry::get_net("e1000e0").is_some() {
            if crate::e1000e::print_diagnostics() { 0 } else { u64::MAX }
        } else {
            crate::println!("e1000e: not registered (expected on QEMU/non-T540p)");
            0
        }
    }

    fn run_fbinfo(&self) -> u64 {
        match crate::framebuffer::fb_info() {
            Some(info) => {
                crate::println!(
                    "fb: {}x{} stride={} bpp={} bytes={} fmt={} virt=0x{:016X}",
                    info.width,
                    info.height,
                    info.stride,
                    info.bytes_per_pixel,
                    info.byte_len,
                    crate::framebuffer::pixel_format_name(info.format),
                    info.addr,
                );
                if let Some(igpu) = crate::igpu::find() {
                    if igpu.device_id == crate::igpu::HASWELL_GT2_MOBILE_HD4600 {
                        let native_w = 1920usize;
                        let native_h = 1080usize;
                        crate::println!(
                            "panel: CMN N156HGE-EA1 eDP native {}x{} @ 60.007 Hz (oracle)",
                            native_w,
                            native_h,
                        );
                        if info.width == native_w && info.height == native_h {
                            crate::println!("fb: GOP mode matches native panel resolution");
                        } else {
                            crate::println!(
                                "fb: GOP mode differs from native panel ({}x{}); prefer GOP mode selection before native modeset",
                                native_w,
                                native_h,
                            );
                        }
                    }
                }
            }
            None => crate::println!("fb: unavailable"),
        }
        0
    }

    fn run_backlight(&self, op: u64, arg: u64) -> u64 {
        const ERR: u64 = u64::MAX;
        let result: Result<u8, &'static str> = (|| match op {
            0 => crate::backlight::get().map(|s| s.percent).ok_or("backlight not available"),
            1 => crate::backlight::set_percent(arg.min(100) as u8)
                .and_then(|_| crate::backlight::get_percent().ok_or("backlight not available")),
            2 => {
                let cur = crate::backlight::get_percent().ok_or("backlight not available")?;
                let next = cur.saturating_add(10).min(100);
                crate::backlight::set_percent(next)?;
                crate::backlight::get_percent().ok_or("backlight not available")
            }
            3 => {
                let cur = crate::backlight::get_percent().ok_or("backlight not available")?;
                let next = cur.saturating_sub(10);
                crate::backlight::set_percent(next)?;
                crate::backlight::get_percent().ok_or("backlight not available")
            }
            4 => crate::backlight::restore()
                .and_then(|_| crate::backlight::get_percent().ok_or("backlight not available")),
            _ => Err("usage: brightness [PERCENT|up|down|restore]"),
        })();
        match result {
            Ok(percent) => percent as u64,
            Err(e) => { crate::println!("brightness: {}", e); ERR }
        }
    }

    fn fb_meta(&self, out_ptr: u64, out_len: u64) -> u64 {
        const USER_LIMIT: u64 = 0x0000_8000_0000_0000;
        if out_ptr == 0 || out_len < 64 || out_ptr >= USER_LIMIT {
            return u64::MAX;
        }
        if out_ptr.checked_add(64).map_or(true, |end| end > USER_LIMIT) {
            return u64::MAX;
        }
        let info = match crate::framebuffer::fb_info() {
            Some(i) => i,
            None => return u64::MAX,
        };
        let fmt = match crate::framebuffer::pixel_format_name(info.format) {
            "RGB" => 1u64,
            "BGR" => 2u64,
            "U8" => 3u64,
            _ => 0u64,
        };
        let (native_w, native_h) = match crate::igpu::find() {
            Some(igpu) if igpu.device_id == crate::igpu::HASWELL_GT2_MOBILE_HD4600 => (1920u64, 1080u64),
            _ => (0u64, 0u64),
        };
        let words = [
            info.width as u64,
            info.height as u64,
            info.stride as u64,
            info.bytes_per_pixel as u64,
            fmt,
            info.byte_len as u64,
            native_w,
            native_h,
        ];
        unsafe {
            core::ptr::copy_nonoverlapping(
                words.as_ptr() as *const u8,
                out_ptr as *mut u8,
                core::mem::size_of_val(&words),
            );
        }
        0
    }

    fn fb_wait_vblank(&self) -> u64 {
        if crate::display::modeset::wait_vblank() { 0 } else { u64::MAX }
    }

    fn run_modeset(&self, op: u64) -> u64 {
        let op = match op {
            0 => crate::display::modeset::ModeOp::Status,
            1 => crate::display::modeset::ModeOp::Plan,
            2 => crate::display::modeset::ModeOp::Verify60,
            3 => crate::display::modeset::ModeOp::Poke60Timings,
            4 => crate::display::modeset::ModeOp::WaitVblank,
            5 => crate::display::modeset::ModeOp::Snapshot,
            6 => crate::display::modeset::ModeOp::Native60,
            7 => crate::display::modeset::ModeOp::RestoreGop,
            8 => crate::display::modeset::ModeOp::Wells,
            _ => {
                crate::println!("modeset: usage: modeset [status|plan|verify-60|poke-60|wait-vblank|snapshot|wells|native-60|restore-gop]");
                return u64::MAX;
            }
        };
        crate::display::modeset::run(op)
    }

    fn fb_blit(&self, xy_pack: u64, wh_pack: u64, pixels_ptr: u64, pixel_count: u64) -> u64 {
        const USER_LIMIT: u64 = 0x0000_8000_0000_0000;
        let x = (xy_pack & 0xFFFF_FFFF) as usize;
        let y = (xy_pack >> 32) as usize;
        let w = (wh_pack & 0xFFFF_FFFF) as usize;
        let h = (wh_pack >> 32) as usize;
        if w == 0 || h == 0 || pixels_ptr == 0 || pixels_ptr >= USER_LIMIT {
            return u64::MAX;
        }
        let needed = match w.checked_mul(h) {
            Some(n) => n,
            None => return u64::MAX,
        };
        if needed == 0 || needed > pixel_count as usize {
            return u64::MAX;
        }
        // Keep the first version intentionally bounded: a user program can draw
        // UI/demos, but a bogus request won't ask the kernel to scan arbitrary
        // gigabytes of user memory.
        if needed > 1920 * 1080 {
            return u64::MAX;
        }
        let byte_len = match needed.checked_mul(core::mem::size_of::<u32>()) {
            Some(n) => n as u64,
            None => return u64::MAX,
        };
        if pixels_ptr.checked_add(byte_len).map_or(true, |end| end > USER_LIMIT) {
            return u64::MAX;
        }
        let pixels = unsafe { core::slice::from_raw_parts(pixels_ptr as *const u32, needed) };
        crate::framebuffer::fb_blit(pixels, x, y, w, h);
        let _ = crate::framebuffer::fb_present();
        0
    }

    fn kb_poll(&self, out_ptr: u64, out_len: u64) -> u64 {
        const USER_LIMIT: u64 = 0x0000_8000_0000_0000;
        if out_ptr == 0 || out_len < 4 || out_ptr >= USER_LIMIT {
            return u64::MAX;
        }
        let byte_len = out_len & !3; // whole u32 records only
        if out_ptr.checked_add(byte_len).map_or(true, |end| end > USER_LIMIT) {
            return u64::MAX;
        }
        // USB keyboards are poll-driven and the shell's session pump stops
        // while a fullscreen app owns input — so the app itself must pump
        // here, or its USB keys never arrive. When no fullscreen app is
        // active the session pump owns USB and we leave its reports alone.
        if crate::FULLSCREEN_APP_ACTIVE.load(core::sync::atomic::Ordering::Acquire) {
            crate::keyevents::pump_usb_hid();
        }
        crate::keyevents::drain_into(out_ptr as *mut u32, (byte_len / 4) as usize) as u64
    }

    fn fb_claim(&self, on: u64) -> u64 {
        if on != 0 {
            crate::FULLSCREEN_APP_ACTIVE.store(true, core::sync::atomic::Ordering::Release);
            crate::tty::SUPPRESS_TTY_INPUT.store(true, core::sync::atomic::Ordering::Release);
            // Stale input must not leak into the app: neither raw events
            // queued before the claim nor a half-typed shell line.
            crate::keyevents::reset();
            let mut sink = [0u8; 128];
            while crate::tty::drain(&mut sink) > 0 {}
        } else {
            crate::FULLSCREEN_APP_ACTIVE.store(false, core::sync::atomic::Ordering::Release);
            crate::tty::SUPPRESS_TTY_INPUT.store(false, core::sync::atomic::Ordering::Release);
            fb_unflip();
        }
        crate::framebuffer::clear();
        0
    }

    fn fb_flip(&self) -> u64 {
        use core::sync::atomic::Ordering;
        // DIAG (flipdemo silent-fallback hunt, 2026-09): the LOG.TXT capture
        // showed zero kernel prints during a flipdemo run, yet every exit
        // below except two was supposed to print. Entry + silent-exit prints
        // remove all ambiguity; drop them once the path is confirmed.
        // First two calls only — flipdemo flips at display rate and would
        // wrap the 64 KiB log ring in seconds otherwise.
        static FB_FLIP_DIAG: core::sync::atomic::AtomicU64 = core::sync::atomic::AtomicU64::new(0);
        if FB_FLIP_DIAG.fetch_add(1, Ordering::Relaxed) < 2 {
            crate::println!(
                "fb-flip: enter (fullscreen={})",
                crate::FULLSCREEN_APP_ACTIVE.load(Ordering::Acquire)
            );
        }
        if !crate::FULLSCREEN_APP_ACTIVE.load(Ordering::Acquire) {
            crate::println!("fb-flip: refused — no fullscreen app (fb_claim first)");
            return u64::MAX;
        }
        // Addressing gate (settled on metal 2026-09-01): on this machine
        // DSPSURF_A is a GGTT offset, so fb_base must sit at the BAR2
        // aperture base — display offset 0. The back buffer is then created
        // in the GGTT at aperture offset FLIP_OFFSET (lazily, once, by
        // ggtt::arm).
        let info = match crate::framebuffer::fb_info() {
            Some(i) => i,
            None => {
                crate::println!("fb-flip: refused — fb_info() is None");
                return u64::MAX;
            }
        };
        let ig = match crate::igpu::find() {
            Some(i) if i.device_id == crate::igpu::HASWELL_GT2_MOBILE_HD4600 => i,
            _ => {
                crate::println!("fb-flip: refused — no whitelisted HD4600");
                return u64::MAX;
            }
        };
        let (ap_base, ap_size) = match ig.bar2.kind {
            crate::igpu::BarKind::Mmio32 { base, .. } => (base as u64, ig.bar2.size),
            crate::igpu::BarKind::Mmio64 { base, .. } => (base, ig.bar2.size),
            _ => {
                crate::println!("fb-flip: refused — BAR2 not MMIO (kind absent/IO)");
                return u64::MAX;
            }
        };
        // Use the stable GOP base (fb_base), NOT fb_info().addr: after a
        // successful flip, note_flip shifts the *draw surface* (surface.addr)
        // onto the back buffer at base+FLIP_OFFSET, so translating it would
        // trip this gate on the very next present even though the GOP base —
        // and the flap addressing model — never moved. fb_base is the fixed
        // anchor and is untouched by note_flip.
        let fb_va = crate::framebuffer::fb_base();
        let phys = match crate::paging::walk_pml4_for(crate::paging::boot_cr3(), fb_va) {
            Some(p) => p,
            None => {
                crate::println!("fb-flip: fb address 0x{:X} did not translate", fb_va);
                return u64::MAX;
            }
        };
        if phys != ap_base {
            crate::println!(
                "fb-flip: refused — fb phys 0x{:X} != aperture base 0x{:X} (DSPSURF not a GGTT offset here)",
                phys, ap_base
            );
            return u64::MAX;
        }
        // Arm the GGTT back buffer once; it prints its own refusal reason.
        if !crate::display::ggtt::arm(fb_va, ap_base, ap_size, info.byte_len as u64) {
            return u64::MAX;
        }
        // Drain WC store buffers before latching the new surface — the app
        // drew through a WC mapping, and the display engine's reads don't
        // snoop CPU WC buffers (same reason Linux DRM wmb()s before
        // doorbells).
        unsafe { core::arch::x86_64::_mm_sfence() };
        let cur = crate::framebuffer::draw_offset();
        let other = if cur == 0 { crate::framebuffer::FLIP_OFFSET } else { 0 };
        // Scanout switches to the buffer the app just finished drawing
        // (cur); the previously visible buffer becomes the new draw target.
        if !crate::display::modeset::flip_scanout(cur as u32, other as u32) {
            return u64::MAX;
        }
        crate::framebuffer::note_flip(other, cur);
        0
    }

    fn log_flush(&self) -> u64 {
        crate::logfile::run()
    }

    fn map_elf_segment(
        &self,
        space: u64,
        virt_addr: u64,
        data: &[u8],
        memsz: usize,
        executable: bool,
        writable: bool,
    ) -> bool {
        let perm = match (executable, writable) {
            (true, false) => crate::paging::PagePermission::ReadExecute,
            (false, true) => crate::paging::PagePermission::ReadWrite,
            (true, true) => crate::paging::PagePermission::ReadWriteExecute,
            (false, false) => crate::paging::PagePermission::ReadOnly,
        };

        // Map pages covering [virt_addr, virt_addr + memsz), allocating frames
        // and copying data into them.
        let page_size = crate::paging::PAGE_SIZE_4K;
        let start_page = virt_addr & !0xFFF;
        let end = virt_addr + memsz as u64;
        let end_page = (end + page_size - 1) & !0xFFF;

        let mut page = start_page;
        while page < end_page {
            // Two segments can share a virtual page when the linker packs
            // a small .data/.rodata right after a larger one (e.g. vec-demo
            // has rodata ending at 0x403D1A and the next RW segment starting
            // at 0x403D20 — same page 0x403000). If we allocate a fresh
            // zeroed frame for the second segment we'd wipe the first's
            // content. So: reuse the existing frame if the page is already
            // mapped, and copy our bytes INTO it without zeroing.
            let already = crate::paging::walk_pml4_for(space, page);
            let (frame, zero_first) = match already {
                Some(phys) => (phys & !0xFFF, false), // reuse; don't clobber
                None => {
                    let f = match crate::paging::alloc_pt_frame() {
                        Some(f) => f,
                        None => return false,
                    };
                    (f, true)
                }
            };

            let frame_virt = crate::paging::phys_to_virt(frame);
            unsafe {
                if zero_first {
                    // Fresh frame — zero it (covers BSS + partial pages).
                    core::ptr::write_bytes(frame_virt as *mut u8, 0, page_size as usize);
                }
                // Copy file data that falls within this page.
                let page_offset_in_seg = if page >= virt_addr {
                    (page - virt_addr) as usize
                } else {
                    0
                };
                let copy_start_in_page = if virt_addr > page {
                    (virt_addr - page) as usize
                } else {
                    0
                };
                if page_offset_in_seg < data.len() {
                    let remaining = data.len() - page_offset_in_seg;
                    let copy_len = remaining.min((page_size as usize) - copy_start_in_page);
                    let dst = (frame_virt as *mut u8).add(copy_start_in_page);
                    let src = data.as_ptr().add(page_offset_in_seg);
                    core::ptr::copy_nonoverlapping(src, dst, copy_len);
                }
            }

            // Only (re)map if this page wasn't already mapped. Re-mapping
            // an existing page would need an unmap first and could change
            // permissions for the shared page — we keep the first
            // segment's perms (acceptable: shared pages are rare and the
            // looser of R / RW is what the data needs anyway).
            if already.is_none() {
                if !crate::context::map_page_in_space(space, page, frame, perm) {
                    return false;
                }
            }

            page += page_size;
        }
        true
    }

    fn map_user_stack(&self, space: u64, stack_top: u64, stack_size: u64) -> Option<u64> {
        let page_size = crate::paging::PAGE_SIZE_4K;
        let stack_bottom = stack_top - stack_size;
        let pages = (stack_size + page_size - 1) / page_size;

        for i in 0..pages {
            let frame = crate::paging::alloc_pt_frame()?;
            // Zero the stack frame
            unsafe {
                let virt = crate::paging::phys_to_virt(frame);
                core::ptr::write_bytes(virt as *mut u8, 0, page_size as usize);
            }
            let virt = stack_bottom + i * page_size;
            if !crate::context::map_page_in_space(
                space, virt, frame,
                crate::paging::PagePermission::ReadWrite,
            ) {
                return None;
            }
        }

        // Return stack top, 16-byte aligned
        Some(stack_top & !0xF)
    }

    fn spawn_user_task(
        &self,
        name: &'static str,
        user_rip: u64,
        user_rsp: u64,
        cr3: u64,
        max_tier: u8,
    ) -> Option<usize> {
        crate::context::spawn_user_task_with_cr3(name, user_rip, user_rsp, cr3, max_tier)
    }

    fn destroy_address_space(&self, space: u64) {
        crate::context::destroy_address_space(space);
    }

    fn current_cr3(&self) -> u64 {
        // The active CR3 register reflects whichever task last ran.
        // Same-AS thread spawn (task #45) calls this from a syscall
        // handler running in the parent's AS, so this is what we want.
        crate::paging::read_cr3()
    }

    fn map_user_region(&self, cr3: u64, addr: u64, size: u64) -> bool {
        use kernel_core::memory::SecurityTier;
        let page_size = crate::paging::PAGE_SIZE_4K;
        let start = addr & !(page_size - 1);
        let end = (addr + size + page_size - 1) & !(page_size - 1);
        let mut page = start;
        while page < end {
            // Data frames come from the big tiered pool (13.5K frames
            // each), NOT the 512-frame PT pool — a multi-MiB user heap
            // would exhaust the PT pool instantly. Page-table interior
            // nodes still draw from the PT pool inside map_page_in_space,
            // but those are ~1 per 2 MiB.
            let frame = match crate::memory::alloc(SecurityTier::Public) {
                Some(f) => f,
                None => {
                    let free = crate::memory::free_frames(SecurityTier::Public);
                    crate::serial::_print(format_args!(
                        "[map_user_region] Public pool OOM at page 0x{:x} (free={})\n",
                        page, free));
                    return false; // pool OOM
                }
            };
            if page == start && (size >= (16 << 20) || crate::memory::free_frames(SecurityTier::Public) < 4096) {
                crate::serial::_print(format_args!(
                    "[mmap] page=0x{:x} size={} public_free={}\n",
                    page,
                    size,
                    crate::memory::free_frames(SecurityTier::Public)
                ));
            }
            // Zero the frame before exposing it to user space (no info leak).
            unsafe {
                let virt = crate::paging::phys_to_virt(frame);
                core::ptr::write_bytes(virt as *mut u8, 0, page_size as usize);
            }
            if !crate::context::map_page_in_space(
                cr3, page, frame,
                crate::paging::PagePermission::ReadWrite,
            ) {
                return false;
            }
            page += page_size;
        }
        true
    }

    fn spawn_thread(
        &self,
        name: &'static str,
        cr3: u64,
        entry_va: u64,
        arg: u64,
        max_tier: u8,
    ) -> Option<usize> {
        // Kernel-mode (cr3==0 or matches boot_cr3): entry signature is
        // `fn()` and runs in Ring 0. `arg` is unused; the kernel-side
        // DEMO 27 uses module-level globals for cross-thread comm.
        if cr3 == 0 || cr3 == crate::paging::boot_cr3() {
            let _ = arg;
            // SAFETY: caller asserts entry_va is a function pointer of
            // the right type. Same trust the existing Ring 0 helpers use.
            let entry: fn() = unsafe { core::mem::transmute(entry_va as usize) };
            let _ = max_tier; // kernel-mode tasks always max_tier=3
            return crate::context::spawn_task(name, entry);
        }
        // Ring 3 same-AS branch — pick a fresh user-stack region in the
        // parent's CR3, map it, build a Ring 3 context that delivers
        // `arg` in rdi. Closes the SYS_THREAD_SPAWN end-to-end story
        // (Phase 14 Tier 3 #45 finish).
        crate::context::spawn_ring3_thread_in_cr3(name, cr3, entry_va, arg, max_tier)
    }
}

/// Global platform instance (lives for the kernel's lifetime)
pub static PLATFORM: X86Platform = X86Platform;

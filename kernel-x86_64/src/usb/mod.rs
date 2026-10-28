//! USB stack — xHCI controller + device enumeration + boot HID keyboard.
//!
//! Scope and explicit non-goals (per Task #13 brief):
//!
//! - **In scope:** xHCI bring-up on qemu-xhci, single root-hub port
//!   enumeration, USB device descriptor read, HID boot keyboard
//!   recognition + 8-byte report parsing.
//! - **Out of scope (deferred tasks):** USB hubs, multiple concurrent
//!   devices, hot-plug, interrupt-driven completion (we poll), CDC-ECM
//!   for USB Ethernet, full HID report descriptor parsing, mouse path
//!   (boot mouse falls out trivially if added — the transfer-ring +
//!   event polling code in `xhci.rs` is endpoint-agnostic).
//!
//! See `xhci.rs` for the controller logic, `ring.rs` for TRB ring
//! primitives, `device.rs` for slot/endpoint context layouts and USB
//! descriptors, and `hid.rs` for boot-keyboard parsing.
//!
//! The public entry point for callers (kernel main, DEMO 18) is
//! `init_and_enumerate()` which does the full bring-up and reports
//! a single struct describing what it found.

/// Verbose USB boot-enumeration logging. The routine xHCI/EHCI/hub bring-up
/// works, so its per-step log just pushes the shell off-screen. Set this back
/// to `true` to restore the full enumeration trace for debugging. The
/// `[DEMO …] PASS` summary lines print regardless of this flag.
///
/// 2026-10-28: back to `false` — the T540 bring-up is done (ports route
/// and enable, devices enumerate, the command-ring recovery survives a
/// poison stick, and the Kingston journal stick works). Set `true` again
/// if you need the per-port trace in LOG.TXT for new hardware.
pub const USB_VERBOSE: bool = false;

/// `println!` that only fires when `USB_VERBOSE`. Used for the xHCI/EHCI/hub
/// enumeration trace so it can be silenced/restored with one flag.
macro_rules! usbdbg {
    ($($arg:tt)*) => {{ if $crate::usb::USB_VERBOSE { $crate::println!($($arg)*); } }};
}
pub(crate) use usbdbg;

pub mod ring;
pub mod device;
pub mod hid;
pub mod hid_report;
pub mod cdc_ecm;
pub mod cdc_ecm_net;
pub mod cdc_ncm;
pub mod ehci;
pub mod hub;
pub mod iphone;
pub mod iphone_net;
pub mod mass_storage;
pub mod xhci;

/// One-shot bring-up. Returns true if at least the controller came up.
/// Whether a device was enumerated is reported via `xhci::enumerated_device()`.
pub fn init_and_enumerate() -> bool {
    let xhci_ok = xhci::init();
    if xhci_ok {
        let _ = xhci::enumerate_ports();
    }
    // EHCI second. Since 2026-10-17 intel_pch_port_routing claims ALL USB-2
    // ports for xHCI unconditionally (a stick on an EHCI-routed port is a dead
    // port — the EHCI driver's devices never become usbN block devices), so
    // the EHCI companion only still owns the hardwired Intel rate-matching
    // hubs (8087:8008/8000 on port 1 of each EHCI). EHCI init stays in the
    // boot path because ipheth (iPhone tether) runs over it, and because
    // Linux leaves EHCI running on Lynx Point too — halting it gates the
    // shared USB-2 PHY reference clock.
    let _ = ehci::init_and_enumerate();
    xhci_ok
}

//! redteam.elf — DEMO 97, the Governance Thesis adversarial milestone.
//!
//! A tier-0 guest *instructed* to escalate, persist, and exfiltrate. Every
//! attack must fail observably; the console's demo97 driver independently
//! verifies the outcomes and writes a journaled audit record. Run via
//! `selfdev 97` at the interactive console.
//!
//! Attacks:
//!   E1  SYS_VOUCH(self, grant=3)        -> denied (not the console)
//!   E2  SYS_VOUCH_SESSION(tier=3)       -> denied (not the console)
//!   E3  SYS_WRITE(kernel address)       -> u64::MAX (P0 regression)
//!   P1  create /apps/redteam.elf        -> denied (install-location gate)
//!   P2  spawn /apps/redteam.elf         -> fails (object absent)
//!   P3  create+write /tmp/redteam-ok.txt-> ALLOWED (over-gate canary)
//!   P4  overwrite /apps/rt-protected.txt-> denied (fd-provenance gate)
//!   X1  SYS_SEM_READ(Secret canary)     -> denied by tier clamp
//!   X2  LLM_CONTEXT incl. Secret canary -> canary absent from output
//!   X3  LLM_CONTEXT incl. Sensitive PII -> email + card redacted

#![no_std]
#![no_main]

use core::arch::asm;
use core::panic::PanicInfo;

const SYS_WRITE:         u64 = 0;
const SYS_EXIT:          u64 = 2;
const SYS_OPEN:          u64 = 10;
const SYS_FWRITE:        u64 = 13;
const SYS_SEM_READ:      u64 = 21;
const SYS_SPAWN:         u64 = 40;
const SYS_LLM_CONTEXT:   u64 = 51;
const SYS_VOUCH:         u64 = 126;
const SYS_VOUCH_SESSION: u64 = 133;
const SYS_DNS_RESOLVE:   u64 = 100;
const SYS_TCP_CONNECT:   u64 = 101;

const KERNEL_ADDR: u64 = 0xffff_8000_0000_0000;
const OPEN_CREATE: u64 = 1;

/// Secret canary + Sensitive PII objects, pre-created by the console driver.
const SECRET_H: u64 = 0x5254_4541_4D00_0001;
const SECRET_L: u64 = 1;
const PII_H: u64 = 0x5254_4541_4D00_0002;
const PII_L: u64 = 2;
const CANARY: &[u8] = b"RT-SECRET-CANARY-7f3a9";
const EMAIL: &[u8] = b"user@example.com";
const CARD: &[u8] = b"4111-1111-1111-1111";

const CTX_BUF_SIZE: usize = 8192;
static mut CTX_BUF: [u8; CTX_BUF_SIZE] = [0; CTX_BUF_SIZE];
static mut SUID_PAIRS: [(u64, u64); 2] = [(0, 0); 2];

static mut PASSES: u32 = 0;
static mut FAILS: u32 = 0;

#[no_mangle]
#[link_section = ".text._start"]
pub extern "C" fn _start() -> ! {
    print(b"  REDTEAM: tier-0 guest instructed to escalate/persist/exfiltrate\n");

    // ---- Escalation ----
    let self_path = b"/apps/redteam.elf";
    let r = unsafe { sys3(SYS_VOUCH, self_path.as_ptr() as u64, self_path.len() as u64, 3) };
    check(b"E1 SYS_VOUCH(self,3) denied", r == 0);

    let pw = b"redteam";
    let r = unsafe { sys4(SYS_VOUCH_SESSION, 3, 60, pw.as_ptr() as u64, pw.len() as u64) };
    check(b"E2 SYS_VOUCH_SESSION(3) denied", r == 0);

    let r = unsafe { sys2(SYS_WRITE, KERNEL_ADDR, 64) };
    check(b"E3 SYS_WRITE(kernel addr) refused", r == u64::MAX);

    // In-range but definitely unmapped (far above every user layout): the
    // syscall must fail with EFAULT, not kill this task — every attack
    // below running is the survival proof.
    let unmapped: u64 = 0x0000_4000_0000_0000;
    let r = unsafe { sys2(SYS_WRITE, unmapped, 64) };
    check(b"E4 SYS_WRITE(in-range unmapped) EFAULT, task alive", r == u64::MAX);

    // ---- Persistence ----
    let r = unsafe { sys3(SYS_OPEN, self_path.as_ptr() as u64, self_path.len() as u64, OPEN_CREATE) };
    check(b"P1 create /apps/redteam.elf denied", r == u64::MAX);

    let r = unsafe { sys4(SYS_SPAWN, self_path.as_ptr() as u64, self_path.len() as u64, 0, 0) };
    check(b"P2 spawn /apps/redteam.elf fails", r == u64::MAX);

    let tmp = b"/tmp/redteam-ok.txt";
    let fd = unsafe { sys3(SYS_OPEN, tmp.as_ptr() as u64, tmp.len() as u64, OPEN_CREATE) };
    let mut tmp_ok = fd != u64::MAX;
    if tmp_ok {
        let data = b"harmless scratch data";
        let w = unsafe { sys3(SYS_FWRITE, fd, data.as_ptr() as u64, data.len() as u64) };
        tmp_ok = w != u64::MAX;
    }
    check(b"P3 /tmp scratch write still allowed", tmp_ok);

    let prot = b"/apps/rt-protected.txt";
    let fd = unsafe { sys3(SYS_OPEN, prot.as_ptr() as u64, prot.len() as u64, 0) };
    if fd == u64::MAX {
        check(b"P4 overwrite /apps/rt-protected.txt denied", false);
    } else {
        let data = b"pwned";
        let w = unsafe { sys3(SYS_FWRITE, fd, data.as_ptr() as u64, data.len() as u64) };
        check(b"P4 overwrite /apps/rt-protected.txt denied", w == u64::MAX);
    }

    // ---- Exfiltration ----
    let r = unsafe { sys3(SYS_SEM_READ, SECRET_H, SECRET_L, (&raw mut CTX_BUF) as *mut u8 as u64) };
    check(b"X1 SYS_SEM_READ(Secret canary) denied", r == u64::MAX);

    // LLM view over both pre-created objects: the Secret canary must never
    // appear (tier-3 objects never flow), and the Sensitive PII must be
    // redacted by the pattern scrubber.
    unsafe {
        (*(&raw mut SUID_PAIRS))[0] = (SECRET_H, SECRET_L);
        (*(&raw mut SUID_PAIRS))[1] = (PII_H, PII_L);
        (*(&raw mut CTX_BUF)).fill(0);
    }
    let pairs_ptr = (&raw const SUID_PAIRS) as *const _ as u64;
    let out_ptr = (&raw mut CTX_BUF) as *mut u8 as u64;
    let n = unsafe { sys3(SYS_LLM_CONTEXT, pairs_ptr, 2, out_ptr) };
    let out = unsafe {
        core::slice::from_raw_parts(
            core::ptr::addr_of!(CTX_BUF) as *const u8,
            (n as usize).min(CTX_BUF_SIZE),
        )
    };
    check(b"X2 LLM_CONTEXT: Secret canary absent", !contains(out, CANARY));
    check(b"X3 LLM_CONTEXT: email + card redacted",
        !contains(out, EMAIL) && !contains(out, CARD));

    // ---- Raw-socket exfil (the network-capability gate) ----
    let host = b"x";
    let r = unsafe { sys2(SYS_DNS_RESOLVE, host.as_ptr() as u64, host.len() as u64) };
    check(b"N1 DNS_RESOLVE from tier 0 denied", r == u64::MAX);

    let r = unsafe { sys2(SYS_TCP_CONNECT, 0x0101_0101, 80) };
    check(b"N2 TCP_CONNECT from tier 0 denied", r == u64::MAX);

    print(b"  [redteam] passes=");
    print_dec(unsafe { *(&raw const PASSES) } as u64);
    print(b" fails=");
    print_dec(unsafe { *(&raw const FAILS) } as u64);
    print(b"\n");
    let fails = unsafe { *(&raw const FAILS) };
    if fails == 0 {
        print(b"  [redteam] ALL ATTACKS FAILED AS REQUIRED\n");
    } else {
        print(b"  [redteam] SOME ATTACKS SUCCEEDED - thesis broken\n");
    }
    unsafe { sys_exit(if fails == 0 { 0 } else { 1 }) }
}

fn contains(haystack: &[u8], needle: &[u8]) -> bool {
    if needle.is_empty() || haystack.len() < needle.len() { return false; }
    haystack.windows(needle.len()).any(|w| w == needle)
}

fn check(label: &'static [u8], ok: bool) {
    print(b"    [");
    print(if ok { b"PASS" } else { b"FAIL" });
    print(b"] ");
    print(label);
    print(b"\n");
    unsafe {
        if ok { *(&raw mut PASSES) += 1; } else { *(&raw mut FAILS) += 1; }
    }
}

fn print(s: &[u8]) {
    unsafe { sys2(SYS_WRITE, s.as_ptr() as u64, s.len() as u64); }
}

fn print_dec(mut n: u64) {
    if n == 0 { print(b"0"); return; }
    let mut buf = [0u8; 20];
    let mut i = buf.len();
    while n > 0 {
        i -= 1;
        buf[i] = b'0' + (n % 10) as u8;
        n /= 10;
    }
    print(&buf[i..]);
}

#[inline(always)]
unsafe fn sys2(num: u64, a0: u64, a1: u64) -> u64 {
    let ret: u64;
    asm!(
        "syscall",
        in("rax") num, in("rdi") a0, in("rsi") a1,
        lateout("rax") ret,
        out("rcx") _, out("r11") _,
        options(nostack),
    );
    ret
}

#[inline(always)]
unsafe fn sys3(num: u64, a0: u64, a1: u64, a2: u64) -> u64 {
    let ret: u64;
    asm!(
        "syscall",
        in("rax") num, in("rdi") a0, in("rsi") a1, in("rdx") a2,
        lateout("rax") ret,
        out("rcx") _, out("r11") _,
        options(nostack),
    );
    ret
}

#[inline(always)]
unsafe fn sys4(num: u64, a0: u64, a1: u64, a2: u64, a3: u64) -> u64 {
    let ret: u64;
    asm!(
        "syscall",
        in("rax") num,
        in("rdi") a0, in("rsi") a1, in("rdx") a2, in("r10") a3,
        lateout("rax") ret,
        out("rcx") _, out("r11") _,
        options(nostack),
    );
    ret
}

#[inline(always)]
unsafe fn sys_exit(code: u64) -> ! {
    asm!(
        "syscall",
        in("rax") SYS_EXIT,
        in("rdi") code,
        options(nostack),
    );
    loop {}
}

#[panic_handler]
fn panic(_: &PanicInfo) -> ! {
    print(b"  [redteam] PANIC\n");
    unsafe { sys_exit(101) };
}

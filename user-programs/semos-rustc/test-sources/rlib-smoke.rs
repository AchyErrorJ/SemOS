#![no_std]
#![no_main]

extern crate semos_srbl;

use semos_srbl::Sha256;

extern "C" {
    fn sys_write(fd: u64, buf: *const u8, len: u64) -> i64;
    fn sys_exit(code: u64) -> !;
}

#[panic_handler]
fn panic(_info: &core::panic::PanicInfo) -> ! {
    loop {}
}

#[unsafe(no_mangle)]
pub extern "C" fn _start() -> ! {
    let mut hasher = Sha256::new();
    hasher.update(b"abc");
    let digest = hasher.finalize();
    let passed = digest[..8] == [0xba, 0x78, 0x16, 0xbf, 0x8f, 0x01, 0xcf, 0xea];
    let message = if passed {
        b"rlib smoke: PASS\n".as_slice()
    } else {
        b"rlib smoke: FAIL\n".as_slice()
    };
    unsafe {
        sys_write(1, message.as_ptr(), message.len() as u64);
        sys_exit(if passed { 0 } else { 1 });
    }
    loop {}
}

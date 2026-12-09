#![no_std]
#![no_main]

extern crate alloc;

use alloc::boxed::Box;
use alloc::vec::Vec;
use core::alloc::{GlobalAlloc, Layout};

extern "C" {
    fn sys_write(fd: u64, buf: *const u8, len: u64) -> i64;
    fn sys_exit(code: u64) -> !;
    fn sys_mmap_anon(addr: u64, size: u64) -> u64;
}

struct BumpAllocator;

#[global_allocator]
static ALLOCATOR: BumpAllocator = BumpAllocator;
static mut NEXT_ALLOC: u64 = 0x0000_0001_0000_0000;

unsafe impl GlobalAlloc for BumpAllocator {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        let size = layout.size().max(1) as u64;
        let current = unsafe { NEXT_ALLOC };
        let address = (current + layout.align() as u64 - 1) & !(layout.align() as u64 - 1);
        let end = (address + size + 4095) & !4095;
        unsafe { NEXT_ALLOC = end };
        let address = unsafe { sys_mmap_anon(address, end - address) };
        if address == u64::MAX {
            core::ptr::null_mut()
        } else {
            address as *mut u8
        }
    }

    unsafe fn dealloc(&self, _ptr: *mut u8, _layout: Layout) {}
}

#[panic_handler]
fn panic(_info: &core::panic::PanicInfo) -> ! {
    loop {}
}

#[unsafe(no_mangle)]
pub extern "C" fn _start() -> ! {
    let mut values = Vec::new();
    for value in 1..=10u32 {
        values.push(value);
    }
    let boxed = Box::new(7u32);
    let sum: u32 = values.iter().sum();
    let passed = sum == 55 && values.len() == 10 && *boxed == 7;
    let message = if passed {
        b"alloc smoke: PASS\n".as_slice()
    } else {
        b"alloc smoke: FAIL\n".as_slice()
    };
    unsafe {
        sys_write(1, message.as_ptr(), message.len() as u64);
        sys_exit(if passed { 0 } else { 1 });
    }
    loop {}
}

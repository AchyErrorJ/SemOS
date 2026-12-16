// semos-pkg package `pixels` (kind=bin): generate a valid PNG (64x64
// RGBA gradient, zlib STORED blocks) with correct CRC32 + Adler32.
// Raw pointers only; no dynamic indexing, no `/` or `%`.
#![no_std]
#![no_main]

use core::arch::asm;

const OUT_PATH: &[u8] = b"/apps/out/pixels.png";
const W: usize = 64;
const H: usize = 64;
const RAW: usize = H * (1 + W * 4);
const MAX: usize = RAW + 256;

static mut IMG: [u8; MAX] = [0; MAX];

const SYS_FWRITE: u64 = 13;
const SYS_OPEN: u64 = 10;
const SYS_EXIT: u64 = 2;

#[inline(always)]
unsafe fn do_sys_write(fd: u64, buf: *const u8, len: u64) -> u64 {
    let ret: u64;
    asm!(
        "syscall",
        in("rax") SYS_FWRITE,
        in("rdi") fd,
        in("rsi") buf as u64,
        in("rdx") len,
        lateout("rax") ret,
        out("rcx") _,
        out("r11") _,
        options(nostack),
    );
    ret
}

#[inline(always)]
unsafe fn do_sys_open(path: *const u8, len: u64, flags: u64) -> u64 {
    let ret: u64;
    asm!(
        "syscall",
        in("rax") SYS_OPEN,
        in("rdi") path as u64,
        in("rsi") len,
        in("rdx") flags,
        lateout("rax") ret,
        out("rcx") _,
        out("r11") _,
        options(nostack),
    );
    ret
}

#[inline(always)]
unsafe fn do_sys_exit(code: u64) -> ! {
    asm!(
        "syscall",
        in("rax") SYS_EXIT,
        in("rdi") code,
        options(nostack),
    );
    loop {}
}

fn put_bytes(out: &mut [u8], at: usize, src: &[u8]) {
    let mut i = 0usize;
    while i < src.len() {
        unsafe {
            out.as_mut_ptr().add(at + i).write(src.as_ptr().add(i).read());
        }
        i += 1;
    }
}

fn put16(out: &mut [u8], at: usize, v: u16) {
    unsafe {
        let p = out.as_mut_ptr().add(at);
        p.write(v as u8);
        p.add(1).write((v >> 8) as u8);
    }
}

fn put32(out: &mut [u8], at: usize, v: u32) {
    unsafe {
        let p = out.as_mut_ptr().add(at);
        p.write((v >> 24) as u8);
        p.add(1).write((v >> 16) as u8);
        p.add(2).write((v >> 8) as u8);
        p.add(3).write(v as u8);
    }
}

fn crc32p(data: *const u8, len: usize) -> u32 {
    let mut c = 0xFFFF_FFFFu32;
    for i in 0..len {
        let b = unsafe { data.add(i).read() };
        c ^= b as u32;
        let mut k = 0;
        while k < 8 {
            c = if c & 1 != 0 { (c >> 1) ^ 0xEDB8_8320 } else { c >> 1 };
            k += 1;
        }
    }
    !c
}

fn adler32p(data: *const u8, len: usize) -> u32 {
    let mut a = 1u32;
    let mut b = 0u32;
    for i in 0..len {
        let x = unsafe { data.add(i).read() };
        a += x as u32;
        if a >= 65_521 {
            a -= 65_521;
        }
        b += a;
        if b >= 65_521 {
            b -= 65_521;
        }
    }
    (b << 16) | a
}

#[panic_handler]
fn panic(_info: &core::panic::PanicInfo) -> ! {
    loop {}
}

#[no_mangle]
pub extern "C" fn _start() -> ! {
    unsafe {
        let mut p = 0usize;
        let mut y = 0usize;
        while y < H {
            IMG.as_mut_ptr().add(p).write(0);
            p += 1;
            let mut x = 0usize;
            while x < W {
                IMG.as_mut_ptr().add(p).write((x * 4) as u8);
                IMG.as_mut_ptr().add(p + 1).write((y * 4) as u8);
                IMG.as_mut_ptr().add(p + 2).write(if x + y < 255 { (255 - x - y) as u8 } else { 0 });
                IMG.as_mut_ptr().add(p + 3).write(255);
                p += 4;
                x += 1;
            }
            y += 1;
        }

        let mut z = [0u8; RAW + 16];
        z.as_mut_ptr().write(0x78);
        z.as_mut_ptr().add(1).write(0x01);
        z.as_mut_ptr().add(2).write(1);
        z.as_mut_ptr().add(3).write(0);
        put16(&mut z, 4, RAW as u16);
        put16(&mut z, 6, !(RAW as u16));
        put_bytes(&mut z, 8, &IMG[..RAW]);
        let ad = adler32p(IMG.as_ptr(), RAW);
        put32(&mut z, 8 + RAW, ad);
        let zlen = 12 + RAW;

        let mut out = [0u8; 64];
        put_bytes(&mut out, 0, b"\x89PNG\r\n\x1a\n");
        put32(&mut out, 8, 13);
        put_bytes(&mut out, 12, b"IHDR");
        put32(&mut out, 16, W as u32);
        put32(&mut out, 20, H as u32);
        out.as_mut_ptr().add(24).write(8);
        out.as_mut_ptr().add(25).write(6);
        out.as_mut_ptr().add(26).write(0);
        out.as_mut_ptr().add(27).write(0);
        out.as_mut_ptr().add(28).write(0);
        let hcrc = crc32p(out.as_ptr().add(12), 17);
        put32(&mut out, 29, hcrc);

        let fd = do_sys_open(OUT_PATH.as_ptr(), OUT_PATH.len() as u64, 1);
        if fd == u64::MAX {
            do_sys_exit(1);
        }
        do_sys_write(fd, out.as_ptr(), 33);

        let mut idat = [0u8; 4];
        put32(&mut idat, 0, zlen as u32);
        do_sys_write(fd, idat.as_ptr(), 4);
        do_sys_write(fd, b"IDAT".as_ptr(), 4);
        do_sys_write(fd, z.as_ptr(), zlen);
        let dcrc = crc32p(z.as_ptr(), zlen);
        put32(&mut idat, 0, dcrc);
        do_sys_write(fd, idat.as_ptr(), 4);

        put32(&mut idat, 0, 0);
        do_sys_write(fd, idat.as_ptr(), 4);
        do_sys_write(fd, b"IEND".as_ptr(), 4);
        put32(&mut idat, 0, crc32p(b"IEND".as_ptr(), 4));
        do_sys_write(fd, idat.as_ptr(), 4);
        do_sys_write(1, b"pixels: wrote /apps/out/pixels.png\n".as_ptr(), 35);
        do_sys_exit(0);
    }
    loop {}
}

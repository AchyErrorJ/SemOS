use core::fmt::{self, Write};
use x86_64::instructions::port::Port;

static mut DATA: Port<u8> = Port::new(0x3F8);
static mut INT_ENABLE: Port<u8> = Port::new(0x3F9);
static mut FIFO: Port<u8> = Port::new(0x3FA);
static mut LINE_CTRL: Port<u8> = Port::new(0x3FB);
static mut MODEM_CTRL: Port<u8> = Port::new(0x3FC);
static mut LINE_STATUS: Port<u8> = Port::new(0x3FD);

pub fn init() {
    unsafe {
        INT_ENABLE.write(0);
        LINE_CTRL.write(0x80);
        DATA.write(1);
        INT_ENABLE.write(0);
        LINE_CTRL.write(3);
        FIFO.write(0xC7);
        MODEM_CTRL.write(0x0B);
    }
}

struct Serial;

impl Write for Serial {
    fn write_str(&mut self, s: &str) -> fmt::Result {
        for b in s.bytes() {
            if b == b'\n' {
                write_byte(b'\r');
            }
            write_byte(b);
        }
        Ok(())
    }
}

fn write_byte(byte: u8) {
    unsafe {
        for _ in 0..1_000_000 {
            if LINE_STATUS.read() & 0x20 != 0 {
                DATA.write(byte);
                return;
            }
            core::hint::spin_loop();
        }
    }
}

pub fn write_args(args: fmt::Arguments) {
    let _ = Serial.write_fmt(args);
}

#![no_std]

extern crate kernel_core;

pub fn kernel_core_metadata_smoke() -> usize {
    core::mem::size_of::<kernel_core::SUID>()
}

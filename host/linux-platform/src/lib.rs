//! Linux host implementations of the kernel-core platform interfaces.
//!
//! The kernel-core global platform, heap, registry, and journal are process
//! singletons. A consumer must therefore mount at most one image per process.

mod device;
mod platform;

pub use device::{FileBlockDevice, BLOCK_SIZE};
pub use platform::LinuxPlatform;

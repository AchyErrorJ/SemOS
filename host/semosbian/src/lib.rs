//! SemOSbian host runtime.
//!
//! One `Runtime` mounts one image in one process. Kernel-core's platform,
//! heap, registry, and journal are process-global and cannot currently be
//! reset for a second independent mount.

use kernel_core::drivers::traits::{BlockDevice, DriverError};
use kernel_core::fs::paths::{FsError, Namespace};
use kernel_core::semantic::journal::{self, MountOutcome};
use kernel_core::semantic::object::{ContentType, SecurityTier};
use kernel_core::semantic::registry::{global_registry, init_global_registry};
use semos_linux_platform::{FileBlockDevice, LinuxPlatform, BLOCK_SIZE};
use std::fmt;
use std::io;
use std::path::Path;

/// Keep the SemFS superblocks at the same 4 MiB boundary as bare metal.
pub const SEMFS_SB_LBA: u64 = 8192;
/// Match `semos-srbl`'s shared bare-metal journal bound (16 MiB).
pub const JOURNAL_LOG_CAP: u64 = 32768;
pub const DEFAULT_IMAGE_SIZE: u64 = 24 * 1024 * 1024;
pub const DEFAULT_HEAP_SIZE: usize = 16 * 1024 * 1024;
pub const MIN_IMAGE_SECTORS: u64 = SEMFS_SB_LBA + 3;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MountInfo {
    Formatted,
    Mounted { records: usize, torn: bool },
}

#[derive(Debug)]
pub enum Error {
    Io(io::Error),
    Fs(FsError),
    Driver(DriverError),
    ImageTooSmall { sectors: u64 },
    JournalUnavailable,
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Io(error) => write!(f, "{error}"),
            Self::Fs(error) => write!(f, "SemFS operation failed: {error:?}"),
            Self::Driver(error) => write!(f, "image flush failed: {error:?}"),
            Self::ImageTooSmall { sectors } => write!(
                f,
                "image has {sectors} sectors; SemFS needs at least {MIN_IMAGE_SECTORS}"
            ),
            Self::JournalUnavailable => write!(f, "SemFS journal is unavailable"),
        }
    }
}

impl std::error::Error for Error {}

impl From<io::Error> for Error {
    fn from(error: io::Error) -> Self {
        Self::Io(error)
    }
}

impl From<FsError> for Error {
    fn from(error: FsError) -> Self {
        Self::Fs(error)
    }
}

pub struct Runtime {
    device: &'static FileBlockDevice,
    mount: MountInfo,
}

impl Runtime {
    /// Create and format a new image. An existing path is never replaced.
    pub fn format(path: impl AsRef<Path>, size_bytes: u64) -> Result<Self, Error> {
        let device = FileBlockDevice::create(path, size_bytes)?;
        Self::boot(device)
    }

    /// Open an existing image and replay its real SemFS journal.
    pub fn open(path: impl AsRef<Path>) -> Result<Self, Error> {
        let device = FileBlockDevice::open(path)?;
        Self::boot(device)
    }

    fn boot(device: FileBlockDevice) -> Result<Self, Error> {
        if device.block_count() < MIN_IMAGE_SECTORS {
            return Err(Error::ImageTooSmall {
                sectors: device.block_count(),
            });
        }
        let log_sectors = (device.block_count() - SEMFS_SB_LBA - 2).min(JOURNAL_LOG_CAP);
        let device = Box::leak(Box::new(device));

        // Match the working bare-metal order: platform + heap, clear registry,
        // mount/replay, then install the root only if replay did not restore it.
        LinuxPlatform::new(DEFAULT_HEAP_SIZE)?.install()?;
        init_global_registry();
        let mount = match journal::mount(device, SEMFS_SB_LBA, log_sectors) {
            MountOutcome::Formatted => MountInfo::Formatted,
            MountOutcome::Mounted { records, torn } => MountInfo::Mounted { records, torn },
            MountOutcome::Unavailable => return Err(Error::JournalUnavailable),
        };
        Namespace::init()?;
        device.flush().map_err(Error::Driver)?;
        Ok(Self { device, mount })
    }

    pub fn mount_info(&self) -> MountInfo {
        self.mount
    }

    pub fn image_bytes(&self) -> u64 {
        self.device.size_bytes()
    }

    pub fn block_count(&self) -> u64 {
        self.device.block_count()
    }

    pub fn journal_sectors(&self) -> u64 {
        (self.device.block_count() - SEMFS_SB_LBA - 2).min(JOURNAL_LOG_CAP)
    }

    pub fn mkdir(&self, path: &str) -> Result<(), Error> {
        Namespace::mkdir(path).map(|_| ()).map_err(Error::Fs)
    }

    /// Create a file or replace its existing bytes.
    pub fn write_file(&self, path: &str, content: &[u8]) -> Result<(), Error> {
        match Namespace::write_file(path, content) {
            Ok(()) => Ok(()),
            Err(FsError::NotFound) => Namespace::create_file(path, SecurityTier::Public, content)
                .map(|_| ())
                .map_err(Error::Fs),
            Err(error) => Err(Error::Fs(error)),
        }
    }

    pub fn read_file(&self, path: &str) -> Result<Vec<u8>, Error> {
        let suid = Namespace::resolve(path)?;
        let registry = global_registry();
        let object = registry.get(&suid).ok_or(FsError::NotFound)?;
        if object.content_type == ContentType::Structured {
            return Err(Error::Fs(FsError::IsADirectory));
        }
        object
            .content
            .as_bytes()
            .map(|bytes| bytes.to_vec())
            .ok_or_else(|| Error::Fs(FsError::Corrupt))
    }

    pub fn list(&self, path: &str) -> Result<Vec<String>, Error> {
        let mut names = Vec::new();
        Namespace::for_each_child(path, &mut |name| names.push(name.to_owned()))?;
        names.sort();
        Ok(names)
    }

    pub fn remove(&self, path: &str) -> Result<(), Error> {
        Namespace::unlink(path).map_err(Error::Fs)
    }

    pub fn flush(&self) -> Result<(), Error> {
        self.device.flush().map_err(Error::Driver)
    }
}

pub fn validate_size_mib(size_mib: u64) -> Result<u64, io::Error> {
    let bytes = size_mib
        .checked_mul(1024 * 1024)
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "image size overflows bytes"))?;
    if bytes % BLOCK_SIZE as u64 != 0 {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "image size must align to 512-byte sectors",
        ));
    }
    Ok(bytes)
}

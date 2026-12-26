use kernel_core::drivers::traits::{BlockDevice, DriverError, DriverResult};
use std::fs::{File, OpenOptions};
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::path::Path;
use std::sync::Mutex;

pub const BLOCK_SIZE: usize = 512;

/// A checked, synchronous 512-byte block device backed by one image file.
///
/// Writes call `sync_data` before returning because kernel-core's SemFS
/// journal is write-through and does not issue a separate flush per record.
#[derive(Debug)]
pub struct FileBlockDevice {
    file: Mutex<File>,
    block_count: u64,
}

impl FileBlockDevice {
    /// Create a new fixed-size image without replacing an existing file.
    pub fn create(path: impl AsRef<Path>, size_bytes: u64) -> io::Result<Self> {
        validate_image_size(size_bytes)?;
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .create_new(true)
            .open(path)?;
        file.set_len(size_bytes)?;
        file.sync_all()?;
        Self::from_file(file)
    }

    /// Open an existing image for read/write access.
    pub fn open(path: impl AsRef<Path>) -> io::Result<Self> {
        let file = OpenOptions::new().read(true).write(true).open(path)?;
        Self::from_file(file)
    }

    fn from_file(file: File) -> io::Result<Self> {
        let size_bytes = file.metadata()?.len();
        validate_image_size(size_bytes)?;
        Ok(Self {
            file: Mutex::new(file),
            block_count: size_bytes / BLOCK_SIZE as u64,
        })
    }

    fn checked_offset(&self, block: u64, len: usize) -> DriverResult<u64> {
        if len % BLOCK_SIZE != 0 {
            return Err(DriverError::InvalidParameter);
        }
        let sectors = u64::try_from(len / BLOCK_SIZE).map_err(|_| DriverError::InvalidParameter)?;
        let end = block.checked_add(sectors).ok_or(DriverError::OutOfBounds)?;
        if end > self.block_count {
            return Err(DriverError::OutOfBounds);
        }
        block
            .checked_mul(BLOCK_SIZE as u64)
            .ok_or(DriverError::OutOfBounds)
    }

    fn lock(&self) -> DriverResult<std::sync::MutexGuard<'_, File>> {
        self.file.lock().map_err(|_| DriverError::NotReady)
    }
}

fn validate_image_size(size_bytes: u64) -> io::Result<()> {
    if size_bytes == 0 || size_bytes % BLOCK_SIZE as u64 != 0 {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "image size must be a non-zero multiple of 512 bytes",
        ));
    }
    Ok(())
}

impl BlockDevice for FileBlockDevice {
    fn read_blocks(&self, block: u64, buf: &mut [u8]) -> DriverResult<()> {
        let offset = self.checked_offset(block, buf.len())?;
        let mut file = self.lock()?;
        file.seek(SeekFrom::Start(offset))
            .map_err(|_| DriverError::IoError)?;
        file.read_exact(buf).map_err(|_| DriverError::IoError)
    }

    fn write_blocks(&self, block: u64, buf: &[u8]) -> DriverResult<()> {
        let offset = self.checked_offset(block, buf.len())?;
        let mut file = self.lock()?;
        file.seek(SeekFrom::Start(offset))
            .map_err(|_| DriverError::IoError)?;
        file.write_all(buf).map_err(|_| DriverError::IoError)?;
        file.sync_data().map_err(|_| DriverError::IoError)
    }

    fn flush(&self) -> DriverResult<()> {
        self.lock()?.sync_all().map_err(|_| DriverError::IoError)
    }

    fn block_size(&self) -> usize {
        BLOCK_SIZE
    }

    fn block_count(&self) -> u64 {
        self.block_count
    }

    fn name(&self) -> &'static str {
        "semosbian-file"
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicU64, Ordering};

    static NEXT_IMAGE: AtomicU64 = AtomicU64::new(0);

    struct TestImage(PathBuf);

    impl TestImage {
        fn new(size_bytes: u64) -> Self {
            let id = NEXT_IMAGE.fetch_add(1, Ordering::Relaxed);
            let path = std::env::temp_dir().join(format!(
                "semos-linux-platform-{}-{id}.img",
                std::process::id()
            ));
            let _ = std::fs::remove_file(&path);
            FileBlockDevice::create(&path, size_bytes).unwrap();
            Self(path)
        }
    }

    impl Drop for TestImage {
        fn drop(&mut self) {
            let _ = std::fs::remove_file(&self.0);
        }
    }

    #[test]
    fn block_round_trip_uses_requested_sector() {
        let image = TestImage::new(4 * BLOCK_SIZE as u64);
        let device = FileBlockDevice::open(&image.0).unwrap();
        let data = [0x5a; BLOCK_SIZE];
        let mut actual = [0; BLOCK_SIZE];
        device.write_blocks(2, &data).unwrap();
        device.read_blocks(2, &mut actual).unwrap();
        assert_eq!(actual, data);
        device.read_blocks(0, &mut actual).unwrap();
        assert_eq!(actual, [0; BLOCK_SIZE]);
    }

    #[test]
    fn rejects_unaligned_and_out_of_bounds_access() {
        let image = TestImage::new(2 * BLOCK_SIZE as u64);
        let device = FileBlockDevice::open(&image.0).unwrap();
        assert_eq!(
            device.read_blocks(0, &mut [0; 1]),
            Err(DriverError::InvalidParameter)
        );
        assert_eq!(
            device.read_blocks(1, &mut [0; 2 * BLOCK_SIZE]),
            Err(DriverError::OutOfBounds)
        );
        assert_eq!(
            device.write_blocks(u64::MAX, &[0; BLOCK_SIZE]),
            Err(DriverError::OutOfBounds)
        );
    }

    #[test]
    fn create_never_replaces_an_existing_image() {
        let image = TestImage::new(BLOCK_SIZE as u64);
        let error = FileBlockDevice::create(&image.0, BLOCK_SIZE as u64).unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::AlreadyExists);
    }
}

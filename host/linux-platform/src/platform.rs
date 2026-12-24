use kernel_core::memory::heap;
use kernel_core::platform::Platform;
use std::alloc::{alloc_zeroed, dealloc, Layout};
use std::io::{self, Read, Write};
use std::ptr::NonNull;
use std::time::{Instant, SystemTime, UNIX_EPOCH};

const HEAP_ALIGNMENT: usize = 4096;

struct HeapArena {
    ptr: NonNull<u8>,
    layout: Layout,
}

impl HeapArena {
    fn new(size: usize) -> io::Result<Self> {
        if size < HEAP_ALIGNMENT || size % HEAP_ALIGNMENT != 0 {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "kernel heap size must be a non-zero multiple of 4096 bytes",
            ));
        }
        let layout = Layout::from_size_align(size, HEAP_ALIGNMENT).map_err(|_| {
            io::Error::new(io::ErrorKind::InvalidInput, "invalid kernel heap layout")
        })?;
        // SAFETY: layout is valid and ownership is released in Drop.
        let ptr = NonNull::new(unsafe { alloc_zeroed(layout) }).ok_or_else(|| {
            io::Error::new(io::ErrorKind::OutOfMemory, "could not allocate kernel heap")
        })?;
        Ok(Self { ptr, layout })
    }
}

impl Drop for HeapArena {
    fn drop(&mut self) {
        // SAFETY: this is the pointer and layout returned by alloc_zeroed.
        unsafe { dealloc(self.ptr.as_ptr(), self.layout) }
    }
}

// The arena is owned and never moved after installation. Actual allocation is
// serialized by the host runtime's single-threaded mount contract.
unsafe impl Send for HeapArena {}
unsafe impl Sync for HeapArena {}

/// Linux implementation of the platform services used by kernel-core.
pub struct LinuxPlatform {
    started: Instant,
    heap: HeapArena,
}

impl LinuxPlatform {
    pub fn new(heap_size: usize) -> io::Result<Self> {
        Ok(Self {
            started: Instant::now(),
            heap: HeapArena::new(heap_size)?,
        })
    }

    /// Install this process's global platform and initialize kernel-core's
    /// explicit heap. This must be called exactly once, before registry use.
    pub fn install(self) -> io::Result<&'static Self> {
        let platform = Box::leak(Box::new(self));
        // SAFETY: the leaked platform and its arena remain valid until process
        // exit, and the host runtime calls this once during single-threaded init.
        unsafe { kernel_core::platform::set_platform(platform) };
        heap::init();
        let (_, free_bytes, _) = heap::stats();
        if free_bytes == 0 {
            return Err(io::Error::new(
                io::ErrorKind::Other,
                "kernel-core heap did not initialize",
            ));
        }
        Ok(platform)
    }
}

impl Platform for LinuxPlatform {
    fn serial_write(&self, s: &str) {
        let _ = std::io::stderr().lock().write_all(s.as_bytes());
    }

    fn ticks(&self) -> u64 {
        u64::try_from(self.started.elapsed().as_micros()).unwrap_or(u64::MAX)
    }

    fn halt(&self) {
        std::thread::park();
    }

    fn heap_arena(&self) -> Option<(*mut u8, usize)> {
        Some((self.heap.ptr.as_ptr(), self.heap.layout.size()))
    }

    fn schedule(&self) {
        std::thread::yield_now();
    }

    fn random_bytes(&self, buf: &mut [u8]) -> Result<(), ()> {
        let mut random = std::fs::File::open("/dev/urandom").map_err(|_| ())?;
        random.read_exact(buf).map_err(|_| ())
    }

    fn wall_clock(&self) -> Option<u64> {
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .ok()
            .map(|duration| duration.as_secs())
    }
}

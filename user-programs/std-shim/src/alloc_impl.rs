//! User-space heap allocator backed by SYS_MMAP_ANON.
//!
//! A first-fit free list reuses released blocks and coalesces adjacent free
//! regions. New memory is mapped contiguously at USER_HEAP_BASE as needed.

use core::alloc::{GlobalAlloc, Layout};
use core::cell::UnsafeCell;
use core::sync::atomic::{AtomicBool, Ordering};
use crate::arch::{SYS_MMAP_ANON, syscall2};

const USER_HEAP_BASE: u64 = 0x0000_0001_0000_0000;
const GROW_CHUNK: u64 = 1024 * 1024;
const HEADER_SIZE: usize = 16;
const MIN_BLOCK_SIZE: usize = 32;

#[repr(C)]
struct FreeBlock {
    size: usize,
    next: *mut FreeBlock,
}

#[repr(C)]
struct UsedBlock {
    size: usize,
    align_offset: usize,
}

struct HeapState {
    free_head: *mut FreeBlock,
    end: u64,
}

pub struct SemosAllocator {
    state: UnsafeCell<HeapState>,
    lock: AtomicBool,
}

unsafe impl Sync for SemosAllocator {}

impl SemosAllocator {
    pub const fn new() -> Self {
        Self {
            state: UnsafeCell::new(HeapState {
                free_head: core::ptr::null_mut(),
                end: USER_HEAP_BASE,
            }),
            lock: AtomicBool::new(false),
        }
    }

    #[inline]
    fn acquire(&self) {
        while self
            .lock
            .compare_exchange_weak(false, true, Ordering::Acquire, Ordering::Relaxed)
            .is_err()
        {
            core::hint::spin_loop();
        }
    }

    #[inline]
    fn release(&self) {
        self.lock.store(false, Ordering::Release);
    }

    unsafe fn ensure(&self, st: &mut HeapState, bytes: u64) -> bool {
        if st.end == u64::MAX || bytes > u64::MAX - st.end {
            return false;
        }
        if bytes == 0 {
            return true;
        }
        let chunk = if bytes > GROW_CHUNK {
            (bytes + 0xFFF) & !0xFFF
        } else {
            GROW_CHUNK
        };
        let base = st.end;
        if syscall2(SYS_MMAP_ANON, base, chunk) == u64::MAX {
            return false;
        }
        st.end += chunk;
        insert_free(st, base as *mut FreeBlock, chunk as usize);
        true
    }
}

unsafe fn insert_free(st: &mut HeapState, block: *mut FreeBlock, size: usize) {
    (*block).size = size;
    (*block).next = core::ptr::null_mut();

    let mut previous: *mut FreeBlock = core::ptr::null_mut();
    let mut link: *mut *mut FreeBlock = &raw mut st.free_head;
    let mut current = st.free_head;
    while !current.is_null() && (current as usize) < block as usize {
        previous = current;
        link = &raw mut (*current).next;
        current = (*current).next;
    }
    (*block).next = current;
    *link = block;

    if !current.is_null() && block as usize + (*block).size == current as usize {
        (*block).size += (*current).size;
        (*block).next = (*current).next;
    }
    if !previous.is_null() && previous as usize + (*previous).size == block as usize {
        (*previous).size += (*block).size;
        (*previous).next = (*block).next;
    }
}

unsafe impl GlobalAlloc for SemosAllocator {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        let align = layout.align();
        if layout.size() == 0 || align == 0 || !align.is_power_of_two() || align > 4096 {
            return core::ptr::null_mut();
        }

        self.acquire();
        let st = &mut *self.state.get();
        let payload = (layout.size().max(HEADER_SIZE) + HEADER_SIZE - 1) & !(HEADER_SIZE - 1);
        let total_needed = HEADER_SIZE + payload;
        let mut link: *mut *mut FreeBlock = &raw mut st.free_head;
        let mut current = st.free_head;
        let mut result = core::ptr::null_mut();

        while !current.is_null() {
            let block_size = (*current).size;
            let block_addr = current as usize;
            let payload_addr = (block_addr + HEADER_SIZE + align - 1) & !(align - 1);
            let align_offset = payload_addr - (block_addr + HEADER_SIZE);
            let needed = total_needed + align_offset;
            if block_size >= needed {
                let remaining = block_size - needed;
                if remaining >= MIN_BLOCK_SIZE {
                    let new_block = (block_addr + needed) as *mut FreeBlock;
                    (*new_block).size = remaining;
                    (*new_block).next = (*current).next;
                    *link = new_block;
                } else {
                    *link = (*current).next;
                }
                let header = (payload_addr - HEADER_SIZE) as *mut UsedBlock;
                (*header).size = total_needed;
                (*header).align_offset = align_offset;
                result = payload_addr as *mut u8;
                break;
            }
            link = &raw mut (*current).next;
            current = (*current).next;
        }

        if result.is_null() {
            let request = total_needed as u64 + align as u64;
            if self.ensure(st, request) {
                self.release();
                return self.alloc(layout);
            }
        }
        self.release();
        result
    }

    unsafe fn dealloc(&self, ptr: *mut u8, _layout: Layout) {
        if ptr.is_null() {
            return;
        }
        self.acquire();
        let st = &mut *self.state.get();
        let header = (ptr as usize - HEADER_SIZE) as *mut UsedBlock;
        let align_offset = (*header).align_offset;
        let block = (ptr as usize - HEADER_SIZE - align_offset) as *mut FreeBlock;
        let size = (*header).size + align_offset;
        let valid = block as usize >= USER_HEAP_BASE as usize
            && block as usize <= st.end as usize
            && size >= MIN_BLOCK_SIZE
            && size <= st.end as usize - block as usize;
        if valid {
            insert_free(st, block, size);
        }
        self.release();
    }
}

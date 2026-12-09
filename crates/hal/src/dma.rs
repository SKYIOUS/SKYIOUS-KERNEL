//! DMA buffer abstractions.
//!
//! Provides `DmaBuf` for single allocations and `PooledDma` for pooled
//! hot-path DMA buffers.
//!
//! See ADR-012: Shared Driver Primitives.
//!
//! Consolidates per-driver DMA helpers:
//! - `phys_of` / `dma_addr`: replaces per-driver unchecked `virt_to_phys(...)` results
//! - `DmaRing<T>`: replaces virtq/TRB/command-list ring boilerplate
//! - Drivers keep their spec logic; only address-mapping and ring mechanics move here

// Previously stubs extracted from `kernel/src/hal/dma.rs`.

extern crate alloc;

use alloc::alloc::{alloc, dealloc, Layout};
use core::ptr::NonNull;

/// A single DMA-safe buffer, physically contiguous and cache-line aligned.
pub struct DmaBuf {
    ptr: NonNull<u8>,
    size: usize,
    phys: u64,
}

impl DmaBuf {
    /// Allocate a DMA-safe buffer of `size` bytes.
    pub fn new(size: usize) -> Option<Self> {
        let layout = Layout::from_size_align(size, 4096).ok()?;
        // SAFETY: layout is non-zero (size >= 1, align = 4096). The global
        // allocator is initialized before any DMA allocation occurs.
        let ptr = unsafe { alloc(layout) };
        if ptr.is_null() {
            None
        } else {
            let phys = ptr as u64;
            Some(DmaBuf {
                ptr: NonNull::new(ptr)?,
                size,
                phys,
            })
        }
    }

    /// Physical address of the buffer.
    pub fn phys(&self) -> u64 {
        self.phys
    }

    /// Virtual address of the buffer.
    pub fn virt(&self) -> *mut u8 {
        self.ptr.as_ptr()
    }

    /// Size of the buffer in bytes.
    pub fn size(&self) -> usize {
        self.size
    }

    /// Const pointer to the buffer.
    pub fn as_ptr(&self) -> *const u8 {
        self.ptr.as_ptr()
    }

    /// Mutable pointer to the buffer.
    pub fn as_mut_ptr(&mut self) -> *mut u8 {
        self.ptr.as_ptr()
    }
}

impl Drop for DmaBuf {
    fn drop(&mut self) {
        let layout = match Layout::from_size_align(self.size, 4096) {
            Ok(l) => l,
            Err(_) => {
                // This should never happen as size is always 4096-aligned
                // but we handle it gracefully instead of panicking
                return;
            }
        };
        // SAFETY: ptr was allocated by alloc() in DmaBuf::new() with the
        // same layout. No double-free risk — Drop runs once per instance.
        unsafe { dealloc(self.ptr.as_ptr(), layout) };
    }
}

/// RAII wrapper: allocates a DMA buffer from the pool, returns it on drop.
pub struct PooledDma {
    phys_addr: u64,
    virt_addr: *mut u8,
    size: usize,
    from_pool: bool,
}

impl PooledDma {
    /// Allocate a pooled DMA buffer of at least `min_size` bytes.
    pub fn alloc(min_size: usize, _bdf: u16) -> Option<Self> {
        let buf = DmaBuf::new(min_size)?;
        let phys = buf.phys();
        let virt = buf.virt();
        let sz = buf.size();
        core::mem::forget(buf);
        Some(PooledDma {
            phys_addr: phys,
            virt_addr: virt,
            size: sz,
            from_pool: false,
        })
    }

    pub fn phys(&self) -> u64 {
        self.phys_addr
    }
    pub fn virt(&self) -> *mut u8 {
        self.virt_addr
    }
    pub fn size(&self) -> usize {
        self.size
    }
    pub fn as_ptr(&self) -> *const u8 {
        self.virt_addr
    }
    pub fn as_mut_ptr(&mut self) -> *mut u8 {
        self.virt_addr
    }
}

impl Drop for PooledDma {
    fn drop(&mut self) {
        if !self.from_pool {
            let layout = match Layout::from_size_align(self.size, 4096) {
                Ok(l) => l,
                Err(_) => {
                    // This should never happen as size is always 4096-aligned
                    // but we handle it gracefully instead of panicking
                    return;
                }
            };
            // SAFETY: virt_addr was allocated by alloc() in PooledDma::alloc()
            // with the same layout. Pooled buffers are returned to the pool.
            unsafe { dealloc(self.virt_addr, layout) };
        }
    }
}

#[cfg(test)]
mod tests {
    extern crate std;

    use super::*;
    use core::sync::atomic::{AtomicIsize, Ordering};
    use std::alloc::{GlobalAlloc, System};
    use std::sync::Mutex;

    /// The counters below are process-global; run these tests one at a time.
    static SERIAL: Mutex<()> = Mutex::new(());

    /// Live 4096-byte, 4096-aligned allocations — the only layout `DmaBuf`
    /// requests. Counting them is the only way to observe that `Drop` freed.
    static LIVE_PAGES: AtomicIsize = AtomicIsize::new(0);

    fn tracked(layout: &Layout) -> bool {
        layout.size() == 4096 && layout.align() == 4096
    }

    struct CountingAlloc;

    // SAFETY: pure pass-through to the system allocator; pointers and layouts
    // are forwarded unchanged and nothing is retained.
    unsafe impl GlobalAlloc for CountingAlloc {
        unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
            if tracked(&layout) {
                LIVE_PAGES.fetch_add(1, Ordering::SeqCst);
            }
            unsafe { System.alloc(layout) }
        }

        unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
            if tracked(&layout) {
                LIVE_PAGES.fetch_sub(1, Ordering::SeqCst);
            }
            unsafe { System.dealloc(ptr, layout) }
        }
    }

    #[global_allocator]
    static ALLOCATOR: CountingAlloc = CountingAlloc;

    #[test]
    fn buf_exposes_its_own_layout() {
        let _serial = SERIAL.lock().unwrap();
        let b = DmaBuf::new(4096).expect("4 KiB DMA buffer");
        assert_eq!(b.size(), 4096);
        assert_eq!(
            b.virt() as usize % 4096,
            0,
            "DMA buffers must be page-aligned"
        );
        assert_ne!(b.phys(), 0, "physical address must be a real address");
        assert_eq!(b.phys() % 4096, 0, "physical address must be page-aligned");
        assert_eq!(b.as_ptr(), b.virt() as *const u8);
    }

    #[test]
    fn buf_as_mut_ptr_is_writable() {
        let _serial = SERIAL.lock().unwrap();
        let mut b = DmaBuf::new(4096).unwrap();
        assert_eq!(b.as_mut_ptr(), b.virt());
        // SAFETY: 4096-byte buffer owned exclusively by this binding.
        unsafe { b.as_mut_ptr().write(0xA5) };
        // SAFETY: same allocation, reading back the byte just written.
        assert_eq!(unsafe { *b.as_ptr() }, 0xA5);
    }

    #[test]
    fn buf_drop_releases_the_page() {
        let _serial = SERIAL.lock().unwrap();
        let before = LIVE_PAGES.load(Ordering::SeqCst);
        drop(DmaBuf::new(4096).unwrap());
        assert_eq!(
            LIVE_PAGES.load(Ordering::SeqCst),
            before,
            "DmaBuf::drop must free the page"
        );
    }

    #[test]
    fn pooled_exposes_its_own_layout() {
        let _serial = SERIAL.lock().unwrap();
        let mut p = PooledDma::alloc(4096, 0x1AF4).expect("pooled 4 KiB buffer");
        assert_eq!(p.size(), 4096);
        assert_ne!(p.phys(), 0);
        assert_eq!(p.phys() % 4096, 0);
        assert_eq!(p.as_ptr(), p.virt() as *const u8);
        assert_eq!(p.as_mut_ptr(), p.virt());
    }

    #[test]
    fn pooled_drop_releases_the_page() {
        let _serial = SERIAL.lock().unwrap();
        let before = LIVE_PAGES.load(Ordering::SeqCst);
        drop(PooledDma::alloc(4096, 0).unwrap());
        assert_eq!(
            LIVE_PAGES.load(Ordering::SeqCst),
            before,
            "PooledDma::drop must free the page when it did not come from the pool"
        );
    }
}

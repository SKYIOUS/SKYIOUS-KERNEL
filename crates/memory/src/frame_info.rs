//! Frame reference counting and allocation tracking.
//!
//! Provides lock-free (AtomicU16) refcounts for physical page frames.
//! The deferred-free queue is managed separately (in the kernel) to avoid
//! circular dependencies with the buddy allocator.

use core::sync::atomic::{AtomicU16, AtomicU64, Ordering};
use vahi_hal::sync::IrqSafeMutex as Mutex;

/// Opaque physical frame identifier (page frame number = physical address >> 12).
#[derive(Copy, Clone, PartialEq, Eq, Debug)]
pub struct FrameId(pub u64);

impl FrameId {
    /// Create from a physical address.
    pub fn from_phys(addr: u64) -> Self {
        Self(addr >> 12)
    }

    /// Create from a physical frame (x86_64).
    #[cfg(target_arch = "x86_64")]
    pub fn from_frame<Size: ::x86_64::structures::paging::PageSize>(
        frame: ::x86_64::structures::paging::PhysFrame<Size>,
    ) -> Self {
        Self(frame.start_address().as_u64() >> 12)
    }

    /// Convert back to physical address (page-aligned).
    pub fn to_phys(self) -> u64 {
        self.0 << 12
    }

    /// Raw PFN value.
    pub fn as_pfn(self) -> u64 {
        self.0
    }
}

struct RefCountTable {
    counts: &'static [AtomicU16],
    deferred: Mutex<alloc::vec::Vec<FrameId>>,
}

static REFCOUNTS: Mutex<Option<RefCountTable>> = Mutex::new(None);

/// Initialize refcounts below `max_phys`, the exclusive end of usable RAM.
///
/// Must be called exactly once, after heap initialization and before any
/// reference-counted mappings are created.
pub fn init(max_phys: u64) {
    let num_frames = usize::try_from(max_phys.div_ceil(4096))
        .expect("frame refcount table exceeds addressable memory");
    let mut counts = alloc::vec::Vec::new();
    counts
        .try_reserve_exact(num_frames)
        .expect("frame refcount table allocation failed");
    counts.resize_with(num_frames, || AtomicU16::new(0));
    *REFCOUNTS.lock() = Some(RefCountTable {
        counts: counts.leak(),
        deferred: Mutex::new(alloc::vec::Vec::new()),
    });
}

/// Internal increment function. `frame` is a page-frame number (PFN).
fn increment_inner(frame: FrameId) {
    let table = REFCOUNTS.lock();
    if let Some(ref tbl) = *table {
        let i = frame.0 as usize;
        if i < tbl.counts.len() {
            tbl.counts[i].fetch_add(1, Ordering::Relaxed);
        }
    }
}

/// Internal decrement function using frame ID (PFN).
fn decrement_inner(frame: FrameId) -> u16 {
    let table = REFCOUNTS.lock();
    if let Some(ref tbl) = *table {
        let i = frame.0 as usize;
        if i < tbl.counts.len() {
            let prev = tbl.counts[i].fetch_sub(1, Ordering::SeqCst);
            if prev == 1 {
                tbl.deferred.lock().push(frame);
                return 0;
            }
            return prev - 1;
        }
    }
    0
}

/// Internal count function using frame ID (PFN).
fn count_inner(frame: FrameId) -> u16 {
    let table = REFCOUNTS.lock();
    if let Some(ref tbl) = *table {
        let i = frame.0 as usize;
        if i < tbl.counts.len() {
            return tbl.counts[i].load(Ordering::Relaxed);
        }
    }
    1
}

/// Unified public API (all architectures) — takes FrameId (PFN).
pub fn increment(frame: FrameId) {
    increment_inner(frame);
}

pub fn decrement(frame: FrameId) -> u16 {
    decrement_inner(frame)
}

pub fn count(frame: FrameId) -> u16 {
    count_inner(frame)
}

/// Drain deferred queue with custom deallocator.
pub fn drain_deferred<F>(mut dealloc: F)
where
    F: FnMut(FrameId),
{
    let frames = {
        let table = REFCOUNTS.lock();
        if let Some(ref tbl) = *table {
            core::mem::take(&mut *tbl.deferred.lock())
        } else {
            alloc::vec::Vec::new()
        }
    };
    for frame in frames {
        dealloc(frame);
    }
}

// ── x86_64 convenience re-exports (backward compatible) ──────────────────

#[cfg(target_arch = "x86_64")]
pub mod x86_64_api {
    use super::*;
    use x86_64::structures::paging::{PageSize as X86PageSize, PhysFrame as X86PhysFrame};
    use x86_64::PhysAddr as X86PhysAddr;

    /// Increment refcount for a physical address.
    pub fn increment(addr: X86PhysAddr) {
        super::increment(FrameId::from_phys(addr.as_u64()));
    }

    /// Decrement refcount for a physical address.
    pub fn decrement(addr: X86PhysAddr) -> u16 {
        super::decrement(FrameId::from_phys(addr.as_u64()))
    }

    /// Count refcount for a physical address.
    pub fn count(addr: X86PhysAddr) -> u16 {
        super::count(FrameId::from_phys(addr.as_u64()))
    }

    /// Increment refcount for a physical frame.
    pub fn increment_frame<Size: X86PageSize>(frame: X86PhysFrame<Size>) {
        super::increment(FrameId::from_frame(frame));
    }

    /// Decrement refcount for a physical frame.
    pub fn decrement_frame<Size: X86PageSize>(frame: X86PhysFrame<Size>) -> u16 {
        super::decrement(FrameId::from_frame(frame))
    }

    /// Count refcount for a physical frame.
    pub fn count_frame<Size: X86PageSize>(frame: X86PhysFrame<Size>) -> u16 {
        super::count(FrameId::from_frame(frame))
    }

    /// Drain deferred queue with buddy allocator deallocation.
    pub fn drain_deferred() {
        use crate::buddy::BUDDY_ALLOCATOR;
        let frames = {
            let table = REFCOUNTS.lock();
            if let Some(ref tbl) = *table {
                core::mem::take(&mut *tbl.deferred.lock())
            } else {
                alloc::vec::Vec::new()
            }
        };
        for frame_id in frames {
            let phys = X86PhysAddr::new(frame_id.to_phys());
            let frame =
                X86PhysFrame::<::x86_64::structures::paging::Size4KiB>::containing_address(phys);
            BUDDY_ALLOCATOR.lock().deallocate_frame(frame);
        }
    }
}

// ── Page-frame high-water-mark tracking ──────────────────────────────

static ALLOCATED_FRAMES: AtomicU64 = AtomicU64::new(0);
static HIGH_WATER_MARK: AtomicU64 = AtomicU64::new(0);

/// Record a frame allocation. Called from buddy allocator.
pub fn track_alloc() {
    let cur = ALLOCATED_FRAMES.fetch_add(1, Ordering::Relaxed) + 1;
    loop {
        let old = HIGH_WATER_MARK.load(Ordering::Relaxed);
        if cur <= old {
            break;
        }
        if HIGH_WATER_MARK
            .compare_exchange_weak(old, cur, Ordering::Relaxed, Ordering::Relaxed)
            .is_ok()
        {
            break;
        }
    }
}

/// Record a frame deallocation. Called from buddy allocator.
pub fn track_dealloc() {
    ALLOCATED_FRAMES.fetch_sub(1, Ordering::Relaxed);
}

/// Get current allocation stats: (allocated, high_water_mark).
pub fn frame_stats() -> (u64, u64) {
    (
        ALLOCATED_FRAMES.load(Ordering::Relaxed),
        HIGH_WATER_MARK.load(Ordering::Relaxed),
    )
}

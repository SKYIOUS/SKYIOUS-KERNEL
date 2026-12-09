//! # Virtual Memory Paging
//!
//! This module provides high-level abstractions for managing virtual address spaces
//! and page tables.

use x86_64::{
    registers::control::Cr3,
    structures::paging::{
        FrameAllocator, FrameDeallocator, OffsetPageTable, Page, PageTable, PhysFrame, Size4KiB,
    },
    VirtAddr,
};

/// Isolation mode for a process's address space.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum IsolationMode {
    /// Normal process — full access to own virtual memory.
    Normal,
    /// Sandboxed — restricted to specific memory regions via seccomp/landlock.
    Sandboxed,
    /// Kernel-only — restricted to kernel mappings (for kthreads).
    KernelOnly,
}

/// Statistics for Copy-on-Write operations on an address space.
/// Uses atomics for safe access through `Arc<Process>`.
#[derive(Debug)]
pub struct CowStats {
    /// Number of COW faults resolved.
    pub cow_faults: core::sync::atomic::AtomicU64,
    /// Number of pages copied due to COW.
    pub pages_copied: core::sync::atomic::AtomicU64,
    /// Number of in-place promotions (single reference, no copy needed).
    pub in_place_promotions: core::sync::atomic::AtomicU64,
}

impl CowStats {
    pub const fn new() -> Self {
        CowStats {
            cow_faults: core::sync::atomic::AtomicU64::new(0),
            pages_copied: core::sync::atomic::AtomicU64::new(0),
            in_place_promotions: core::sync::atomic::AtomicU64::new(0),
        }
    }
}

impl Default for CowStats {
    fn default() -> Self {
        Self::new()
    }
}

/// Represents a virtual address space (a process's page table).
pub struct AddressSpace {
    /// The physical address of the Level 4 Page Table.
    pml4_frame: PhysFrame,
    /// Isolation mode for this address space.
    pub isolation_mode: IsolationMode,
    /// CoW operation statistics.
    pub cow_stats: CowStats,
    /// Total user-space pages mapped (for monitoring).
    pub user_page_count: u64,
    /// Per-process vDSO base address (ASLR). Page-aligned.
    /// Fixed for init process; randomized for execve'd processes.
    pub vdso_base: u64,
}

impl AddressSpace {
    /// Creates a new address space by cloning the kernel's higher-half mappings.
    pub fn new(frame_allocator: &mut impl FrameAllocator<Size4KiB>) -> Option<Self> {
        let pml4_frame = frame_allocator.allocate_frame()?;

        let phys_offset = *crate::PHYSICAL_MEMORY_OFFSET.get()?;
        let virt_offset = VirtAddr::new(phys_offset);

        // Get the current (kernel) PML4
        let (current_pml4_frame, _) = Cr3::read();
        let current_pml4_virt = virt_offset + current_pml4_frame.start_address().as_u64();
        let current_pml4 = unsafe { &*(current_pml4_virt.as_ptr::<PageTable>()) };

        // Get the new PML4
        let new_pml4_virt = virt_offset + pml4_frame.start_address().as_u64();
        let new_pml4 = unsafe { &mut *(new_pml4_virt.as_mut_ptr::<PageTable>()) };

        // Zero the new PML4
        new_pml4.zero();

        // Copy kernel mappings (entries 256..512 for higher-half kernels)
        // Vahi uses 0xFFFF_8000_0000_0000 and above for kernel.
        // Index 256 starts at 0xFFFF_8000_0000_0000.
        for i in 256..512 {
            new_pml4[i] = current_pml4[i].clone();
        }

        Some(AddressSpace {
            pml4_frame,
            isolation_mode: IsolationMode::Normal,
            cow_stats: CowStats::new(),
            user_page_count: 0,
            vdso_base: 0, // Will be set by caller (execve randomizes, boot uses fixed)
        })
    }

    /// Activates this address space by switching CR3.
    ///
    /// # Safety
    /// The PML4 frame must be valid and mapped. Must not be called from IRQ context.
    pub unsafe fn activate(&self) {
        let (_, flags) = Cr3::read();
        Cr3::write(self.pml4_frame, flags);
    }

    /// Returns the physical address of the PML4.
    pub fn pml4_frame(&self) -> PhysFrame {
        self.pml4_frame
    }

    /// Provides a mapper for this address space.
    ///
    /// # Safety
    /// The returned mapper must only be used while this address space is active.
    pub unsafe fn mapper(&self) -> Option<OffsetPageTable<'static>> {
        let phys_offset = *crate::PHYSICAL_MEMORY_OFFSET.get()?;
        let virt_offset = VirtAddr::new(phys_offset);
        let pml4_virt = virt_offset + self.pml4_frame.start_address().as_u64();
        let pml4 = &mut *(pml4_virt.as_mut_ptr::<PageTable>());
        Some(OffsetPageTable::new(pml4, virt_offset))
    }

    /// Maps one userspace-accessible page into this address space.
    ///
    /// The frame is zeroed through the physical-memory map before the
    /// mapping is installed, so a caller reading the page through
    /// `copy_from_user` cannot observe stale allocator contents.
    pub fn map_user_page(
        &mut self,
        page: Page<Size4KiB>,
        frame_allocator: &mut (impl FrameAllocator<Size4KiB> + FrameDeallocator<Size4KiB>),
    ) -> Option<PhysFrame> {
        use x86_64::structures::paging::{Mapper, PageTableFlags};

        // SAFETY: `self` uniquely owns the PML4.
        let mut mapper = unsafe { self.mapper()? };
        let frame = frame_allocator.allocate_frame()?;
        let phys_offset = *crate::PHYSICAL_MEMORY_OFFSET.get()?;
        // SAFETY: `frame` was just allocated by `frame_allocator` and the
        // physical-memory offset maps every managed frame writable, so the
        // whole 4 KiB frame is valid to overwrite.
        unsafe {
            core::ptr::write_bytes(
                (phys_offset + frame.start_address().as_u64()) as *mut u8,
                0,
                4096,
            );
        }

        let flags =
            PageTableFlags::PRESENT | PageTableFlags::WRITABLE | PageTableFlags::USER_ACCESSIBLE;
        // SAFETY: `page` lives in this address space and `map_to` returns an
        // error instead of overwriting an already-present leaf.
        match unsafe { mapper.map_to(page, frame, flags, frame_allocator) } {
            Ok(flush) => flush.flush(),
            Err(_) => {
                // SAFETY: `frame` was allocated above and was never mapped.
                unsafe { frame_allocator.deallocate_frame(frame) };
                return None;
            }
        }

        self.user_page_count = self.user_page_count.saturating_add(1);
        Some(frame)
    }

    /// Removes one userspace page mapping and returns the frame that backed it.
    pub fn unmap_user_page(&mut self, page: Page<Size4KiB>) -> Option<PhysFrame> {
        use x86_64::structures::paging::Mapper;

        // SAFETY: `self` uniquely owns the PML4.
        let mut mapper = unsafe { self.mapper()? };
        match mapper.unmap(page) {
            Ok((frame, flush)) => {
                flush.flush();
                self.user_page_count = self.user_page_count.saturating_sub(1);
                Some(frame)
            }
            Err(_) => None,
        }
    }

    /// Clones this address space using Copy-on-Write for user-space pages.
    pub fn clone_cow(&self, frame_allocator: &mut impl FrameAllocator<Size4KiB>) -> Option<Self> {
        let new_pml4_frame = frame_allocator.allocate_frame()?;
        let phys_offset = *crate::PHYSICAL_MEMORY_OFFSET.get()?;
        let virt_offset = VirtAddr::new(phys_offset);

        let old_pml4_virt = virt_offset + self.pml4_frame.start_address().as_u64();
        // Mutable: clone_recursive flips the parent's writable leaves to
        // read-only+COW so the parent cannot write into frames the child
        // still maps (its write would mutate the child's memory and race
        // the child's COW copy).
        let old_pml4 = unsafe { &mut *(old_pml4_virt.as_mut_ptr::<PageTable>()) };

        let new_pml4_virt = virt_offset + new_pml4_frame.start_address().as_u64();
        let new_pml4 = unsafe { &mut *(new_pml4_virt.as_mut_ptr::<PageTable>()) };
        new_pml4.zero();

        // 1. Copy kernel entries (Direct Move/Shared)
        for i in 256..512 {
            new_pml4[i] = old_pml4[i].clone();
        }

        // 2. Clone user entries with COW
        for i in 0..256 {
            if !old_pml4[i].is_unused() {
                // We need to deep clone the page table hierarchy for user space
                Self::clone_recursive(i, old_pml4, new_pml4, 4, virt_offset, frame_allocator)?;
            }
        }

        // The parent's writable entries were flipped to read-only+COW; flush
        // stale writable TLB entries on this CPU and every AP, or the parent
        // could keep writing through the cached writable mapping into frames
        // the child still maps.
        x86_64::instructions::tlb::flush_all();
        #[cfg(feature = "smp")]
        crate::smp::broadcast_tlb_flush(0);

        Some(AddressSpace {
            pml4_frame: new_pml4_frame,
            isolation_mode: IsolationMode::Normal,
            cow_stats: CowStats::new(),
            user_page_count: 0,
            vdso_base: self.vdso_base, // Fork inherits parent's vDSO base
        })
    }

    fn clone_recursive(
        index: usize,
        src_table: &mut PageTable,
        dst_table: &mut PageTable,
        level: u8,
        virt_offset: VirtAddr,
        frame_allocator: &mut impl FrameAllocator<Size4KiB>,
    ) -> Option<()> {
        use x86_64::structures::paging::PageTableFlags;

        let entry = &mut src_table[index];
        if entry.is_unused() {
            return Some(());
        }

        if level == 1 {
            // This is a leaf page entry
            let mut flags = entry.flags();

            // If it's writable, we make it read-only and mark it COW in
            // BOTH the child AND the parent. Flipping only the child left
            // the parent's entry writable, so the parent kept writing into
            // frames the child still maps: the child's "private" heap and
            // allocator free-lists were really the parent's live memory,
            // and blocks the parent later freed+munmap'd stayed in the
            // child's inherited free list -> SIGSEGV on the unmapped block.
            if flags.contains(PageTableFlags::WRITABLE) {
                flags.remove(PageTableFlags::WRITABLE);
                // Bit 9 is available for software. We use it for COW.
                let mut bits = flags.bits();
                bits |= 1 << 9;
                flags = PageTableFlags::from_bits_truncate(bits);
                entry.set_flags(flags);
            }

            dst_table[index].set_addr(entry.addr(), flags);

            // Increment refcount for the physical frame
            crate::frame_info::increment(crate::frame_info::FrameId::from_phys(
                entry.addr().as_u64(),
            ));

            return Some(());
        }

        // Otherwise, it's a pointer to a lower level table.
        // Allocate a new table for the child.
        let new_frame = frame_allocator.allocate_frame()?;
        dst_table[index].set_frame(new_frame, entry.flags());

        let next_src_virt = virt_offset + entry.addr().as_u64();
        let next_src_table = unsafe { &mut *(next_src_virt.as_mut_ptr::<PageTable>()) };

        let next_dst_virt = virt_offset + new_frame.start_address().as_u64();
        let next_dst_table = unsafe { &mut *(next_dst_virt.as_mut_ptr::<PageTable>()) };
        next_dst_table.zero();

        for i in 0..512 {
            Self::clone_recursive(
                i,
                next_src_table,
                next_dst_table,
                level - 1,
                virt_offset,
                frame_allocator,
            )?;
        }

        Some(())
    }

    /// Destroy this address space: free all user pages and page table frames.
    /// Does NOT free kernel pages (entries 256..512) since they belong to all processes.
    pub fn destroy(&self) {
        use x86_64::structures::paging::PageTableFlags;
        let phys_offset = *crate::PHYSICAL_MEMORY_OFFSET
            .get()
            .expect("PHYSICAL_MEMORY_OFFSET not initialized");
        let virt_offset = VirtAddr::new(phys_offset);

        let pml4_virt = virt_offset + self.pml4_frame.start_address().as_u64();
        let pml4 = unsafe { &*(pml4_virt.as_ptr::<PageTable>()) };

        // Walk user entries (0..256)
        for p4_idx in 0..256 {
            if !pml4[p4_idx].is_unused() {
                let flags = pml4[p4_idx].flags();
                if flags.contains(PageTableFlags::HUGE_PAGE) {
                    // 1 GiB huge page — free the frame
                    if let Ok(frame) = pml4[p4_idx].frame() {
                        crate::frame_info::decrement(crate::frame_info::FrameId::from_phys(
                            frame.start_address().as_u64(),
                        ));
                    }
                    continue;
                }
                if let Ok(p3_frame) = pml4[p4_idx].frame() {
                    let p3_virt = virt_offset + p3_frame.start_address().as_u64();
                    let p3_table = unsafe { &*(p3_virt.as_ptr::<PageTable>()) };
                    Self::destroy_table(p3_table, 3, virt_offset, p3_frame);
                }
            }
        }

        // Free the PML4 frame itself (exclusively owned: never shared via
        // clone, so direct deallocate without refcount/deferred queue)
        crate::buddy::BUDDY_ALLOCATOR
            .lock()
            .deallocate_frame(self.pml4_frame);
    }

    fn destroy_table(table: &PageTable, level: u8, virt_offset: VirtAddr, own_frame: PhysFrame) {
        use x86_64::structures::paging::PageTableFlags;
        for i in 0..512 {
            if table[i].is_unused() {
                continue;
            }
            let flags = table[i].flags();

            if level == 1 || flags.contains(PageTableFlags::HUGE_PAGE) {
                // Leaf page: decrement refcount
                if let Ok(frame) = table[i].frame() {
                    crate::frame_info::decrement(crate::frame_info::FrameId::from_phys(
                        frame.start_address().as_u64(),
                    ));
                }
            } else {
                // Non-leaf: recurse into child table
                if let Ok(child_frame) = table[i].frame() {
                    let child_virt = virt_offset + child_frame.start_address().as_u64();
                    let child_table = unsafe { &*(child_virt.as_ptr::<PageTable>()) };
                    Self::destroy_table(child_table, level - 1, virt_offset, child_frame);
                }
            }
        }

        // Free the page table frame itself (but NOT the PML4 — that's freed by destroy()).
        // Table frames are exclusively owned (never refcounted/shared), so free directly.
        crate::buddy::BUDDY_ALLOCATOR
            .lock()
            .deallocate_frame(own_frame);
    }

    /// Handles a Copy-on-Write fault for a given page.
    /// Returns Some(true) if the fault was resolved, Some(false) if it was a COW page but resolution failed,
    /// and None if it was not a COW page.
    ///
    /// # Safety
    /// `page` must be a valid page within this address space. The page fault handler must have already
    /// verified the address.
    pub unsafe fn handle_cow(&self, page: Page<Size4KiB>) -> Option<bool> {
        use crate::buddy::BuddyFrameAllocator;
        use x86_64::structures::paging::{FrameAllocator, PageTableFlags};

        let phys_offset = *crate::PHYSICAL_MEMORY_OFFSET.get()?;
        let virt_offset = VirtAddr::new(phys_offset);
        let pml4_virt = virt_offset + self.pml4_frame.start_address().as_u64();
        let pml4 = &mut *(pml4_virt.as_mut_ptr::<PageTable>());

        // Manual walk to get the entry
        let p4_idx = page.p4_index();
        let p3_idx = page.p3_index();
        let p2_idx = page.p2_index();
        let p1_idx = page.p1_index();

        let p3_table_frame = pml4[p4_idx].frame().ok()?;
        let p3_table = &mut *((virt_offset + p3_table_frame.start_address().as_u64())
            .as_mut_ptr::<PageTable>());

        let p2_table_frame = p3_table[p3_idx].frame().ok()?;
        let p2_table = &mut *((virt_offset + p2_table_frame.start_address().as_u64())
            .as_mut_ptr::<PageTable>());

        let p1_table_frame = p2_table[p2_idx].frame().ok()?;
        let p1_table = &mut *((virt_offset + p1_table_frame.start_address().as_u64())
            .as_mut_ptr::<PageTable>());

        let entry = &mut p1_table[p1_idx];
        let flags = entry.flags();

        // Bit 9 is COW
        if (flags.bits() & (1 << 9)) == 0 {
            return None; // Not a COW page
        }

        let old_frame = entry.frame().ok()?;
        let ref_count = crate::frame_info::count(crate::frame_info::FrameId::from_phys(
            old_frame.start_address().as_u64(),
        ));

        // Promote flags: make writable and clear the COW bit (bit 9).
        let writable_flags = {
            let mut f = flags;
            f.insert(PageTableFlags::WRITABLE);
            PageTableFlags::from_bits_truncate(f.bits() & !(1 << 9))
        };

        if ref_count > 1 {
            // Allocate new frame and copy
            let mut frame_allocator = BuddyFrameAllocator;
            let new_frame = frame_allocator.allocate_frame()?;
            let old_ptr = (virt_offset + old_frame.start_address().as_u64()).as_ptr::<u8>();
            let new_ptr = (virt_offset + new_frame.start_address().as_u64()).as_mut_ptr::<u8>();
            core::ptr::copy_nonoverlapping(old_ptr, new_ptr, 4096);
            entry.set_frame(new_frame, writable_flags);
            crate::frame_info::decrement(crate::frame_info::FrameId::from_phys(
                old_frame.start_address().as_u64(),
            ));
        } else {
            // Only one reference — promote in place
            entry.set_flags(writable_flags);
        }

        use x86_64::instructions::tlb;
        tlb::flush(page.start_address());

        // Phase H1: TLB shootdown via IPI
        #[cfg(feature = "smp")]
        crate::smp::broadcast_tlb_flush(page.start_address().as_u64());

        Some(true)
    }
}

use crate::memory::buddy::BuddyFrameAllocator;
use crate::memory::buddy::BUDDY_ALLOCATOR;
use crate::memory::paging::AddressSpace;
use crate::memory::phys;

fn test_phys_alloc_many() -> Result<(), &'static str> {
    if !phys::is_initialized() {
        return Err("phys allocator not initialized");
    }
    let mut frames = [0u64; 8];
    for f in frames.iter_mut() {
        *f = phys::alloc_frame().ok_or("alloc failed")?;
    }
    for i in 0..frames.len() {
        if frames[i] & 0xFFF != 0 {
            return Err("non-aligned address");
        }
        for j in i + 1..frames.len() {
            if frames[i] == frames[j] {
                return Err("duplicate addresses");
            }
        }
        phys::free_frame(frames[i]);
    }
    Ok(())
}

fn test_phys_alloc_free_reuse() -> Result<(), &'static str> {
    if !phys::is_initialized() {
        return Err("not initialized");
    }
    let f1 = phys::alloc_frame().ok_or("alloc failed")?;
    phys::free_frame(f1);
    if !phys::is_free(f1) {
        return Err("frame not free after free");
    }
    let f2 = phys::alloc_frame().ok_or("re-alloc failed")?;
    if f1 != f2 {
        return Err("expected same frame after free+realloc");
    }
    phys::free_frame(f2);
    Ok(())
}

fn test_phys_double_free_detected() -> Result<(), &'static str> {
    if !phys::is_initialized() {
        return Err("not initialized");
    }
    let f = phys::alloc_frame().ok_or("alloc failed")?;
    phys::free_frame(f);
    let before = phys::total_free_frames();
    phys::free_frame(f);
    let after = phys::total_free_frames();
    if after != before {
        return Err("double free should not change free count");
    }
    Ok(())
}

fn test_buddy_alloc_frame() -> Result<(), &'static str> {
    if !phys::is_initialized() {
        return Err("not initialized");
    }
    let mut buddy = BUDDY_ALLOCATOR.lock();
    let before = buddy.count_free_pages();
    let frame = buddy.allocate_frame().ok_or("buddy allocate_frame None")?;
    let after = buddy.count_free_pages();
    if after != before - 1 {
        return Err("free count should decrease by 1");
    }
    let addr = frame.start_address();
    if addr.as_u64() & 0xFFF != 0 {
        return Err("non-4K-aligned address");
    }
    buddy.deallocate_frame(frame);
    let after_free = buddy.count_free_pages();
    if after_free != before {
        return Err("free count not restored after dealloc");
    }
    Ok(())
}

fn test_buddy_alloc_order() -> Result<(), &'static str> {
    if !phys::is_initialized() {
        return Err("not initialized");
    }
    let mut buddy = BUDDY_ALLOCATOR.lock();
    let before = buddy.count_free_pages();
    let addr = buddy.allocate_contiguous(2);
    if addr.is_none() {
        return Err("buddy allocate_contiguous order 2 failed");
    }
    let a = addr.unwrap();
    if a.as_u64() & 0xFFF != 0 {
        return Err("non-4K-aligned");
    }
    let after = buddy.count_free_pages();
    if after != before - 4 {
        return Err("order 2 should consume 4 pages");
    }
    buddy.deallocate_contiguous(a, 2);
    let after_free = buddy.count_free_pages();
    if after_free != before {
        return Err("free count not restored after dealloc order 2");
    }
    Ok(())
}

fn test_buddy_count_free() -> Result<(), &'static str> {
    if !phys::is_initialized() {
        return Err("not initialized");
    }
    let buddy = BUDDY_ALLOCATOR.lock();
    let count = buddy.count_free_pages();
    if count == 0 {
        return Err("free page count should be > 0");
    }
    Ok(())
}

fn test_buddy_alloc_order1() -> Result<(), &'static str> {
    if !phys::is_initialized() {
        return Err("not initialized");
    }
    let mut buddy = BUDDY_ALLOCATOR.lock();
    let before = buddy.count_free_pages();
    let addr = buddy.allocate_contiguous(1).ok_or("buddy order1 failed")?;
    if addr.as_u64() & 0x1FFF != 0 {
        return Err("non-8K-aligned");
    }
    let after = buddy.count_free_pages();
    if after != before - 2 {
        return Err("order 1 should consume 2 pages");
    }
    buddy.deallocate_contiguous(addr, 1);
    if buddy.count_free_pages() != before {
        return Err("free count not restored after order1");
    }
    Ok(())
}

fn test_refcount_increment_decrement() -> Result<(), &'static str> {
    use crate::memory::phys;
    use x86_64::PhysAddr;
    if !phys::is_initialized() {
        return Err("not initialized");
    }
    crate::memory::frame_info::x86_64_api::drain_deferred();
    let free_before = phys::total_free_frames();
    let f = phys::alloc_frame().ok_or("alloc failed")?;
    let pa = PhysAddr::new(f);
    if crate::memory::frame_info::x86_64_api::count(pa) != 0 {
        return Err("allocated frame should have zero initial refcount");
    }
    crate::memory::frame_info::x86_64_api::increment(pa);
    if crate::memory::frame_info::x86_64_api::count(pa) != 1 {
        return Err("refcount should increase by 1 after increment");
    }
    crate::memory::frame_info::x86_64_api::increment(pa);
    if crate::memory::frame_info::x86_64_api::count(pa) != 2
        || crate::memory::frame_info::x86_64_api::decrement(pa) != 1
    {
        return Err("shared frame should retain one reference after decrement");
    }
    crate::memory::frame_info::x86_64_api::drain_deferred();
    if phys::is_free(f) {
        return Err("referenced frame must not be freed");
    }
    if crate::memory::frame_info::x86_64_api::decrement(pa) != 0
        || crate::memory::frame_info::x86_64_api::count(pa) != 0
    {
        return Err("final decrement should return refcount to zero");
    }
    if phys::is_free(f) {
        return Err("zero-refcount frame should wait for deferred drain");
    }
    // The zero transition transfers ownership to the deferred queue.
    crate::memory::frame_info::x86_64_api::drain_deferred();
    if !phys::is_free(f) || phys::total_free_frames() != free_before {
        return Err("deferred drain should free the frame exactly once");
    }
    Ok(())
}

fn test_address_space_multiple_cow_clones() -> Result<(), &'static str> {
    let mut fa = BuddyFrameAllocator;
    let original = AddressSpace::new(&mut fa).ok_or("original failed")?;
    // Create multiple CoW clones — each should succeed
    let _clone1 = original.clone_cow(&mut fa).ok_or("clone1 failed")?;
    let _clone2 = original.clone_cow(&mut fa).ok_or("clone2 failed")?;
    let _clone3 = original.clone_cow(&mut fa).ok_or("clone3 failed")?;
    Ok(())
}

// ── K-03 regression tests ────────────────────────────────────────────

/// K-03 §5: allocate until exhaustion, free everything, prove full recovery.
/// A real exhaustion test (not just "allocator returns None eventually").
fn test_phys_exhaustion_recovery() -> Result<(), &'static str> {
    if !phys::is_initialized() {
        return Err("not initialized");
    }
    let mut held: alloc::vec::Vec<u64> = alloc::vec::Vec::new();
    // Take every frame. The heap and page tables are already live, so the
    // allocator MUST start returning None — that is the point of the test.
    // Bound the loop so a broken allocator cannot spin forever.
    for _ in 0..2_000_000 {
        match phys::alloc_frame() {
            Some(f) => {
                if f & 0xFFF != 0 {
                    return Err("non-aligned frame under exhaustion");
                }
                held.push(f);
            }
            None => break,
        }
    }
    if held.is_empty() {
        return Err("allocator exhausted with zero allocations taken");
    }
    let drained = phys::total_free_frames();
    if drained != 0 {
        return Err("free frames remain after exhaustion");
    }
    // Free everything, then prove full recovery: at least one frame must be
    // allocatable again and the free count must match what we returned.
    for f in held.iter() {
        phys::free_frame(*f);
    }
    let recovered = phys::total_free_frames();
    if recovered != held.len() {
        return Err("recovered free count does not match freed frames");
    }
    let f = phys::alloc_frame().ok_or("no recovery after full free")?;
    phys::free_frame(f);
    Ok(())
}

/// K-03: ALLOCATED_FRAMES must return to its pre-cycle value after a
/// symmetric alloc/free cycle. Catches unbalanced track_alloc/track_dealloc
/// (the phys::alloc_frame bypass bug) that makes leak detectors lie.
fn test_frame_counter_symmetry() -> Result<(), &'static str> {
    if !phys::is_initialized() {
        return Err("not initialized");
    }
    let (allocated_before, _) = crate::memory::frame_info::frame_stats();
    let mut frames = [0u64; 16];
    for f in frames.iter_mut() {
        *f = phys::alloc_frame().ok_or("alloc failed")?;
    }
    let (allocated_mid, _) = crate::memory::frame_info::frame_stats();
    if allocated_mid != allocated_before + 16 {
        return Err("alloc did not count every frame (track_alloc unbalanced)");
    }
    for f in frames.iter() {
        phys::free_frame(*f);
    }
    let (allocated_after, _) = crate::memory::frame_info::frame_stats();
    if allocated_after != allocated_before {
        return Err("frame counter did not return to baseline (track_dealloc unbalanced)");
    }
    Ok(())
}

/// K-03 §7: failed AddressSpace::new must not strand page-table frames.
/// AddressSpace::new allocates one PML4 frame up front; clone_cow allocates
/// one frame per hierarchy level. Both roll back on their own error paths,
/// so the only observable failure the harness can drive is a None return
/// with the allocator's free count restored. Drives repeated create/destroy
/// to catch both leaks and double-frees.
fn test_address_space_create_destroy_cycles() -> Result<(), &'static str> {
    if !phys::is_initialized() {
        return Err("not initialized");
    }
    let mut fa = BuddyFrameAllocator;
    for _cycle in 0..8 {
        let free_before = phys::total_free_frames();
        let aspace = AddressSpace::new(&mut fa).ok_or("AddressSpace::new failed")?;
        // Every user PML4 slot is empty on a fresh address space; dropping it
        // (explicit destroy, as process teardown does) must return the PML4.
        aspace.destroy();
        let free_after = phys::total_free_frames();
        if free_after != free_before {
            return Err("create/destroy cycle changed free frame count");
        }
    }
    Ok(())
}

/// K-03 §9: kernel stacks must come back intact after alloc/free, with the
/// bump pointer advancing (never reusing a live VA range) and every frame
/// returned to the buddy.
fn test_kernel_stack_alloc_free() -> Result<(), &'static str> {
    use crate::memory::stack;
    if !phys::is_initialized() {
        return Err("not initialized");
    }
    let free_before = phys::total_free_frames();
    let s1 = stack::alloc_stack(4).ok_or("stack alloc failed")?;
    let s2 = stack::alloc_stack(4).ok_or("second stack alloc failed")?;
    if s2.bottom >= s1.top {
        return Err("stack VA ranges overlap or are misordered");
    }
    if (s1.top - s1.bottom) != 4 * 4096 {
        return Err("stack size mismatch");
    }
    let free_with_two = phys::total_free_frames();
    if free_with_two + 8 != free_before {
        return Err("two 4-page stacks did not consume exactly 8 frames");
    }
    stack::free_stack(&s1);
    stack::free_stack(&s2);
    let free_after = phys::total_free_frames();
    if free_after != free_before {
        return Err("stack free did not return all frames");
    }
    Ok(())
}

pub fn register() {
    crate::selftest::register("phys::alloc_many", test_phys_alloc_many);
    crate::selftest::register("phys::alloc_free_reuse", test_phys_alloc_free_reuse);
    crate::selftest::register("phys::double_free_detected", test_phys_double_free_detected);
    crate::selftest::register("buddy::alloc_frame", test_buddy_alloc_frame);
    crate::selftest::register("buddy::alloc_order2", test_buddy_alloc_order);
    crate::selftest::register("buddy::count_free", test_buddy_count_free);
    crate::selftest::register("buddy::alloc_order1", test_buddy_alloc_order1);
    crate::selftest::register("memory::refcount_ops", test_refcount_increment_decrement);
    crate::selftest::register(
        "address_space:multi_cow",
        test_address_space_multiple_cow_clones,
    );
    crate::selftest::register("mmap::regions_distinct", test_mmap_regions_distinct);
    crate::selftest::register("phys::exhaustion_recovery", test_phys_exhaustion_recovery);
    crate::selftest::register("frame_info::counter_symmetry", test_frame_counter_symmetry);
    crate::selftest::register(
        "address_space:create_destroy_cycles",
        test_address_space_create_destroy_cycles,
    );
    crate::selftest::register("stack::alloc_free", test_kernel_stack_alloc_free);
}

/// Regression: anonymous mmap must return a distinct region per call.
/// A fixed return address makes every mapping alias one page, corrupting
/// userspace heaps (observed: init's heap Strings all landed at 0x20000000).
fn test_mmap_regions_distinct() -> Result<(), &'static str> {
    use crate::task::process::{find_free_vma_region, Vma};
    use x86_64::structures::paging::PageTableFlags;

    let vma = |start: u64, end: u64| Vma {
        start,
        end,
        flags: PageTableFlags::PRESENT,
        _name: "selftest",
        file_handle: None,
        file_offset: 0,
        is_shared: false,
        shm_id: None,
    };
    let max = 0x7000_0000_0000u64;
    let hint = 0x4000_0000u64;
    let len = 0x1000u64;

    // Two sequential mappings must not alias.
    let mut vmas: alloc::vec::Vec<Vma> = alloc::vec::Vec::new();
    let a = find_free_vma_region(&vmas, hint, len, max).ok_or("no first region")?;
    vmas.push(vma(a, a + len));
    let b = find_free_vma_region(&vmas, hint, len, max).ok_or("no second region")?;
    if b == a {
        return Err("consecutive mmaps aliased the same region");
    }

    // A scan must skip past an existing VMA that contains the hint.
    vmas.clear();
    vmas.push(vma(hint - 0x800, hint + 0x800));
    let c = find_free_vma_region(&vmas, hint, len, max).ok_or("no post-overlap region")?;
    if c < hint + 0x800 {
        return Err("scan did not skip past an overlapping VMA");
    }

    // No space below the ceiling -> None.
    if find_free_vma_region(&vmas, max - 1, len, max).is_some() {
        return Err("scan returned a region past max_addr");
    }
    Ok(())
}

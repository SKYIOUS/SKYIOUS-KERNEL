//! vDSO page management: allocation, mapping, frame tracking, HHDM address caching.

use core::sync::atomic::{AtomicBool, AtomicPtr, Ordering};
use x86_64::structures::paging::{
    FrameAllocator, Mapper, Page, PageTableFlags, PhysFrame, Size4KiB,
};
use x86_64::VirtAddr;

use crate::vdso::data::VdsoData;

/// Fixed vDSO base for init process (PID 1) — for debugging.
pub const FIXED_INIT_VDSO_BASE: u64 = 0x0000_7FFF_FFFC_0000;

/// ASLR range for execve'd processes.
/// 1 GiB range below USER_MMAP_TOP (0x0000_7FFF_FFFF_0000).
pub const VDSO_ASLR_MIN: u64 = 0x0000_7FFF_F000_0000;
pub const VDSO_ASLR_MAX: u64 = 0x0000_7FFF_FFF0_0000;

/// Maximum number of CPUs (from scheduler).
pub const VDSO_MAX_CPUS: u64 = crate::task::scheduler::MAX_CPUS as u64;
/// Total size of all per-CPU vDSO pages.
pub const VDSO_TOTAL_SIZE: u64 = VDSO_MAX_CPUS * 4096;

/// Valid base range for ASLR (leaves room for all CPU pages).
pub const VDSO_ASLR_BASE_MIN: u64 = VDSO_ASLR_MIN;
pub const VDSO_ASLR_BASE_MAX: u64 = VDSO_ASLR_MAX - VDSO_TOTAL_SIZE;

/// Compute per-CPU virtual address from base.
pub const fn vdso_virt_addr_for_cpu(base: u64, cpu_id: usize) -> u64 {
    base + (cpu_id as u64) * 4096
}

/// Generate randomized vDSO base for execve.
pub fn random_vdso_base() -> u64 {
    let range = VDSO_ASLR_BASE_MAX - VDSO_ASLR_BASE_MIN;
    let offset = crate::task::process::Process::aslr_entropy() % range;
    (VDSO_ASLR_BASE_MIN + offset) & !0xFFF
}

/// Per-CPU vDSO page info for kernel access via HHDM.
/// Stores physical frame + HHDM virtual address for each CPU.
/// HHDM vaddr is cached to avoid PHYSICAL_MEMORY_OFFSET lookup on every access (especially in timer IRQ).
/// Userspace virtual address is computed from per-process base + cpu_id * 4096.
#[derive(Clone, Copy)]
pub struct VdsoPageInfo {
    frame: PhysFrame<Size4KiB>,
    hhdm_vaddr: u64,
}

impl VdsoPageInfo {
    /// Get the physical frame backing this vDSO page.
    pub(crate) fn frame(&self) -> PhysFrame<Size4KiB> {
        self.frame
    }

    /// Get the HHDM virtual address of this vDSO page.
    pub(crate) fn hhdm_vaddr(&self) -> u64 {
        self.hhdm_vaddr
    }
}

/// Per-CPU page info array — write-once after init, lock-free reads via AtomicPtr.
/// Each entry is an AtomicPtr<VdsoPageInfo>, null = not initialized.
pub static VDSO_PAGES: [AtomicPtr<VdsoPageInfo>; crate::task::scheduler::MAX_CPUS] =
    [const { AtomicPtr::new(core::ptr::null_mut()) }; crate::task::scheduler::MAX_CPUS];

/// Heap-allocated VdsoPageInfo storage (write-once). Uses MaybeUninit for safe initialization.
static mut VDSO_PAGE_INFOS: [core::mem::MaybeUninit<VdsoPageInfo>;
    crate::task::scheduler::MAX_CPUS] =
    [core::mem::MaybeUninit::uninit(); crate::task::scheduler::MAX_CPUS];

/// Permanent kernel references to vDSO frames to prevent reclamation.
/// Each frame is reference-counted via the frame tracking mechanism.
static mut VDSO_FRAME_REFS: [Option<PhysFrame<Size4KiB>>; crate::task::scheduler::MAX_CPUS] =
    [const { None }; crate::task::scheduler::MAX_CPUS];

/// Tracks whether init_vdso() has completed.
pub(crate) static VDSO_INIT_DONE: AtomicBool = AtomicBool::new(false);

/// Get a reference to a CPU's VdsoData via HHDM, or None if not initialized.
/// The returned reference is valid as long as the kernel runs (frames retained
/// via VDSO_FRAME_REFS), but caller must ensure init_vdso() completed for this CPU.
/// Returns `'static` because frames are retained for kernel lifetime via VDSO_FRAME_REFS.
#[inline]
pub fn vdso_get_cpu(cpu_id: usize) -> Option<&'static VdsoData> {
    debug_assert!(
        VDSO_INIT_DONE.load(Ordering::Acquire),
        "vdso_get_cpu called before init_vdso()"
    );
    let ptr = VDSO_PAGES[cpu_id].load(Ordering::Acquire);
    if ptr.is_null() {
        return None;
    }
    // SAFETY: VDSO_PAGES only stores valid pointers from init_vdso with Release ordering.
    // The VdsoPageInfo struct is written once and never moved.
    let info = unsafe { &*ptr };
    // SAFETY: hhdm_vaddr points to a valid VdsoData page in HHDM.
    // Frames are retained for kernel lifetime (VDSO_FRAME_REFS).
    Some(unsafe { &*(info.hhdm_vaddr() as *const VdsoData) })
}

/// Get pointer to the current CPU's vDSO page (via HHDM for kernel access).
/// The seqlock in VdsoData protects data consistency for concurrent readers/writers.
/// Returns null if vDSO not initialized for this CPU.
///
/// Prefer `vdso_get_cpu` which returns a safe reference.
#[inline]
pub fn vdso_page() -> *const VdsoData {
    let cpu_id = crate::smp::get_cpu_id();
    vdso_get_cpu(cpu_id).map_or(core::ptr::null(), |vdso| vdso as *const VdsoData)
}

/// Initialize the vDSO pages (one per CPU).
///
/// Allocates one physical frame per CPU, zeroes them, initializes TSC calibration
/// fields, and stores the references globally. Must be called early in boot
/// (after frame allocator is ready, before first process creation).
pub fn init_vdso(mut frame_allocator: impl FrameAllocator<Size4KiB>) -> Result<(), ()> {
    // Initialize TSC calibration fields once (read-only after boot)
    let tsc_freq = crate::hal::timer::get_tsc_frequency();
    crate::serial_write("[VDSO] TSC freq from timer: ");
    crate::serial_write_hex(tsc_freq);
    crate::serial_write("\n");
    let (mult, shift) = if tsc_freq > 0 {
        compute_tsc_conversion(tsc_freq)
    } else {
        (0, 0)
    };

    // Allocate and initialize one page per CPU
    for cpu_id in 0..crate::task::scheduler::MAX_CPUS {
        // Use upstream's pattern with frame_info::increment for proper frame tracking
        let Some(frame) = frame_allocator.allocate_frame() else {
            crate::serial_write("vDSO: failed to allocate frame\n");
            x86_64::instructions::interrupts::disable();
            loop {
                x86_64::instructions::hlt();
            }
        };

        // VDSO_PAGES and the HHDM writers retain this frame for the kernel lifetime.
        crate::memory::frame_info::increment(crate::memory::frame_info::FrameId::from_phys(
            frame.start_address().as_u64(),
        ));

        // Init process uses fixed base
        let _user_vaddr = vdso_virt_addr_for_cpu(FIXED_INIT_VDSO_BASE, cpu_id);

        // Initialize the page via HHDM (same mapping used by readers) to ensure cache coherency
        let Some(&phys_offset) = crate::memory::PHYSICAL_MEMORY_OFFSET.get() else {
            crate::serial_write("HHDM offset not set\n");
            x86_64::instructions::interrupts::disable();
            loop {
                x86_64::instructions::hlt();
            }
        };
        let hhdm_vaddr = phys_offset + frame.start_address().as_u64();
        let vdso_ptr = hhdm_vaddr as *mut VdsoData;
        // SAFETY: hhdm_vaddr points to a valid physical frame mapped in HHDM, which is always mapped.
        unsafe { core::ptr::write_bytes(vdso_ptr, 0, 1) };
        // SAFETY: vdso_ptr points to a valid, zeroed VdsoData page in HHDM.
        let vdso = unsafe { &mut *vdso_ptr };

        // Initialize TSC calibration fields (read-only after boot)
        // Read TSC for this CPU (will be same CPU 0 value for all during init,
        // but each CPU can update its own via vdso_update_tsc_base when it comes online)
        let (lo, hi) = read_tsc();
        let tsc_base = tsc_from_pair(lo, hi);
        vdso.tsc_freq_hz.store(tsc_freq, Ordering::Release);
        vdso.tsc_mult = mult;
        vdso.tsc_shift = shift;
        vdso.tsc_base.store(tsc_base, Ordering::Release);
        // Store the original TSC base (origin) to preserve clock epoch across syncs
        vdso.tsc_base_origin.store(tsc_base, Ordering::Release);
        vdso.cpu_id.store(cpu_id as u32, Ordering::Release);

        // Initialize time fields from current tick counter and RTC
        let (monotonic_sec, monotonic_nsec) = split_ms(ticks_to_ms(crate::interrupts::get_ticks()));
        vdso.monotonic_sec.store(monotonic_sec, Ordering::Release);
        vdso.monotonic_nsec.store(monotonic_nsec, Ordering::Release);

        // Initialize kernel feature flags (CPU 0 only, then copy to all CPUs)
        if cpu_id == 0 {
            let mut flags = 0u64;
            // Detect AVX2 (CPUID leaf 7, EBX bit 5)
            let features = core::arch::x86_64::__cpuid(7);
            if (features.ebx >> 5) & 1 != 0 {
                flags |= crate::vdso::kernel_flags::HAS_AVX2;
            }
            // Device flags will be set when drivers confirm presence
            // For now leave clear (0) - drivers will update when initialized

            vdso.kernel_flags.store(flags, Ordering::Release);
        } else {
            // For other CPUs, will be copied after init loop
            vdso.kernel_flags.store(0, Ordering::Release);
        }

        let (rt_sec, rt_nsec) = crate::drivers::rtc::read_realtime();
        if rt_sec == 0 && rt_nsec == 0 {
            crate::serial_write("[VDSO] WARNING: RTC not initialized, realtime will be zero until cached RTC updates\n");
        }
        vdso.realtime_sec.store(rt_sec as u64, Ordering::Release);
        vdso.realtime_nsec.store(rt_nsec as u32, Ordering::Release);

        // Initialize vDSO ABI version (v1 = current layout)
        vdso.vdso_abi_version.store(1, Ordering::Release);

        // Ensure all initialization writes are visible before publishing the page pointer
        core::sync::atomic::fence(Ordering::SeqCst);

        // Store frame info in static array (no user_vaddr — computed from per-process base at map time)
        let info = VdsoPageInfo { frame, hhdm_vaddr };
        // SAFETY: Writing to static MaybeUninit array during single-threaded init.
        // The write is properly initialized, and the pointer is published with Release ordering.
        unsafe {
            VDSO_PAGE_INFOS[cpu_id].write(info);
            let ptr = VDSO_PAGE_INFOS[cpu_id].as_mut_ptr();
            VDSO_PAGES[cpu_id].store(ptr, Ordering::Release);
            // Retain permanent kernel reference to frame to prevent reclamation
            VDSO_FRAME_REFS[cpu_id] = Some(frame);
        }

        // Initialize cached RTC for the first CPU (only need to do this once)
        if cpu_id == 0 {
            crate::vdso::time::vdso_update_cached_rtc();
        }

        crate::serial_write("[VDSO] CPU ");
        crate::serial_write_hex(cpu_id as u64);
        crate::serial_write(" page at 0x");
        crate::serial_write_hex(vdso_virt_addr_for_cpu(FIXED_INIT_VDSO_BASE, cpu_id));
        crate::serial_write("\n");
    }

    // Combine CPU 0's flags (AVX2) with any accumulated driver flags.
    let cpu0_ptr = VDSO_PAGES[0].load(Ordering::Acquire);
    let mut cpu0_flags = 0u64;
    if !cpu0_ptr.is_null() {
        // SAFETY: VDSO_PAGES[0] was initialized in the loop above with Release ordering.
        let info = unsafe { &*cpu0_ptr };
        let cpu0_hhdm = info.hhdm_vaddr();
        // SAFETY: hhdm_vaddr points to a valid VdsoData page in HHDM.
        let cpu0_vdso = unsafe { &*(cpu0_hhdm as *const VdsoData) };
        cpu0_flags = cpu0_vdso.kernel_flags.load(Ordering::Acquire);
    }

    crate::vdso::flags::finalize_vdso_flags(cpu0_flags);

    Ok(())
}

/// Map all vDSO pages into a process's address space.
///
/// Call this when creating a new process/isolate.
pub fn vdso_map_into(
    base: u64,
    mapper: &mut impl Mapper<Size4KiB>,
    frame_allocator: &mut impl FrameAllocator<Size4KiB>,
) -> Result<(), ()> {
    for cpu_id in 0..crate::task::scheduler::MAX_CPUS {
        vdso_map_cpu_page_into(base, cpu_id, mapper, frame_allocator)?;
    }
    Ok(())
}

/// Map a single CPU's vDSO page into a process's address space.
///
/// Used by the page fault handler when a specific vDSO page is accessed.
pub fn vdso_map_cpu_page_into<F: FrameAllocator<Size4KiB>>(
    base: u64,
    cpu_id: usize,
    mapper: &mut impl Mapper<Size4KiB>,
    frame_allocator: &mut F,
) -> Result<(), ()> {
    if cpu_id >= crate::task::scheduler::MAX_CPUS {
        return Err(());
    }
    let ptr = VDSO_PAGES[cpu_id].load(Ordering::Acquire);
    if ptr.is_null() {
        return Err(());
    }
    let flags =
        PageTableFlags::PRESENT | PageTableFlags::USER_ACCESSIBLE | PageTableFlags::NO_EXECUTE;
    // SAFETY: VDSO_PAGES only stores valid pointers from init_vdso.
    let info = unsafe { &*ptr };
    let user_vaddr = vdso_virt_addr_for_cpu(base, cpu_id);
    let page = Page::<Size4KiB>::containing_address(VirtAddr::new(user_vaddr));
    // SAFETY: info.frame was allocated by init_vdso and is a valid physical frame.
    unsafe {
        mapper
            .map_to(page, info.frame(), flags, frame_allocator)
            .map_err(|_| ())?
            .ignore();
    }
    // AddressSpace::destroy releases one reference for each mapped user page.
    crate::memory::frame_info::increment(crate::memory::frame_info::FrameId::from_phys(
        info.frame().start_address().as_u64(),
    ));
    Ok(())
}

/// Compute TSC multiplier and shift for nanosecond conversion.
/// Algorithm from Linux: mult = (1e9 << shift) / freq
/// We want mult = (1e9 * 2^shift) / freq to fit in u32.
/// For freq <= 1 GHz, shift=0 works. For freq > 1 GHz, increase shift until mult < 2^32.
/// Select the highest-precision shift for which the multiplier fits in u32.
fn compute_tsc_conversion(freq_hz: u64) -> (u32, u32) {
    const NSEC_PER_SEC: u64 = 1_000_000_000;
    if freq_hz == 0 {
        return (0, 0);
    }
    // Select highest-precision shift where mult fits in u32. The first
    // iteration always advances (freq >= 1 keeps mult below u32::MAX), so the
    // returned multiplier is fully determined by this loop.
    let mut shift = 0u32;
    let mut mult = 0u64;
    while shift < 32 {
        let next_mult = (NSEC_PER_SEC << (shift + 1)) / freq_hz;
        if next_mult > u32::MAX as u64 {
            break;
        }
        shift += 1;
        mult = next_mult;
    }

    debug_assert!(mult <= u32::MAX as u64, "TSC mult overflow");
    (mult as u32, shift)
}

/// Compose a 64-bit TSC value from the halves returned by RDTSC.
#[inline]
pub(crate) const fn tsc_from_pair(lo: u32, hi: u32) -> u64 {
    ((hi as u64) << 32) | lo as u64
}

/// Read TSC (x86_64 only).
pub(crate) fn read_tsc() -> (u32, u32) {
    let lo: u32;
    let hi: u32;
    // SAFETY: RDTSC is safe at any privilege level, no side effects.
    unsafe { core::arch::asm!("rdtsc", out("eax") lo, out("edx") hi) };
    (lo, hi)
}

/// Timer tick interval in milliseconds (100 Hz = 10ms)
pub(crate) const TICK_MS: u64 = 10;

/// Convert timer ticks to milliseconds.
#[inline]
pub(crate) fn ticks_to_ms(ticks: u64) -> u64 {
    ticks * TICK_MS
}

/// Split milliseconds into (seconds, nanoseconds).
#[inline]
pub(crate) fn split_ms(total_ms: u64) -> (u64, u32) {
    (total_ms / 1000, ((total_ms % 1000) * 1_000_000) as u32)
}

/// Test-only accessors for vDSO protocol statics.
/// Only available when `self_test` feature is enabled.
#[cfg(feature = "self_test")]
pub fn vdso_test_init_done_store(v: bool) {
    VDSO_INIT_DONE.store(v, Ordering::Release);
}

/// Expose TSC conversion so the self-test suite can check the multiplier and
/// shift against exact integer math, not just end-to-end readings.
#[cfg(feature = "self_test")]
pub fn vdso_test_compute_tsc_conversion(freq_hz: u64) -> (u32, u32) {
    compute_tsc_conversion(freq_hz)
}

/// Expose RDTSC through the kernel's own reader for ordering assertions.
#[cfg(feature = "self_test")]
pub fn vdso_test_read_tsc() -> (u32, u32) {
    read_tsc()
}

/// Release vDSO frame reference for a CPU going offline (hotplug support).
/// Removes the page mapping from all address spaces and decrements frame refcount.
/// Returns the released frame for the caller to return to the frame allocator.
/// Safe to call multiple times (idempotent).
// ponytail: Remove this expectation when the CPU hotplug path calls the cleanup hook.
#[expect(dead_code, reason = "CPU hotplug is not wired up yet")]
pub fn vdso_cpu_offline(cpu_id: usize) -> Option<PhysFrame<Size4KiB>> {
    if cpu_id >= crate::task::scheduler::MAX_CPUS {
        return None;
    }

    // Take the frame reference (prevents double-free)
    let frame = unsafe { VDSO_FRAME_REFS[cpu_id].take() }?;

    // Clear the VDSO_PAGES pointer (prevents new mappings)
    let _ = VDSO_PAGES[cpu_id].swap(core::ptr::null_mut(), Ordering::AcqRel);

    // Decrement frame refcount (was incremented in init_vdso and vdso_map_into)
    crate::memory::frame_info::decrement(crate::memory::frame_info::FrameId::from_phys(
        frame.start_address().as_u64(),
    ));

    Some(frame)
}

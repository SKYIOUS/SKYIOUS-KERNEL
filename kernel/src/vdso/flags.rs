//! vDSO kernel feature flags management.

use core::sync::atomic::{AtomicU64, Ordering};

/// Kernel feature flags for CLOCK_SKYIOUS_KERNEL_FLAGS (103).
/// Bitfield exposed via vDSO for userspace feature detection.
pub mod kernel_flags {
    pub const HAS_AVX2: u64 = 1 << 0; // CPUID leaf 7 EBX bit 5
                                      // ponytail: HAS_NVME - exposed to userspace via CLOCK_SKYIOUS_KERNEL_FLAGS (103)
    pub const HAS_NVME: u64 = 1 << 1; // NVMe controller present
                                      // ponytail: HAS_XHCI - exposed to userspace via CLOCK_SKYIOUS_KERNEL_FLAGS (103)
    pub const HAS_XHCI: u64 = 1 << 2; // xHCI USB controller present
                                      // ponytail: HAS_VIRTIO_GPU - exposed to userspace via CLOCK_SKYIOUS_KERNEL_FLAGS (103)
    pub const HAS_VIRTIO_GPU: u64 = 1 << 3; // VirtIO GPU present
                                            // Bits 4-15 reserved for net stack version and FS features
}

/// Accumulated kernel feature flags from drivers (PCI, etc.) that need to be
/// applied to vDSO pages. Drivers may call vdso_set_kernel_flag before vDSO
/// is initialized; those flags are stored here and applied in init_vdso().
static PENDING_VDSO_FLAGS: AtomicU64 = AtomicU64::new(0);

/// Accumulate a kernel feature flag for later application by init_vdso().
/// Must be called before init_vdso() completes (single-threaded boot context).
/// Uses Release ordering to pair with init_vdso()'s Acquire swap.
pub fn vdso_accumulate_preinit_flag(flag: u64) {
    PENDING_VDSO_FLAGS.fetch_or(flag, Ordering::Release);
}

/// Apply a kernel feature flag to all initialized vDSO pages.
/// Must be called after init_vdso() completes. Safe to call from any context
/// (driver init, workqueues, IRQ). Iterates online CPUs and applies flags atomically
/// via fetch_or on each page's kernel_flags.
/// If called before init_vdso() completes, accumulates the flag into PENDING_VDSO_FLAGS
/// to be applied when init completes.
pub fn vdso_apply_kernel_flag(flag: u64) {
    if !crate::vdso::page::VDSO_INIT_DONE.load(Ordering::Acquire) {
        // Before init: accumulate into PENDING_VDSO_FLAGS for later application
        PENDING_VDSO_FLAGS.fetch_or(flag, Ordering::Release);
        return;
    }
    let mut cpu_array = [0usize; crate::task::scheduler::MAX_CPUS];
    let cpu_count = crate::task::scheduler::online_cpu_ids_into(&mut cpu_array);
    crate::vdso::page::vdso_for_each_online_cpu(&cpu_array[..cpu_count], |_, vdso| {
        vdso.kernel_flags.fetch_or(flag, Ordering::Release);
    });
}

/// Finalize vDSO flags: mark init done, drain pending flags, and apply combined flags.
/// Called at the end of init_vdso(). Separates flag protocol from page allocation.
pub fn finalize_vdso_flags(cpu0_flags: u64) {
    // Single-threaded early boot: no race on INIT_DONE.
    // Just store true and drain pending flags atomically.
    crate::vdso::page::VDSO_INIT_DONE.store(true, Ordering::Release);
    let final_flags = cpu0_flags | PENDING_VDSO_FLAGS.swap(0, Ordering::Acquire);
    if final_flags != 0 {
        vdso_apply_kernel_flag(final_flags);
    }
}

/// Drain any pending flags and apply them to all CPU pages.
/// Can be called after init_vdso() to apply flags accumulated after init (e.g., from PCI enumeration).
#[cfg(target_arch = "x86_64")]
pub fn vdso_apply_pending_flags() {
    let pending = PENDING_VDSO_FLAGS.swap(0, Ordering::Acquire);
    if pending != 0 {
        vdso_apply_kernel_flag(pending);
    }
}

/// Test-only accessors for vDSO protocol statics.
/// Only available when `self_test` feature is enabled.
#[cfg(feature = "self_test")]
#[allow(dead_code)]
pub fn vdso_test_pending_flags_store(v: u64) {
    PENDING_VDSO_FLAGS.store(v, Ordering::Release);
}
#[cfg(feature = "self_test")]
#[allow(dead_code)]
pub fn vdso_test_pending_flags_swap(v: u64) -> u64 {
    PENDING_VDSO_FLAGS.swap(v, Ordering::Acquire)
}
#[cfg(feature = "self_test")]
#[allow(dead_code)]
pub fn vdso_test_pending_flags_load() -> u64 {
    PENDING_VDSO_FLAGS.load(Ordering::Acquire)
}

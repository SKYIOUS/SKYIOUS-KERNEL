//! vDSO kernel feature flags management.

use super::page::{vdso_get_cpu, VDSO_INIT_DONE};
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

/// Driver flags queued while vDSO pages are being initialized.
static PENDING_VDSO_FLAGS: AtomicU64 = AtomicU64::new(0);

/// Record a driver flag before or after vDSO initialization.
pub fn vdso_accumulate_preinit_flag(flag: u64) {
    vdso_apply_kernel_flag(flag);
}

/// Apply a kernel feature flag to all initialized vDSO pages.
/// Calls before initialization queue the flag. Safe in IRQ context.
pub fn vdso_apply_kernel_flag(flag: u64) {
    let flag = if VDSO_INIT_DONE.load(Ordering::Acquire) {
        flag
    } else {
        // Order the enqueue and recheck against the finalizer's ready store and
        // drain. If the enqueue missed that drain, the recheck must see ready.
        PENDING_VDSO_FLAGS.fetch_or(flag, Ordering::SeqCst);
        if !VDSO_INIT_DONE.load(Ordering::SeqCst) {
            return;
        }
        PENDING_VDSO_FLAGS.swap(0, Ordering::SeqCst)
    };
    if flag != 0 {
        for cpu_id in 0..crate::task::scheduler::MAX_CPUS {
            if let Some(vdso) = vdso_get_cpu(cpu_id) {
                vdso.kernel_flags.fetch_or(flag, Ordering::Release);
            }
        }
    }
}

/// Finalize vDSO flags: mark init done, drain pending flags, and apply combined flags.
/// Called at the end of init_vdso(). Separates flag protocol from page allocation.
pub fn finalize_vdso_flags(cpu0_flags: u64) {
    VDSO_INIT_DONE.store(true, Ordering::SeqCst);
    vdso_apply_kernel_flag(cpu0_flags | PENDING_VDSO_FLAGS.swap(0, Ordering::SeqCst));
}

/// Inspect flags queued during the selftest.
#[cfg(feature = "self_test")]
pub fn vdso_test_pending_flags_load() -> u64 {
    PENDING_VDSO_FLAGS.load(Ordering::Acquire)
}

//! vDSO (Virtual Dynamic Shared Object) — Kernel data page mapped into userspace.
//!
//! Provides lock-free access to time, PID, and CPU ID without syscalls.
//! Updated by kernel on timer ticks and context switches; read by userspace via seqlock.
//!
//! Per-CPU pages: each CPU has its own vDSO page at base + cpu_id * 4096
//! to eliminate cache-line false sharing on timer tick updates.
//! Base is per-process: fixed for init, randomized (ASLR) for execve'd processes.

#![cfg(target_arch = "x86_64")]

mod data;
mod flags;
mod page;
mod seqlock;
mod sync;
mod time;

// Test-only items (only available with self_test feature)
#[cfg(feature = "self_test")]
pub use flags::{finalize_vdso_flags, vdso_test_pending_flags_load};
#[cfg(feature = "self_test")]
pub use page::{vdso_test_compute_tsc_conversion, vdso_test_init_done_store, vdso_test_read_tsc};
#[cfg(feature = "self_test")]
pub use seqlock::{seqlock_read, seqlock_read_irq_safe, seqlock_write};
#[cfg(feature = "self_test")]
pub use time::{
    get_cached_rtc, get_cached_rtc_irq_safe, read_tsc_base_seqlock, vdso_test_cached_rtc_seq,
};

pub use data::VdsoData;

#[allow(unused_imports)]
pub use flags::{kernel_flags, vdso_accumulate_preinit_flag, vdso_apply_kernel_flag};

#[allow(unused_imports)]
pub use page::{
    init_vdso, vdso_cpu_offline, vdso_get_cpu, vdso_map_cpu_page_into, vdso_map_into, vdso_page,
    vdso_virt_addr_for_cpu, FIXED_INIT_VDSO_BASE, VDSO_PAGES,
    VDSO_ASLR_MIN, VDSO_ASLR_MAX, VDSO_ASLR_BASE_MIN, VDSO_ASLR_BASE_MAX, VDSO_TOTAL_SIZE,
    random_vdso_base,
};

#[allow(unused_imports)]
pub use sync::{
    vdso_check_tsc_drift, vdso_ipi_update_tsc_base, vdso_sync_tsc_across_cpus,
    vdso_update_my_tsc_base, vdso_update_pid_cpu, vdso_update_process_info,
    vdso_update_thread_cputime, vdso_update_time, vdso_update_tsc_base,
};

#[cfg(feature = "self_test")]
pub(crate) use page::{split_ms, ticks_to_ms, tsc_from_pair};
#[cfg(feature = "self_test")]
pub(crate) use sync::{drift_from_samples, TEST_DRIFT_THRESHOLD_NS};
#[cfg(feature = "self_test")]
pub(crate) use time::{coarse_10ms, tsc_delta_ns};

#[cfg(feature = "self_test")]
pub use time::seqlock_read_pid_cpu;
#[cfg(feature = "self_test")]
pub use time::seqlock_read_time;
#[allow(unused_imports)]
pub use time::{clock_id, seqlock_read_pid_cpu_pair, vdso_read_tsc_time, vdso_update_cached_rtc};
// seqlock functions are used internally by vdso submodules
// (not re-exported as they're internal implementation details)

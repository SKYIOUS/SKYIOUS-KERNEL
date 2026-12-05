//! vDSO (Virtual Dynamic Shared Object) — Kernel data page mapped into userspace.
//!
//! Provides lock-free access to time, PID, and CPU ID without syscalls.
//! Updated by kernel on timer ticks and context switches; read by userspace via seqlock.
//!
//! Per-CPU pages: each CPU has its own vDSO page at VDSO_BASE + cpu_id * 4096
//! to eliminate cache-line false sharing on timer tick updates.

#![cfg(target_arch = "x86_64")]

mod data;
mod flags;
mod page;
mod seqlock;
mod sync;
mod time;

// Test-only items (only available with self_test feature)
#[cfg(feature = "self_test")]
pub use flags::{
    vdso_test_pending_flags_load, vdso_test_pending_flags_store, vdso_test_pending_flags_swap,
};
#[cfg(feature = "self_test")]
pub use page::vdso_test_init_done_store;
#[cfg(feature = "self_test")]
pub use time::{get_cached_rtc, test_realtime_sample_base};

pub use data::VdsoData;

#[allow(unused_imports)]
pub use flags::{
    kernel_flags, vdso_accumulate_preinit_flag, vdso_apply_kernel_flag, vdso_apply_pending_flags,
};

#[allow(unused_imports)]
pub use page::{
    init_vdso, vdso_get_cpu, vdso_map_cpu_page_into, vdso_map_into, vdso_page,
    vdso_virt_addr_for_cpu, VDSO_BASE, VDSO_PAGES,
};

#[allow(unused_imports)]
pub use sync::{
    vdso_check_tsc_drift, vdso_ipi_update_tsc_base, vdso_sync_tsc_across_cpus, vdso_update_pid_cpu,
    vdso_update_process_info, vdso_update_thread_cputime, vdso_update_time, vdso_update_tsc_base,
};

#[allow(unused_imports)]
pub use time::{
    clock_id, seqlock_read_pid_cpu, seqlock_read_pid_cpu_pair, seqlock_read_time,
    vdso_read_tsc_time, vdso_update_cached_rtc,
};
// seqlock functions are used internally by vdso submodules
// (not re-exported as they're internal implementation details)

//! vDSO (Virtual Dynamic Shared Object) — Kernel data page mapped into userspace.
//!
//! Provides lock-free access to time, PID, and CPU ID without syscalls.
//! Updated by kernel on timer ticks and context switches; read by userspace via seqlock.
//!
//! Per-CPU pages: each CPU has its own vDSO page at VDSO_BASE + cpu_id * 4096
//! to eliminate cache-line false sharing on timer tick updates.

#![cfg(target_arch = "x86_64")]

mod data;
mod page;
mod time;
mod sync;
mod flags;
mod seqlock;

// Test-only items (only available with self_test feature)
#[cfg(feature = "self_test")]
pub use page::vdso_test_init_done_store;
#[cfg(feature = "self_test")]
pub use flags::{
    vdso_test_pending_flags_store, vdso_test_pending_flags_swap, vdso_test_pending_flags_load,
};
#[cfg(feature = "self_test")]
pub use time::test_realtime_sample_base;

pub use data::VdsoData;
pub use page::{
    vdso_get_cpu, vdso_page, vdso_virt_addr_for_cpu, VDSO_PAGES,
    VDSO_BASE, init_vdso, vdso_map_into, vdso_map_cpu_page_into,
};
pub use time::{
    clock_id, vdso_read_tsc_time, vdso_update_cached_rtc, get_cached_rtc,
    seqlock_read_time, seqlock_read_pid_cpu, seqlock_read_pid_cpu_pair,
};
pub use sync::{
    vdso_update_time, vdso_update_pid_cpu, vdso_update_thread_cputime, vdso_update_process_info,
    vdso_update_tsc_base, vdso_ipi_update_tsc_base,
    vdso_sync_tsc_across_cpus, vdso_check_tsc_drift,
};
pub use flags::{
    kernel_flags, vdso_accumulate_preinit_flag, vdso_apply_kernel_flag, vdso_apply_pending_flags,
};
// seqlock functions are used internally by vdso submodules
// (not re-exported as they're internal implementation details)
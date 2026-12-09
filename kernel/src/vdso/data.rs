//! vDSO data structure definition.

use core::sync::atomic::{AtomicU32, AtomicU64};

/// vDSO data structure — exactly one page (4096 bytes), cache-line aligned.
///
/// Layout (offsets verified by seqlock protocol):
///   0x000: seq (AtomicU64) — even = consistent, odd = updating (time fields)
///   0x008: monotonic_sec (AtomicU64)
///   0x010: monotonic_nsec (AtomicU32) + padding
///   0x018: realtime_sec (AtomicU64)
///   0x020: realtime_nsec (AtomicU32) + padding
///   0x028: tsc_freq_hz (AtomicU64)
///   0x030: tsc_mult (u32) + tsc_shift (u32)
///   0x038: tsc_base (AtomicU64)
///   0x040: tsc_base_origin (AtomicU64) — original TSC base at boot (preserved across syncs)
///   0x048: pid_cpu_seq (AtomicU64) — even = consistent, odd = updating (PID/CPU fields)
///   0x050: pid (AtomicU64)
///   0x058: cpu_id (AtomicU32) + padding
///   0x060: thread_cputime_ns (AtomicU64) — thread CPU time for CLOCK_SKYIOUS_THREAD_CPUTIME (100)
///   0x068: kernel_flags (AtomicU64) — kernel feature flags for CLOCK_SKYIOUS_KERNEL_FLAGS (103)
///   0x070: process_cgroup_id (AtomicU64) — cgroup ID for CLOCK_SKYIOUS_PROCESS_INFO (104)
///   0x078: process_namespace_flags (AtomicU64) — namespace flags for CLOCK_SKYIOUS_PROCESS_INFO (104)
///   0x080: process_cap_effective (AtomicU64) — effective capabilities for CLOCK_SKYIOUS_PROCESS_INFO (104)
///   0x088: tsc_sync_ack_count (AtomicU32) — TSC sync IPI acknowledgment count (Phase 2.3)
///   0x08C: tsc_sync_seq (AtomicU32) — TSC sync sequence number (Phase 2.3)
///   0x090: vdso_abi_version (AtomicU32) — vDSO ABI version (monotonic integer)
///   0x094-0xFFF: reserved (zero)
#[repr(C, align(4096))]
pub struct VdsoData {
    /// Seqlock for time fields (monotonic/realtime). Even = consistent, odd = updating.
    /// Protected by Release/Acquire ordering on seq increments.
    pub seq: AtomicU64,
    /// Monotonic time seconds (CLOCK_MONOTONIC). Updated at timer tick (100 Hz).
    pub monotonic_sec: AtomicU64,
    /// Monotonic time nanoseconds (CLOCK_MONOTONIC). Updated at timer tick.
    pub monotonic_nsec: AtomicU32,
    _pad1: [u32; 1],
    /// Realtime seconds (CLOCK_REALTIME). Updated at timer tick from cached RTC.
    pub realtime_sec: AtomicU64,
    /// Realtime nanoseconds (CLOCK_REALTIME). Updated at timer tick from cached RTC.
    pub realtime_nsec: AtomicU32,
    _pad2: [u32; 1],
    /// TSC frequency in Hz. Read-only after init (init_vdso).
    pub tsc_freq_hz: AtomicU64,
    /// TSC multiplier for ns conversion. Read-only after init (init_vdso).
    pub tsc_mult: u32,
    /// TSC shift for ns conversion. Read-only after init (init_vdso).
    pub tsc_shift: u32,
    /// Current TSC base for this CPU. Protected by pid_cpu_seq seqlock.
    pub tsc_base: AtomicU64,
    /// Original TSC base at boot. Preserved across syncs for CLOCK_SKYIOUS_BOOT_NS (102).
    pub tsc_base_origin: AtomicU64,
    /// Seqlock for PID/CPU/tsc_base fields. Even = consistent, odd = updating.
    pub pid_cpu_seq: AtomicU64,
    /// Current process ID. Protected by pid_cpu_seq. Updated at context switch.
    pub pid: AtomicU64,
    /// Current CPU ID. Protected by pid_cpu_seq. Updated at context switch.
    pub cpu_id: AtomicU32,
    _pad3: [u32; 1],
    /// Thread CPU time (ns) for CLOCK_SKYIOUS_THREAD_CPUTIME (100).
    /// Updated at context switch, read by userspace without seqlock (atomic u64).
    pub thread_cputime_ns: AtomicU64,
    /// Kernel feature flags for CLOCK_SKYIOUS_KERNEL_FLAGS (103).
    /// Read-only after init, bitfield of kernel capabilities.
    pub kernel_flags: AtomicU64,
    /// Process cgroup ID for CLOCK_SKYIOUS_PROCESS_INFO (104).
    pub process_cgroup_id: AtomicU64,
    /// Process namespace flags for CLOCK_SKYIOUS_PROCESS_INFO (104).
    pub process_namespace_flags: AtomicU64,
    /// Process effective capabilities for CLOCK_SKYIOUS_PROCESS_INFO (104).
    pub process_cap_effective: AtomicU64,
    /// TSC sync IPI acknowledgment counter for Phase 2.3.
    /// Incremented by each CPU after updating its TSC base.
    pub tsc_sync_ack_count: AtomicU32,
    /// TSC sync sequence number for Phase 2.3.
    /// Incremented by coordinator (CPU 0) before each sync.
    pub tsc_sync_seq: AtomicU32,
    /// vDSO ABI version — monotonic integer (v1, v2, v3...).
    /// Incremented ONLY on incompatible layout/semantic changes.
    /// Userspace reads at startup; mismatch -> syscall-only fallback.
    pub vdso_abi_version: AtomicU32,
    _reserved: [u64; 493], // Fill to 4096 bytes exactly (493 * 8 = 3944, 128 bytes header = 4072, padding = 24)
}

// Userspace ABI: field offsets are part of the published vDSO contract
// (docs/interfaces/vdso.md). They must never move silently.
const _: () = {
    assert!(core::mem::size_of::<VdsoData>() == 4096);
    assert!(core::mem::align_of::<VdsoData>() == 4096);
    assert!(core::mem::offset_of!(VdsoData, seq) == 0x000);
    assert!(core::mem::offset_of!(VdsoData, monotonic_sec) == 0x008);
    assert!(core::mem::offset_of!(VdsoData, monotonic_nsec) == 0x010);
    assert!(core::mem::offset_of!(VdsoData, realtime_sec) == 0x018);
    assert!(core::mem::offset_of!(VdsoData, realtime_nsec) == 0x020);
    assert!(core::mem::offset_of!(VdsoData, tsc_freq_hz) == 0x028);
    assert!(core::mem::offset_of!(VdsoData, tsc_mult) == 0x030);
    assert!(core::mem::offset_of!(VdsoData, tsc_shift) == 0x034);
    assert!(core::mem::offset_of!(VdsoData, tsc_base) == 0x038);
    assert!(core::mem::offset_of!(VdsoData, tsc_base_origin) == 0x040);
    assert!(core::mem::offset_of!(VdsoData, pid_cpu_seq) == 0x048);
    assert!(core::mem::offset_of!(VdsoData, pid) == 0x050);
    assert!(core::mem::offset_of!(VdsoData, cpu_id) == 0x058);
    assert!(core::mem::offset_of!(VdsoData, thread_cputime_ns) == 0x060);
    assert!(core::mem::offset_of!(VdsoData, kernel_flags) == 0x068);
    assert!(core::mem::offset_of!(VdsoData, process_cgroup_id) == 0x070);
    assert!(core::mem::offset_of!(VdsoData, process_namespace_flags) == 0x078);
    assert!(core::mem::offset_of!(VdsoData, process_cap_effective) == 0x080);
    assert!(core::mem::offset_of!(VdsoData, tsc_sync_ack_count) == 0x088);
    assert!(core::mem::offset_of!(VdsoData, tsc_sync_seq) == 0x08C);
    assert!(core::mem::offset_of!(VdsoData, vdso_abi_version) == 0x090);
};

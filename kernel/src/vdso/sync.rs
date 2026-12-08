//! vDSO synchronization: PID/CPU updates, TSC sync across CPUs, drift checking.

use core::sync::atomic::{AtomicU64, Ordering};

use crate::vdso::data::VdsoData;
use crate::vdso::seqlock::seqlock_write;

/// TSC drift warning threshold in nanoseconds.
/// Default: 1000ns (1µs) for CI/virtualized environments.
/// Production bare-metal target: 100ns. Override at compile time via `--cfg drift_threshold=XXX`.
#[cfg(not(feature = "strict_drift"))]
const DRIFT_THRESHOLD_NS: u64 = 1000;
#[cfg(feature = "strict_drift")]
const DRIFT_THRESHOLD_NS: u64 = 100;

#[cfg(feature = "self_test")]
pub(crate) const TEST_DRIFT_THRESHOLD_NS: u64 = DRIFT_THRESHOLD_NS;

/// Execute a seqlock write on a CPU's vDSO page for the given seqlock field.
/// Shared logic for time seqlock (vdso.seq) and pid/cpu seqlock (vdso.pid_cpu_seq).
/// Safe for IRQ context (no allocation, no blocking).
#[inline]
fn vdso_seqlock_write<F>(cpu_id: usize, get_seq: impl FnOnce(&VdsoData) -> &AtomicU64, f: F)
where
    F: FnOnce(&VdsoData),
{
    let ptr = crate::vdso::page::VDSO_PAGES[cpu_id].load(Ordering::Acquire);
    if ptr.is_null() {
        return;
    }
    // SAFETY: VDSO_PAGES only stores valid pointers from init_vdso with Release ordering.
    let info = unsafe { &*ptr };
    let hhdm_vaddr = info.hhdm_vaddr();
    // SAFETY: hhdm_vaddr points to a valid VdsoData page in HHDM.
    let vdso = unsafe { &*(hhdm_vaddr as *const VdsoData) };
    let seq = get_seq(vdso);
    seqlock_write(seq, || f(vdso));
}

/// Update vDSO time fields for the current CPU (called from timer interrupt, 100 Hz).
///
/// Uses seqlock: odd seq = writing, even seq = consistent.
/// Fields updated: monotonic_sec, monotonic_nsec, realtime_sec, realtime_nsec.
pub fn vdso_update_time() {
    let (monotonic_sec, monotonic_nsec) = crate::vdso::page::split_ms(
        crate::vdso::page::ticks_to_ms(crate::interrupts::get_ticks()),
    );

    // Use IRQ-safe version (no spin loop) since this runs in timer interrupt.
    // Accepts at most ~1ms staleness (writer critical section duration).
    let (rt_sec, rt_nsec) = crate::vdso::time::get_cached_rtc_irq_safe();

    let cpu_id = crate::smp::get_cpu_id();
    vdso_seqlock_write(
        cpu_id,
        |vdso| &vdso.seq,
        |vdso| {
            vdso.monotonic_sec.store(monotonic_sec, Ordering::Release);
            vdso.monotonic_nsec.store(monotonic_nsec, Ordering::Release);
            vdso.realtime_sec.store(rt_sec, Ordering::Release);
            vdso.realtime_nsec.store(rt_nsec, Ordering::Release);
        },
    );
}

/// Update vDSO PID and CPU ID for a specific CPU (called from context switch).
pub fn vdso_update_pid_cpu(pid: u64, cpu_id: u32) {
    let cpu_idx = cpu_id as usize;
    if cpu_idx >= crate::task::scheduler::MAX_CPUS {
        return;
    }

    vdso_seqlock_write(
        cpu_idx,
        |vdso| &vdso.pid_cpu_seq,
        |vdso| {
            vdso.pid.store(pid, Ordering::Release);
            vdso.cpu_id.store(cpu_id, Ordering::Release);
        },
    );
}

/// Update thread CPU time in the vDSO page for the current CPU.
/// Called from context switch to expose thread CPU time via CLOCK_SKYIOUS_THREAD_CPUTIME (100).
/// No seqlock needed — single AtomicU64 write is atomic on x86_64.
pub fn vdso_update_thread_cputime(cpu_id: u32, ns: u64) {
    let cpu_idx = cpu_id as usize;
    if cpu_idx >= crate::task::scheduler::MAX_CPUS {
        return;
    }

    if let Some(vdso) = crate::vdso::page::vdso_get_cpu(cpu_idx) {
        vdso.thread_cputime_ns.store(ns, Ordering::Release);
    }
}

/// Update process info in the vDSO page for the current CPU.
/// Called from fork/clone/execve to expose process info via CLOCK_SKYIOUS_PROCESS_INFO (104).
/// No seqlock needed — single AtomicU64 writes are atomic on x86_64.
/// Pass None for cgroup_id to skip updating it (e.g., in IRQ context where lock is unavailable).
pub fn vdso_update_process_info(
    cpu_id: u32,
    cgroup_id: Option<u64>,
    namespace_flags: u64,
    cap_effective: u64,
) {
    let cpu_idx = cpu_id as usize;
    if cpu_idx >= crate::task::scheduler::MAX_CPUS {
        return;
    }

    if let Some(vdso) = crate::vdso::page::vdso_get_cpu(cpu_idx) {
        if let Some(cg_id) = cgroup_id {
            vdso.process_cgroup_id.store(cg_id, Ordering::Release);
        }
        vdso.process_namespace_flags
            .store(namespace_flags, Ordering::Release);
        vdso.process_cap_effective
            .store(cap_effective, Ordering::Release);
    }
}

/// Update TSC base for a specific CPU (called when CPU comes online).
/// This should be called from AP bringup code after the CPU is fully online.
/// Uses pid_cpu_seq seqlock to protect tsc_base for consistency with other fields.
pub fn vdso_update_tsc_base(cpu_id: u32) {
    let cpu_idx = cpu_id as usize;
    if cpu_idx >= crate::task::scheduler::MAX_CPUS {
        return;
    }

    vdso_seqlock_write(
        cpu_idx,
        |vdso| &vdso.pid_cpu_seq,
        |vdso| {
            let (lo, hi) = crate::vdso::page::read_tsc();
            let tsc_base = crate::vdso::page::tsc_from_pair(lo, hi);
            vdso.tsc_base.store(tsc_base, Ordering::Release);
        },
    );
}

/// Update the current CPU's TSC base with a fresh TSC reading.
/// Called from timer interrupt or IPI handler on each CPU.
pub fn vdso_update_my_tsc_base() {
    let cpu_id = crate::smp::get_cpu_id() as u32;
    vdso_update_tsc_base(cpu_id);
}

/// Extern "C" wrapper for SMP IPI broadcast to update TSC base on each CPU.
/// Called via smp_broadcast_func with kind=3 (function call).
/// Increments the TSC sync acknowledgment counter after updating.
#[no_mangle]
pub extern "C" fn vdso_ipi_update_tsc_base(_arg: u64) {
    vdso_update_my_tsc_base();

    let cpu_id = crate::smp::get_cpu_id();
    if let Some(vdso) = crate::vdso::page::vdso_get_cpu(cpu_id) {
        vdso.tsc_sync_ack_count.fetch_add(1, Ordering::Release);
    }
}

/// Synchronize TSC bases across all CPUs via IPI broadcast with acknowledgment.
/// Sends an IPI to all other CPUs to run vdso_ipi_update_tsc_base,
/// waits for all CPUs to acknowledge, then updates the current CPU's TSC base.
/// IRQ-safe: uses non-allocating CPU list capture.
pub fn vdso_sync_tsc_across_cpus() {
    let current_cpu = crate::smp::get_cpu_id();
    let mut cpu_array = [0usize; crate::task::scheduler::MAX_CPUS];
    let cpu_count = crate::task::scheduler::online_cpu_ids_into(&mut cpu_array);
    let online_cpus = &cpu_array[..cpu_count];

    // Reset acknowledgment counters on all online CPUs
    for &cpu_id in online_cpus {
        if let Some(vdso) = crate::vdso::page::vdso_get_cpu(cpu_id) {
            vdso.tsc_sync_ack_count.store(0, Ordering::Release);
        }
    }

    // Increment sync sequence number on current CPU
    if let Some(vdso) = crate::vdso::page::vdso_get_cpu(current_cpu) {
        vdso.tsc_sync_seq.fetch_add(1, Ordering::Release);
    }

    // Broadcast to all other CPUs to update their TSC bases
    // kind=3 is the function-call IPI kind (see smp_broadcast_func)
    crate::smp::smp_broadcast_func(3, vdso_ipi_update_tsc_base as *const () as u64);

    // Update our own TSC base
    vdso_update_my_tsc_base();

    // Increment our own ack count
    if let Some(vdso) = crate::vdso::page::vdso_get_cpu(current_cpu) {
        vdso.tsc_sync_ack_count.fetch_add(1, Ordering::Release);
    }

    // Wait for all online CPUs to acknowledge
    let expected_acks = online_cpus.len();
    // Timeout: 100ms (10 timer ticks at 100Hz). Uses tick counter for timeout.
    // This is more reliable than a fixed loop count across different CPU speeds.
    let deadline = crate::interrupts::get_ticks() + 10; // 10 ticks = 100ms at 100Hz
    loop {
        let mut ack_count = 0;
        for &cpu_id in online_cpus {
            if let Some(vdso) = crate::vdso::page::vdso_get_cpu(cpu_id) {
                if vdso.tsc_sync_ack_count.load(Ordering::Acquire) > 0 {
                    ack_count += 1;
                }
            }
        }
        if ack_count >= expected_acks {
            break;
        }
        // Check timeout
        if crate::interrupts::get_ticks() >= deadline {
            break;
        }
        core::hint::spin_loop();
    }

    // Timeout handling: if we exit the loop without all acks, log warning
    let mut final_ack_count = 0;
    for &cpu_id in online_cpus {
        if let Some(vdso) = crate::vdso::page::vdso_get_cpu(cpu_id) {
            if vdso.tsc_sync_ack_count.load(Ordering::Acquire) > 0 {
                final_ack_count += 1;
            }
        }
    }
    if final_ack_count < expected_acks {
        crate::serial_write("[TSC SYNC] WARNING: Timeout waiting for TSC sync acks! Got ");
        crate::serial_write_hex(final_ack_count as u64);
        crate::serial_write("/");
        crate::serial_write_hex(expected_acks as u64);
        crate::serial_write(" acks\n");
    }
}

/// Per-CPU drift evidence computed from one set of TSC base samples.
pub(crate) struct TscDriftReport {
    pub(crate) min_tsc: u64,
    pub(crate) max_tsc: u64,
    pub(crate) min_cpu: usize,
    pub(crate) max_cpu: usize,
    pub(crate) drift_ns: u64,
    pub(crate) exceeds_threshold: bool,
}

/// Compute TSC drift from already-sampled per-CPU bases.
///
/// Zero bases (CPU not synchronized) are ignored. Returns None unless at least
/// two CPUs have a usable base and the TSC frequency is known.
pub(crate) fn drift_from_samples(
    current_cpu: usize,
    current_tsc: u64,
    samples: &[(usize, u64)],
    tsc_freq: u64,
) -> Option<TscDriftReport> {
    let valid_count = samples.iter().filter(|(_, base)| *base != 0).count();
    if valid_count < 2 || tsc_freq == 0 {
        return None;
    }

    let mut min_tsc = current_tsc;
    let mut max_tsc = current_tsc;
    let mut min_cpu = current_cpu;
    let mut max_cpu = current_cpu;
    for &(cpu_id, base) in samples {
        if base == 0 {
            continue;
        }
        if base < min_tsc {
            min_tsc = base;
            min_cpu = cpu_id;
        }
        if base > max_tsc {
            max_tsc = base;
            max_cpu = cpu_id;
        }
    }

    let tsc_diff = max_tsc.wrapping_sub(min_tsc);
    let drift_ns = (tsc_diff as u128 * 1_000_000_000u128 / tsc_freq as u128) as u64;
    Some(TscDriftReport {
        min_tsc,
        max_tsc,
        min_cpu,
        max_cpu,
        drift_ns,
        exceeds_threshold: drift_ns > DRIFT_THRESHOLD_NS,
    })
}

/// Check TSC drift across all online CPUs.
/// Reads each CPU's tsc_base from its vDSO page under pid_cpu_seq seqlock,
/// converts to nanoseconds using the TSC frequency, and logs a warning if drift exceeds threshold.
pub fn vdso_check_tsc_drift() {
    // Read current CPU's TSC directly without mutating vDSO (avoids seqlock *write*
    // that vdso_update_my_tsc_base() would perform, which could conflict with context
    // switch also using pid_cpu_seq). Other CPUs' tsc_base are read via seqlock read.
    let current_cpu = crate::smp::get_cpu_id();
    let (lo, hi) = crate::vdso::page::read_tsc();
    let current_tsc = crate::vdso::page::tsc_from_pair(lo, hi);

    let mut cpu_array = [0usize; crate::task::scheduler::MAX_CPUS];
    let cpu_count = crate::task::scheduler::online_cpu_ids_into(&mut cpu_array);
    let online_cpus = &cpu_array[..cpu_count];

    let mut samples = [(0usize, 0u64); crate::task::scheduler::MAX_CPUS];
    let mut sample_count = 0usize;
    let mut tsc_freq = 0u64;
    for &cpu_id in online_cpus {
        if let Some(vdso) = crate::vdso::page::vdso_get_cpu(cpu_id) {
            if let Some(base) = crate::vdso::time::read_tsc_base_seqlock(vdso) {
                if base != 0 {
                    if tsc_freq == 0 {
                        tsc_freq = vdso.tsc_freq_hz.load(Ordering::Acquire);
                    }
                    samples[sample_count] = (cpu_id, base);
                    sample_count += 1;
                }
            }
        }
    }

    let Some(report) =
        drift_from_samples(current_cpu, current_tsc, &samples[..sample_count], tsc_freq)
    else {
        return;
    };
    if !report.exceeds_threshold {
        return;
    }

    crate::serial_write("[TSC DRIFT] WARNING: TSC drift detected!\n");
    crate::serial_write("[TSC DRIFT] CPU ");
    crate::serial_write_hex(report.min_cpu as u64);
    crate::serial_write(" (tsc_base=0x");
    crate::serial_write_hex(report.min_tsc);
    crate::serial_write(") vs CPU ");
    crate::serial_write_hex(report.max_cpu as u64);
    crate::serial_write(" (tsc_base=0x");
    crate::serial_write_hex(report.max_tsc);
    crate::serial_write(") drift=");
    crate::serial_write_hex(report.drift_ns);
    crate::serial_write(" ns (threshold=");
    crate::serial_write_hex(DRIFT_THRESHOLD_NS);
    crate::serial_write(" ns)\n");
    crate::serial_write("[TSC DRIFT] TSC freq=");
    crate::serial_write_hex(tsc_freq);
    crate::serial_write(" Hz\n");
}

//! vDSO time management: TSC-based clocks, RTC caching, clock IDs.

use core::sync::atomic::{AtomicU64, Ordering};

use crate::vdso::page::TICK_MS;
use crate::vdso::seqlock::seqlock_read;

/// POSIX clock IDs supported by vDSO.
pub mod clock_id {
    pub const REALTIME: u64 = 0;
    pub const MONOTONIC: u64 = 1;
    pub const MONOTONIC_COARSE: u64 = 6;
    pub const REALTIME_COARSE: u64 = 5;
    /// Custom Skyious clock: TSC-based time since boot (preserves epoch across TSC syncs).
    pub const SKYIOUS_BOOT_NS: u64 = 102;
}

/// Seqlock for the RTC sample and its counter timestamp.
static CACHED_RTC_SEQ: AtomicU64 = AtomicU64::new(0);
/// Cached RTC seconds, updated by vdso_update_cached_rtc().
static CACHED_RTC_SEC: AtomicU64 = AtomicU64::new(0);
/// Cached RTC nanoseconds, updated by vdso_update_cached_rtc().
static CACHED_RTC_NSEC: AtomicU64 = AtomicU64::new(0);
static CACHED_RTC_TSC: AtomicU64 = AtomicU64::new(0);

/// Update cached RTC time (called from kernel thread/workqueue, NOT from IRQ).
/// Takes the RTC lock; must NOT be called from interrupt context.
pub fn vdso_update_cached_rtc() {
    // Disable local interrupts to prevent IRQ handler from spinning on odd seq
    let flags = crate::interrupts::save_and_cli();

    // Serialize samplers across CPUs so a delayed writer cannot replace a newer sample.
    let mut previous = CACHED_RTC_SEQ.load(Ordering::Acquire);
    loop {
        if previous & 1 != 0 {
            core::hint::spin_loop();
            previous = CACHED_RTC_SEQ.load(Ordering::Acquire);
            continue;
        }
        match CACHED_RTC_SEQ.compare_exchange_weak(
            previous,
            previous.wrapping_add(1),
            Ordering::AcqRel,
            Ordering::Acquire,
        ) {
            Ok(_) => break,
            Err(seq) => previous = seq,
        }
    }
    let seq = previous.wrapping_add(1);
    let (sec, nsec) = crate::drivers::rtc::read_realtime();
    let (lo, hi) = crate::vdso::page::read_tsc();
    let sampled_tsc = ((hi as u64) << 32) | lo as u64;
    debug_assert!(seq % 2 == 1, "RTC seqlock seq should be odd during write");

    // Write data with Release ordering
    CACHED_RTC_SEC.store(sec as u64, Ordering::Release);
    CACHED_RTC_NSEC.store(nsec as u32 as u64, Ordering::Release);
    CACHED_RTC_TSC.store(sampled_tsc, Ordering::Release);

    // End write: increment seq to even (writer done)
    CACHED_RTC_SEQ.store(seq + 1, Ordering::Release);

    // Restore interrupt state
    crate::interrupts::restore_if(flags);
}

/// Get cached RTC time (for vDSO updates). Lock-free.
/// NOTE: Not IRQ-safe due to spin loop in cached_rtc_sample(); call only from thread context.
#[cfg(feature = "self_test")]
pub fn get_cached_rtc() -> (u64, u32) {
    let (sec, nsec, _) = cached_rtc_sample();
    (sec, nsec)
}

/// Get cached RTC time without spin loop — IRQ-safe.
/// Returns potentially stale values if writer is in progress (odd seq).
/// Staleness bound: at most one RTC update interval (typically 1 second),
/// but in practice writer holds lock for < 1ms. For 10ms timer tick,
/// staleness is bounded by writer critical section duration (< 1ms).
/// If writer is in progress (odd seq), returns last consistent sample.
pub fn get_cached_rtc_irq_safe() -> (u64, u32) {
    let _seq = CACHED_RTC_SEQ.load(Ordering::Acquire);
    // If writer in progress, accept stale values (IRQ context can't spin)
    // No spin_loop here - we explicitly accept stale data in IRQ context
    let sec = CACHED_RTC_SEC.load(Ordering::Acquire);
    let nsec = CACHED_RTC_NSEC.load(Ordering::Acquire) as u32;
    (sec, nsec)
}

fn cached_rtc_sample() -> (u64, u32, u64) {
    loop {
        let seq = CACHED_RTC_SEQ.load(Ordering::Acquire);
        if seq & 1 != 0 {
            core::hint::spin_loop();
            continue; // Writer in progress
        }
        let sec = CACHED_RTC_SEC.load(Ordering::Acquire);
        let nsec = CACHED_RTC_NSEC.load(Ordering::Acquire) as u32;
        let sampled_tsc = CACHED_RTC_TSC.load(Ordering::Acquire);
        if seq == CACHED_RTC_SEQ.load(Ordering::Acquire) {
            return (sec, nsec, sampled_tsc);
        }
        // Writer was active, retry
        core::hint::spin_loop();
    }
}

/// Read current time using TSC (x86_64 only).
/// Returns (seconds, nanoseconds) for the specified clock.
/// Returns (0, 0) if TSC is not calibrated.
#[cfg(target_arch = "x86_64")]
pub fn vdso_read_tsc_time(clock_id: u64) -> (u64, u32) {
    let vdso_ptr = crate::vdso::page::vdso_page();
    if vdso_ptr.is_null() {
        return (0, 0);
    }
    // SAFETY: vdso_page returns valid pointer if not null
    let vdso = unsafe { &*vdso_ptr };

    let tsc_freq = vdso.tsc_freq_hz.load(Ordering::Acquire);
    if tsc_freq == 0 {
        return (0, 0);
    }

    let tsc_mult = vdso.tsc_mult;
    let tsc_shift = vdso.tsc_shift;
    let tsc_base = vdso.tsc_base.load(Ordering::Acquire);
    let tsc_base_origin = vdso.tsc_base_origin.load(Ordering::Acquire);

    let (lo, hi) = crate::vdso::page::read_tsc();
    let tsc_now = ((hi as u64) << 32) | lo as u64;

    match clock_id {
        crate::vdso::time::clock_id::MONOTONIC => {
            // CLOCK_MONOTONIC: TSC-based time directly
            let elapsed = tsc_now.wrapping_sub(tsc_base);
            let ns = ((elapsed as u128 * tsc_mult as u128) >> tsc_shift) as u64;
            (ns / 1_000_000_000, (ns % 1_000_000_000) as u32)
        }
        crate::vdso::time::clock_id::REALTIME | crate::vdso::time::clock_id::REALTIME_COARSE => {
            // CLOCK_REALTIME and CLOCK_REALTIME_COARSE use the same RTC sample.
            // elapsed = TSC_now - TSC_at_RTC_sample. Use saturating_sub because
            // if TSC went backward (virtualization), elapsed shouldn't be negative.
            // Previous code used wrapping_sub with manual clamp; saturating_sub is
            // cleaner and clamps to 0 instead of wrapping to large value on TSC rollback.
            let (rt_sec, rt_nsec, sampled_tsc) = cached_rtc_sample();
            let elapsed = tsc_now.saturating_sub(sampled_tsc);
            let ns = ((elapsed as u128 * tsc_mult as u128) >> tsc_shift) as u64;
            let total_ns = rt_sec
                .saturating_mul(1_000_000_000)
                .saturating_add(rt_nsec as u64)
                .saturating_add(ns);
            let sec = total_ns / 1_000_000_000;
            let nsec = (total_ns % 1_000_000_000) as u32;
            if clock_id == crate::vdso::time::clock_id::REALTIME_COARSE {
                (sec, (nsec / 10_000_000) * 10_000_000)
            } else {
                (sec, nsec)
            }
        }
        crate::vdso::time::clock_id::SKYIOUS_BOOT_NS => {
            // CLOCK_SKYIOUS_BOOT_NS - use origin base to preserve boot time across syncs
            // Use wrapping_sub because TSC naturally wraps; elapsed_boot = TSC_now - TSC_at_boot.
            let elapsed_boot = tsc_now.wrapping_sub(tsc_base_origin);
            let ns = ((elapsed_boot as u128 * tsc_mult as u128) >> tsc_shift) as u64;
            (ns / 1_000_000_000, (ns % 1_000_000_000) as u32)
        }
        crate::vdso::time::clock_id::MONOTONIC_COARSE => {
            // CLOCK_MONOTONIC_COARSE - 10ms resolution from ticks
            let ticks = crate::interrupts::get_ticks();
            let total_ms = ticks * TICK_MS;
            let sec = total_ms / 1000;
            let nsec = ((total_ms % 1000) * 1_000_000) as u32;
            let coarse_nsec = (nsec as u64 / 10_000_000) * 10_000_000;
            (sec, coarse_nsec as u32)
        }
        _ => (0, 0),
    }
}

/// Changing the synchronization base must not change the cached RTC sample's age.
#[cfg(feature = "self_test")]
pub fn test_realtime_sample_base() -> Result<(), &'static str> {
    let flags = crate::interrupts::save_and_cli();
    let ptr = crate::vdso::page::vdso_page();
    if ptr.is_null() {
        crate::interrupts::restore_if(flags);
        return Err("vDSO unavailable for RTC regression");
    }
    // SAFETY: the permanent HHDM vDSO mapping remains live during this test.
    let vdso = unsafe { &*ptr };
    if vdso.tsc_freq_hz.load(Ordering::Acquire) == 0 {
        crate::interrupts::restore_if(flags);
        return Err("RTC regression requires a calibrated TSC");
    }
    let before = vdso_read_tsc_time(0);
    let saved = vdso.tsc_base.swap(0, Ordering::AcqRel);
    let after = vdso_read_tsc_time(0);
    vdso.tsc_base.store(saved, Ordering::Release);
    crate::interrupts::restore_if(flags);
    let before_ns = before.0 as u128 * 1_000_000_000 + before.1 as u128;
    let after_ns = after.0 as u128 * 1_000_000_000 + after.1 as u128;
    if before_ns == 0 || after_ns < before_ns || after_ns - before_ns > 100_000_000 {
        return Err("RTC interpolation changed with the TSC synchronization base");
    }
    Ok(())
}

/// Seqlock read helper for time fields (seq seqlock).
/// Returns None if a writer was active or a write occurred during the read.
#[inline]
#[cfg(feature = "self_test")]
pub fn seqlock_read_time<R>(vdso: &crate::vdso::VdsoData, mut f: impl FnMut() -> R) -> Option<R> {
    seqlock_read(&vdso.seq, &mut f)
}

/// Seqlock read helper for PID/CPU/tsc_base fields (pid_cpu_seq seqlock).
/// Returns None if a writer was active or a write occurred during the read.
#[inline]
#[cfg(feature = "self_test")]
pub fn seqlock_read_pid_cpu<R>(
    vdso: &crate::vdso::VdsoData,
    mut f: impl FnMut() -> R,
) -> Option<R> {
    seqlock_read(&vdso.pid_cpu_seq, &mut f)
}

/// Read tsc_base under pid_cpu_seq seqlock using the standard seqlock read protocol.
/// Returns None if the CPU's page is not initialized or tsc_base is 0.
#[inline]
pub fn read_tsc_base_seqlock(vdso: &crate::vdso::VdsoData) -> Option<u64> {
    seqlock_read(&vdso.pid_cpu_seq, || vdso.tsc_base.load(Ordering::Acquire))
}

/// Read PID and CPU ID under pid_cpu_seq seqlock atomically.
/// Returns None if a writer was active or a write occurred during the read.
/// Returns Some((pid, cpu_id)) if consistent.
#[inline]
pub fn seqlock_read_pid_cpu_pair(vdso: &crate::vdso::VdsoData) -> Option<(u64, u32)> {
    seqlock_read(&vdso.pid_cpu_seq, || {
        (
            vdso.pid.load(Ordering::Relaxed),
            vdso.cpu_id.load(Ordering::Relaxed),
        )
    })
}

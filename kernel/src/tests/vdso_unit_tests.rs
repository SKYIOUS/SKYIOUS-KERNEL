//! Unit-level vDSO self-tests: seqlock protocol, TSC conversion, per-CPU
//! address arithmetic, ABI layout, and update-entry-point contracts.
//!
//! Mapping/clock/flag integration coverage lives in `vdso_tests.rs`.
//!
//! These run before `interrupts::enable()`, so the timer tick and the RTC cache
//! task are quiesced. Tests may therefore mutate a vDSO page field and restore
//! it without racing a writer.

use crate::selftest;
use crate::task::scheduler::MAX_CPUS;
use crate::vdso::{
    clock_id, coarse_10ms, drift_from_samples, get_cached_rtc, get_cached_rtc_irq_safe,
    read_tsc_base_seqlock, seqlock_read, seqlock_read_irq_safe, seqlock_read_pid_cpu_pair,
    seqlock_read_time, seqlock_write, split_ms, ticks_to_ms, tsc_delta_ns, tsc_from_pair,
    vdso_get_cpu, vdso_ipi_update_tsc_base, vdso_page, vdso_read_tsc_time,
    vdso_sync_tsc_across_cpus, vdso_test_cached_rtc_seq, vdso_test_compute_tsc_conversion,
    vdso_test_read_tsc, vdso_update_cached_rtc, vdso_update_my_tsc_base, vdso_update_pid_cpu,
    vdso_update_process_info, vdso_update_thread_cputime, vdso_update_time, vdso_update_tsc_base,
    vdso_virt_addr_for_cpu, FIXED_INIT_VDSO_BASE, TEST_DRIFT_THRESHOLD_NS, VDSO_PAGES,
};
use core::sync::atomic::{AtomicU64, Ordering};

fn test_seqlock_write_protocol() -> Result<(), &'static str> {
    let seq = AtomicU64::new(0);
    let mut data = 0u64;

    seqlock_write(&seq, || data = 41);
    if seq.load(Ordering::Acquire) != 2 {
        return Err("seqlock_write must advance the sequence by exactly 2");
    }
    seqlock_write(&seq, || data = 42);
    if seq.load(Ordering::Acquire) != 4 {
        return Err("second seqlock_write must leave an even, advanced sequence");
    }
    if data != 42 {
        return Err("seqlock_write did not run the guarded store");
    }
    Ok(())
}

fn test_seqlock_read_consistent() -> Result<(), &'static str> {
    let seq = AtomicU64::new(0);
    let data = 7u64;
    let mut calls = 0u32;

    let got = seqlock_read(&seq, || {
        calls += 1;
        data
    });
    if got != Some(7) {
        return Err("consistent seqlock read must return the value");
    }
    if calls != 1 {
        return Err("consistent seqlock read must run the closure exactly once");
    }
    Ok(())
}

fn test_seqlock_read_retries_concurrent_write() -> Result<(), &'static str> {
    let seq = AtomicU64::new(0);
    let mut calls = 0u32;

    let got = seqlock_read(&seq, || {
        calls += 1;
        if calls == 1 {
            // A complete write landing between the reader's two sequence loads.
            seqlock_write(&seq, || {});
        }
        9u64
    });
    if got != Some(9) {
        return Err("seqlock read must return the value once the writer settles");
    }
    if calls != 2 {
        return Err("seqlock read must retry when a write lands mid-read");
    }
    Ok(())
}

fn test_seqlock_read_irq_safe_contract() -> Result<(), &'static str> {
    let seq = AtomicU64::new(0);
    if seqlock_read_irq_safe(&seq, || 5u64) != Some(5) {
        return Err("IRQ-safe read must succeed on a settled seqlock");
    }

    seq.store(1, Ordering::Release);
    if seqlock_read_irq_safe(&seq, || 5u64).is_some() {
        return Err("IRQ-safe read must reject an odd (writer-active) sequence");
    }

    seq.store(0, Ordering::Release);
    let mut calls = 0u32;
    let got = seqlock_read_irq_safe(&seq, || {
        calls += 1;
        seqlock_write(&seq, || {});
        6u64
    });
    if got.is_some() {
        return Err("IRQ-safe read must reject a write that lands mid-read");
    }
    if calls != 1 {
        return Err("IRQ-safe read must not retry");
    }
    if !seq.load(Ordering::Acquire).is_multiple_of(2) {
        return Err("IRQ-safe rejection left the writer sequence odd");
    }
    Ok(())
}

fn test_tsc_conversion_exact() -> Result<(), &'static str> {
    const GHZ: u64 = 1_000_000_000;
    let cases: [(u64, (u32, u32)); 5] = [
        (0, (0, 0)),
        (1, (4_000_000_000, 2)),
        (GHZ, (1u32 << 31, 31)),
        (2 * GHZ, (1u32 << 31, 32)),
        (3 * GHZ, (1_431_655_765, 32)),
    ];

    for (freq, expected) in cases {
        if vdso_test_compute_tsc_conversion(freq) != expected {
            return Err("TSC multiplier/shift disagrees with exact integer arithmetic");
        }
    }
    Ok(())
}

fn test_tsc_conversion_accuracy() -> Result<(), &'static str> {
    const FREQS: [u64; 6] = [
        1_000_000,
        100_000_000,
        1_000_000_000,
        2_400_000_000,
        3_000_000_000,
        4_294_967_295,
    ];
    const ELAPSED: [u64; 7] = [0, 1, 999, 1_000, 1_000_000, 1_000_000_000, u32::MAX as u64];

    for freq in FREQS {
        let (mult, shift) = vdso_test_compute_tsc_conversion(freq);
        if mult == 0 {
            return Err("TSC multiplier is zero for a plausible TSC frequency");
        }
        for elapsed in ELAPSED {
            let est = (elapsed as u128 * mult as u128) >> shift;
            let exact = elapsed as u128 * 1_000_000_000u128 / freq as u128;
            if est > exact {
                return Err("TSC conversion reports more time than actually elapsed");
            }
            if exact - est > (elapsed as u128 >> shift) + 1 {
                return Err("TSC conversion error exceeds one multiplier quantum");
            }
        }
    }
    Ok(())
}

fn test_vdso_address_arithmetic() -> Result<(), &'static str> {
    // Test the fixed init base constants
    if crate::vdso::FIXED_INIT_VDSO_BASE != 0x0000_7FFF_FFFC_0000 {
        return Err("FIXED_INIT_VDSO_BASE changed without an ABI decision");
    }
    if !crate::vdso::FIXED_INIT_VDSO_BASE.is_multiple_of(4096) {
        return Err("FIXED_INIT_VDSO_BASE is not page-aligned");
    }
    if crate::vdso::FIXED_INIT_VDSO_BASE >= 0x0000_8000_0000_0000 {
        return Err("FIXED_INIT_VDSO_BASE is not in the lower canonical half");
    }

    // Test the address arithmetic formula with fixed base
    let mut previous: Option<u64> = None;
    for cpu in 0..MAX_CPUS {
        let addr = crate::vdso::vdso_virt_addr_for_cpu(crate::vdso::FIXED_INIT_VDSO_BASE, cpu);
        if addr != crate::vdso::FIXED_INIT_VDSO_BASE + (cpu as u64) * 4096 {
            return Err("per-CPU vDSO address does not follow base + cpu * 4096");
        }
        if !addr.is_multiple_of(4096) {
            return Err("per-CPU vDSO address is not page-aligned");
        }
        if previous.is_some_and(|p| addr <= p) {
            return Err("per-CPU vDSO addresses are not strictly increasing");
        }
        previous = Some(addr);
    }

    // Test ASLR constants
    if crate::vdso::VDSO_ASLR_MIN != 0x0000_7FFF_F000_0000 {
        return Err("VDSO_ASLR_MIN incorrect");
    }
    if crate::vdso::VDSO_ASLR_MAX != 0x0000_7FFF_FFF0_0000 {
        return Err("VDSO_ASLR_MAX incorrect");
    }
    if crate::vdso::VDSO_TOTAL_SIZE != (crate::task::scheduler::MAX_CPUS as u64) * 4096 {
        return Err("VDSO_TOTAL_SIZE incorrect");
    }
    if crate::vdso::VDSO_ASLR_BASE_MAX != crate::vdso::VDSO_ASLR_MAX - crate::vdso::VDSO_TOTAL_SIZE
    {
        return Err("VDSO_ASLR_BASE_MAX incorrect");
    }

    Ok(())
}

fn test_vdso_page_info_invariants() -> Result<(), &'static str> {
    let hhdm_offset = *crate::memory::PHYSICAL_MEMORY_OFFSET
        .get()
        .ok_or("HHDM offset is not initialized")?;
    let current = crate::smp::get_cpu_id();
    let mut seen_phys = [0u64; MAX_CPUS];

    for cpu in 0..MAX_CPUS {
        let ptr = VDSO_PAGES[cpu].load(Ordering::Acquire);
        if ptr.is_null() {
            return Err("vDSO page info is not published for every CPU");
        }
        // SAFETY: init_vdso publishes initialized, immovable VdsoPageInfo entries with Release ordering.
        let info = unsafe { &*ptr };
        let phys = info.frame().start_address().as_u64();
        if phys == 0 || !phys.is_multiple_of(4096) {
            return Err("vDSO backing frame is not a valid page-aligned frame");
        }
        // user_vaddr() no longer exists; compute expected address from fixed init base
        let _expected_user_vaddr = vdso_virt_addr_for_cpu(FIXED_INIT_VDSO_BASE, cpu);
        // Note: info no longer stores user_vaddr, so we can't check it directly.
        // The formula is tested in test_vdso_address_arithmetic.
        if info.hhdm_vaddr() != hhdm_offset + phys {
            return Err("vDSO HHDM address is not HHDM offset + backing frame");
        }
        if seen_phys[..cpu].contains(&phys) {
            return Err("two CPUs share one vDSO backing frame");
        }
        seen_phys[cpu] = phys;

        let data = vdso_get_cpu(cpu).ok_or("vDSO page data is not reachable")?;
        if data.cpu_id.load(Ordering::Acquire) != cpu as u32 {
            return Err("vDSO page records the wrong CPU id");
        }
        if data.vdso_abi_version.load(Ordering::Acquire) != 1 {
            return Err("vDSO ABI version is not 1");
        }
    }

    let local = vdso_get_cpu(current).ok_or("current CPU vDSO page is missing")?;
    if !core::ptr::eq(vdso_page(), local) {
        return Err("vdso_page() does not resolve to the current CPU's page");
    }
    Ok(())
}

fn test_vdso_abi_reserved_zeroed() -> Result<(), &'static str> {
    let vdso = vdso_get_cpu(crate::smp::get_cpu_id()).ok_or("vDSO page is not initialized")?;
    let base = vdso as *const crate::vdso::VdsoData as *const u8;
    for offset in 0x94..4096 {
        // SAFETY: the vDSO page is one live 4096-byte VdsoData allocation, so every offset is in bounds.
        if unsafe { core::ptr::read_volatile(base.add(offset)) } != 0 {
            return Err("reserved vDSO page bytes must remain zero");
        }
    }
    Ok(())
}

fn test_vdso_map_rejects_invalid_cpu() -> Result<(), &'static str> {
    use crate::memory::buddy::BuddyFrameAllocator;
    use crate::memory::paging::AddressSpace;

    let mut frames = BuddyFrameAllocator;
    let space = AddressSpace::new(&mut frames).ok_or("address space allocation failed")?;
    let result: Result<(), &'static str> = (|| -> Result<(), &'static str> {
        let mut mapper = crate::tests::vdso_frame_refs::test_mapper(&space)?;
        let base = crate::vdso::FIXED_INIT_VDSO_BASE;
        if crate::vdso::vdso_map_cpu_page_into(base, MAX_CPUS, &mut mapper, &mut frames).is_ok() {
            return Err("vDSO mapping accepted a CPU id equal to MAX_CPUS");
        }
        if crate::vdso::vdso_map_cpu_page_into(base, usize::MAX, &mut mapper, &mut frames).is_ok() {
            return Err("vDSO mapping accepted usize::MAX as a CPU id");
        }
        Ok(())
    })();
    space.destroy();
    result
}

fn test_vdso_update_rejects_invalid_cpu() -> Result<(), &'static str> {
    let vdso = vdso_get_cpu(crate::smp::get_cpu_id()).ok_or("vDSO page is not initialized")?;
    let before_pid = vdso.pid.load(Ordering::Acquire);
    let before_seq = vdso.pid_cpu_seq.load(Ordering::Acquire);
    let before_cputime = vdso.thread_cputime_ns.load(Ordering::Acquire);
    let before_cgroup = vdso.process_cgroup_id.load(Ordering::Acquire);
    let before_namespaces = vdso.process_namespace_flags.load(Ordering::Acquire);

    vdso_update_pid_cpu(u64::MAX, MAX_CPUS as u32);
    vdso_update_thread_cputime(MAX_CPUS as u32, u64::MAX);
    vdso_update_process_info(MAX_CPUS as u32, Some(u64::MAX), u64::MAX, u64::MAX);
    vdso_update_tsc_base(MAX_CPUS as u32);

    if vdso.pid.load(Ordering::Acquire) != before_pid
        || vdso.pid_cpu_seq.load(Ordering::Acquire) != before_seq
        || vdso.thread_cputime_ns.load(Ordering::Acquire) != before_cputime
        || vdso.process_cgroup_id.load(Ordering::Acquire) != before_cgroup
        || vdso.process_namespace_flags.load(Ordering::Acquire) != before_namespaces
    {
        return Err("an out-of-range CPU id mutated a vDSO page");
    }
    Ok(())
}

fn test_vdso_update_roundtrip() -> Result<(), &'static str> {
    let current = crate::smp::get_cpu_id();
    let vdso = vdso_get_cpu(current).ok_or("vDSO page is not initialized")?;

    let saved_pid = vdso.pid.load(Ordering::Acquire);
    let saved_cpu = vdso.cpu_id.load(Ordering::Acquire);
    let saved_cputime = vdso.thread_cputime_ns.load(Ordering::Acquire);
    let saved_cgroup = vdso.process_cgroup_id.load(Ordering::Acquire);
    let saved_namespaces = vdso.process_namespace_flags.load(Ordering::Acquire);
    let saved_caps = vdso.process_cap_effective.load(Ordering::Acquire);

    let result: Result<(), &'static str> = (|| -> Result<(), &'static str> {
        vdso_update_pid_cpu(0xDEAD_BEEF, current as u32);
        let pair = seqlock_read_pid_cpu_pair(vdso).ok_or("pid/cpu pair read failed")?;
        if pair != (0xDEAD_BEEF, current as u32) {
            return Err("pid/cpu update did not round-trip through the seqlock");
        }

        vdso_update_thread_cputime(current as u32, 42);
        if vdso.thread_cputime_ns.load(Ordering::Acquire) != 42 {
            return Err("thread cputime update was not published");
        }

        vdso_update_process_info(current as u32, Some(7), 0xAA, 0xBB);
        if vdso.process_cgroup_id.load(Ordering::Acquire) != 7
            || vdso.process_namespace_flags.load(Ordering::Acquire) != 0xAA
            || vdso.process_cap_effective.load(Ordering::Acquire) != 0xBB
        {
            return Err("process info update was not published");
        }

        vdso_update_process_info(current as u32, None, 0xCC, 0xDD);
        if vdso.process_cgroup_id.load(Ordering::Acquire) != 7 {
            return Err("None cgroup id must leave the stored cgroup untouched");
        }
        if vdso.process_namespace_flags.load(Ordering::Acquire) != 0xCC
            || vdso.process_cap_effective.load(Ordering::Acquire) != 0xDD
        {
            return Err("None cgroup id must still publish namespaces and capabilities");
        }
        Ok(())
    })();

    vdso_update_pid_cpu(saved_pid, saved_cpu);
    vdso.thread_cputime_ns
        .store(saved_cputime, Ordering::Release);
    vdso.process_cgroup_id
        .store(saved_cgroup, Ordering::Release);
    vdso.process_namespace_flags
        .store(saved_namespaces, Ordering::Release);
    vdso.process_cap_effective
        .store(saved_caps, Ordering::Release);
    result
}

fn test_vdso_tsc_base_refresh() -> Result<(), &'static str> {
    let current = crate::smp::get_cpu_id();
    let vdso = vdso_get_cpu(current).ok_or("vDSO page is not initialized")?;
    let saved_base = vdso.tsc_base.load(Ordering::Acquire);
    if saved_base == 0 {
        return Err("tsc_base must be set at init");
    }

    vdso.tsc_base.store(0, Ordering::Release);
    let sequence_before = vdso.pid_cpu_seq.load(Ordering::Acquire);
    let (lo, hi) = vdso_test_read_tsc();
    let before = ((hi as u64) << 32) | lo as u64;
    vdso_update_tsc_base(current as u32);
    let (lo, hi) = vdso_test_read_tsc();
    let after = ((hi as u64) << 32) | lo as u64;
    let refreshed = read_tsc_base_seqlock(vdso);
    let sequence_after = vdso.pid_cpu_seq.load(Ordering::Acquire);

    seqlock_write(&vdso.pid_cpu_seq, || {
        vdso.tsc_base.store(saved_base, Ordering::Release)
    });

    let refreshed = refreshed.ok_or("tsc_base seqlock read failed")?;
    if refreshed == 0 {
        return Err("tsc_base refresh left the base at zero");
    }
    if refreshed < before || refreshed > after {
        return Err("tsc_base is not a TSC reading taken inside the update");
    }
    if sequence_after != sequence_before + 2 {
        return Err("tsc_base refresh must run under a single seqlock write");
    }
    Ok(())
}

fn test_vdso_update_time_snapshot() -> Result<(), &'static str> {
    let vdso = vdso_get_cpu(crate::smp::get_cpu_id()).ok_or("vDSO page is not initialized")?;
    let saved = (
        vdso.monotonic_sec.load(Ordering::Acquire),
        vdso.monotonic_nsec.load(Ordering::Acquire),
        vdso.realtime_sec.load(Ordering::Acquire),
        vdso.realtime_nsec.load(Ordering::Acquire),
        vdso.seq.load(Ordering::Acquire),
    );

    let result = (|| -> Result<(), &'static str> {
        // Interrupts are off during the suite, so the real tick counter never
        // moves. 12345 ticks is 123 s + 450 ms, which keeps every arithmetic
        // term non-degenerate.
        crate::interrupts::set_ticks_for_test(12_345);
        let sequence_before = vdso.seq.load(Ordering::Acquire);
        vdso_update_time();
        let (sec, nsec, realtime_sec, realtime_nsec) = seqlock_read_time(vdso, || {
            (
                vdso.monotonic_sec.load(Ordering::Relaxed),
                vdso.monotonic_nsec.load(Ordering::Relaxed),
                vdso.realtime_sec.load(Ordering::Relaxed),
                vdso.realtime_nsec.load(Ordering::Relaxed),
            )
        })
        .ok_or("time seqlock read failed")?;
        if (sec, nsec) != (123, 450_000_000) {
            return Err("monotonic snapshot disagrees with the tick counter");
        }
        let cached = get_cached_rtc_irq_safe();
        if (realtime_sec, realtime_nsec) != (cached.0, cached.1) {
            return Err("realtime snapshot disagrees with the cached RTC sample");
        }
        if vdso.seq.load(Ordering::Acquire) != sequence_before + 2 {
            return Err("timer snapshot must publish under a single seqlock write");
        }
        Ok(())
    })();

    // Restore the boot-time snapshot; later vDSO suites compare it with the
    // (quiesced) tick counter.
    crate::interrupts::set_ticks_for_test(0);
    vdso.monotonic_sec.store(saved.0, Ordering::Release);
    vdso.monotonic_nsec.store(saved.1, Ordering::Release);
    vdso.realtime_sec.store(saved.2, Ordering::Release);
    vdso.realtime_nsec.store(saved.3, Ordering::Release);
    vdso.seq.store(saved.4, Ordering::Release);
    result
}

fn test_vdso_clock_id_contract() -> Result<(), &'static str> {
    if clock_id::REALTIME != 0
        || clock_id::MONOTONIC != 1
        || clock_id::REALTIME_COARSE != 5
        || clock_id::MONOTONIC_COARSE != 6
        || clock_id::SKYIOUS_BOOT_NS != 102
    {
        return Err("a vDSO clock id constant diverged from the published ABI");
    }

    let vdso = vdso_get_cpu(crate::smp::get_cpu_id()).ok_or("vDSO page is not initialized")?;
    let saved_freq = vdso.tsc_freq_hz.swap(0, Ordering::AcqRel);
    let uncalibrated = vdso_read_tsc_time(clock_id::MONOTONIC);
    vdso.tsc_freq_hz.store(saved_freq, Ordering::Release);
    if uncalibrated != (0, 0) {
        return Err("an uncalibrated TSC must read as (0, 0)");
    }
    if saved_freq == 0 {
        return Err("TSC frequency is not calibrated");
    }

    // Drive the tick counter explicitly: 12346 ticks is 123 s + 460 ms.
    crate::interrupts::set_ticks_for_test(12_346);
    let coarse = vdso_read_tsc_time(clock_id::MONOTONIC_COARSE);
    crate::interrupts::set_ticks_for_test(0);
    if !coarse.1.is_multiple_of(10_000_000) {
        return Err("CLOCK_MONOTONIC_COARSE nanoseconds are not 10 ms aligned");
    }
    if coarse != (123, 460_000_000) {
        return Err("CLOCK_MONOTONIC_COARSE disagrees with the tick counter");
    }

    // The REALTIME path interpolates from this consistent sample. The IRQ-safe
    // accessor can return a torn value while a writer is mid-update, so it is
    // not a usable floor here.
    let sample = crate::vdso::get_cached_rtc();
    if sample.1 >= 1_000_000_000 {
        return Err("cached RTC nanoseconds are out of range");
    }
    // 2000-01-01 .. 2100-01-01. Catches a missing epoch offset in the RTC
    // civil-day conversion, which would put CLOCK_REALTIME millennia off.
    if !(946_684_800..4_102_444_800).contains(&sample.0) {
        return Err("cached RTC seconds are not a plausible wall-clock epoch");
    }
    let realtime = vdso_read_tsc_time(clock_id::REALTIME);
    if realtime.1 >= 1_000_000_000 {
        return Err("CLOCK_REALTIME nanoseconds are out of range");
    }
    let sample_ns = sample.0 as u128 * 1_000_000_000 + sample.1 as u128;
    let realtime_ns = realtime.0 as u128 * 1_000_000_000 + realtime.1 as u128;
    if realtime_ns < sample_ns {
        return Err("CLOCK_REALTIME predates the RTC sample it interpolates");
    }
    // The sample is taken once at vDSO init and never refreshed while
    // interrupts are off, so this delta is TSC time since init.
    if realtime_ns - sample_ns > 600_000_000_000 {
        return Err("CLOCK_REALTIME is implausibly far ahead of the RTC sample");
    }
    let again = vdso_read_tsc_time(clock_id::REALTIME);
    let again_ns = again.0 as u128 * 1_000_000_000 + again.1 as u128;
    if again_ns < realtime_ns {
        return Err("CLOCK_REALTIME went backwards between adjacent reads");
    }
    if again_ns - realtime_ns > 1_000_000_000 {
        return Err("CLOCK_REALTIME jumped forward between adjacent reads");
    }

    let realtime_coarse = vdso_read_tsc_time(clock_id::REALTIME_COARSE);
    if !realtime_coarse.1.is_multiple_of(10_000_000) {
        return Err("CLOCK_REALTIME_COARSE nanoseconds are not 10 ms aligned");
    }
    let coarse_ns = realtime_coarse.0 as u128 * 1_000_000_000 + realtime_coarse.1 as u128;
    if coarse_ns.abs_diff(realtime_ns) >= 10_000_000 {
        return Err("CLOCK_REALTIME_COARSE is not within one 10 ms bucket of CLOCK_REALTIME");
    }

    let boot = vdso_read_tsc_time(clock_id::SKYIOUS_BOOT_NS);
    let monotonic = vdso_read_tsc_time(clock_id::MONOTONIC);
    if boot.1 >= 1_000_000_000 || monotonic.1 >= 1_000_000_000 {
        return Err("boot/monotonic nanoseconds are out of range");
    }
    let boot_ns = boot.0 as u128 * 1_000_000_000 + boot.1 as u128;
    let monotonic_ns = monotonic.0 as u128 * 1_000_000_000 + monotonic.1 as u128;
    if boot_ns.abs_diff(monotonic_ns) > 10_000_000 {
        return Err("CLOCK_SKYIOUS_BOOT_NS diverged from CLOCK_MONOTONIC without a TSC resync");
    }

    if vdso_read_tsc_time(99) != (0, 0) || vdso_read_tsc_time(u64::MAX) != (0, 0) {
        return Err("unknown clock ids must read as (0, 0)");
    }
    Ok(())
}

fn test_vdso_kernel_flag_bits() -> Result<(), &'static str> {
    use crate::vdso::kernel_flags;

    if kernel_flags::HAS_AVX2 != 1
        || kernel_flags::HAS_NVME != 2
        || kernel_flags::HAS_XHCI != 4
        || kernel_flags::HAS_VIRTIO_GPU != 8
    {
        return Err("kernel flag bit assignments diverged from the published ABI");
    }
    let all = kernel_flags::HAS_AVX2
        | kernel_flags::HAS_NVME
        | kernel_flags::HAS_XHCI
        | kernel_flags::HAS_VIRTIO_GPU;
    if all.count_ones() != 4 {
        return Err("kernel flag bits overlap");
    }

    // CPU 0 detects AVX2 from CPUID leaf 7 EBX bit 5 and finalize copies the
    // flags to every CPU page. The page must agree with CPUID exactly.
    let avx2 = (core::arch::x86_64::__cpuid(7).ebx >> 5) & 1 != 0;
    for cpu in 0..MAX_CPUS {
        let page = vdso_get_cpu(cpu).ok_or("vDSO page is not initialized")?;
        let has_avx2 = page.kernel_flags.load(Ordering::Acquire) & kernel_flags::HAS_AVX2 != 0;
        if has_avx2 != avx2 {
            return Err("HAS_AVX2 flag disagrees with CPUID leaf 7");
        }
    }

    let vdso = vdso_get_cpu(crate::smp::get_cpu_id()).ok_or("vDSO page is not initialized")?;
    let before = vdso.kernel_flags.load(Ordering::Acquire);
    crate::vdso::vdso_apply_kernel_flag(0);
    if vdso.kernel_flags.load(Ordering::Acquire) != before {
        return Err("applying a zero flag changed the page");
    }
    Ok(())
}

fn test_tsc_conversion_reference() -> Result<(), &'static str> {
    // Independent u128 reference: the algorithm must return the largest shift
    // (capped at 32) for which the multiplier still fits in u32.
    fn reference(freq_hz: u64) -> (u32, u32) {
        if freq_hz == 0 {
            return (0, 0);
        }
        let mut best = (0u32, 0u32);
        for shift in 0..=32u32 {
            let mult = (1_000_000_000u128 << shift) / freq_hz as u128;
            if mult <= u32::MAX as u128 {
                best = (mult as u32, shift);
            }
        }
        best
    }

    const FREQS: [u64; 18] = [
        0,
        1,
        2,
        3,
        10,
        999,
        1_000,
        1_000_000,
        1_000_000_000,
        1_000_000_001,
        2_400_000_000,
        3_000_000_000,
        u32::MAX as u64,
        5_000_000_000,
        1_000_000_000_000,
        1_000_000_000_000_000,
        1_000_000_000_000_000_000,
        u64::MAX,
    ];
    for freq in FREQS {
        let actual = vdso_test_compute_tsc_conversion(freq);
        if actual != reference(freq) {
            return Err("TSC multiplier/shift disagrees with the u128 reference");
        }
        if actual.1 > 32 {
            return Err("TSC shift exceeds the u128 conversion bound");
        }
    }
    Ok(())
}

fn test_tsc_scalar_helpers() -> Result<(), &'static str> {
    if tsc_from_pair(0x89AB_CDEF, 0x0123_4567) != 0x0123_4567_89AB_CDEF {
        return Err("TSC pair composition does not place hi in the upper 32 bits");
    }
    if tsc_from_pair(u32::MAX, 0) != u32::MAX as u64 || tsc_from_pair(0, 1) != 1u64 << 32 {
        return Err("TSC pair composition mishandles the half boundary");
    }
    if tsc_delta_ns(1_000_000_000, 1u32 << 31, 31) != 1_000_000_000 {
        return Err("TSC delta conversion is not exact at unity multiplier");
    }
    if tsc_delta_ns(10, 1u32 << 31, 31) != 10 {
        return Err("TSC delta conversion mis-scales small deltas");
    }
    if ticks_to_ms(1_234_567) != 12_345_670 {
        return Err("tick-to-millisecond conversion is wrong");
    }
    if split_ms(123_456) != (123, 456_000_000) {
        return Err("millisecond split is wrong");
    }
    if split_ms(0) != (0, 0) || split_ms(999) != (0, 999_000_000) {
        return Err("millisecond split mishandles sub-second values");
    }
    if coarse_10ms(19_999_999) != 10_000_000 || coarse_10ms(9_999_999) != 0 {
        return Err("coarse clock rounding is wrong");
    }
    Ok(())
}

fn test_vdso_cached_rtc_publish() -> Result<(), &'static str> {
    // vDSO init publishes the RTC sample once; the updater task owns refresh.
    let initial = vdso_test_cached_rtc_seq();
    if initial != 2 {
        return Err("vDSO init must publish the cached RTC exactly once");
    }

    vdso_update_cached_rtc();
    vdso_update_cached_rtc();
    let after = vdso_test_cached_rtc_seq();
    if after != initial + 4 {
        return Err("RTC cache publish must advance the seqlock by two per sample");
    }

    let full = get_cached_rtc();
    let irq = get_cached_rtc_irq_safe();
    if irq != full {
        return Err("IRQ-safe RTC read disagrees with a quiesced full read");
    }
    if full.1 >= 1_000_000_000 {
        return Err("cached RTC nanoseconds are out of range");
    }
    if !(946_684_800..4_102_444_800).contains(&full.0) {
        return Err("cached RTC seconds are not a plausible wall-clock epoch");
    }
    Ok(())
}

fn test_vdso_tsc_update_paths() -> Result<(), &'static str> {
    let current = crate::smp::get_cpu_id();
    let vdso = vdso_get_cpu(current).ok_or("vDSO page is not initialized")?;
    let saved_base = vdso.tsc_base.load(Ordering::Acquire);
    let saved_ack = vdso.tsc_sync_ack_count.load(Ordering::Acquire);
    let saved_seq = vdso.tsc_sync_seq.load(Ordering::Acquire);

    let result = (|| -> Result<(), &'static str> {
        vdso.tsc_base.store(0, Ordering::Release);
        let (lo, hi) = vdso_test_read_tsc();
        let before = tsc_from_pair(lo, hi);
        vdso_update_my_tsc_base();
        let (lo, hi) = vdso_test_read_tsc();
        let after = tsc_from_pair(lo, hi);
        let refreshed = read_tsc_base_seqlock(vdso).ok_or("my-tsc-base seqlock read failed")?;
        if refreshed == 0 || refreshed < before || refreshed > after {
            return Err("vdso_update_my_tsc_base did not publish a fresh TSC base");
        }

        vdso.tsc_base.store(0, Ordering::Release);
        let ack_before = vdso.tsc_sync_ack_count.load(Ordering::Acquire);
        vdso_ipi_update_tsc_base(0);
        if read_tsc_base_seqlock(vdso).is_none_or(|base| base == 0) {
            return Err("vdso_ipi_update_tsc_base did not publish a TSC base");
        }
        if vdso.tsc_sync_ack_count.load(Ordering::Acquire) != ack_before + 1 {
            return Err("vdso_ipi_update_tsc_base did not acknowledge the sync");
        }

        vdso.tsc_base.store(0, Ordering::Release);
        vdso_sync_tsc_across_cpus();
        if read_tsc_base_seqlock(vdso).is_none_or(|base| base == 0) {
            return Err("TSC sync broadcast did not refresh the local base");
        }
        if vdso.tsc_sync_seq.load(Ordering::Acquire) != saved_seq + 1 {
            return Err("TSC sync broadcast did not advance the sync sequence");
        }
        Ok(())
    })();

    vdso.tsc_base.store(saved_base, Ordering::Release);
    vdso.tsc_sync_ack_count.store(saved_ack, Ordering::Release);
    vdso.tsc_sync_seq.store(saved_seq, Ordering::Release);
    result
}

fn test_vdso_drift_math() -> Result<(), &'static str> {
    let threshold = TEST_DRIFT_THRESHOLD_NS;

    // One sample below, one above the current TSC; the zero base must be ignored.
    let samples = [(0usize, 990u64), (1, 1_010), (2, 0)];
    let report = drift_from_samples(9, 1_000, &samples, 1_000_000_000)
        .ok_or("drift report missing for two synchronized CPUs")?;
    if report.min_tsc != 990 || report.min_cpu != 0 {
        return Err("drift minimum is wrong");
    }
    if report.max_tsc != 1_010 || report.max_cpu != 1 {
        return Err("drift maximum is wrong");
    }
    if report.drift_ns != 20 || report.exceeds_threshold {
        return Err("drift nanoseconds are wrong for a small spread");
    }

    let one_valid = [(0usize, 990u64), (1, 0)];
    if drift_from_samples(9, 1_000, &one_valid, 1_000_000_000).is_some() {
        return Err("drift report must require two synchronized CPUs");
    }
    if drift_from_samples(9, 1_000, &samples, 0).is_some() {
        return Err("drift report must require a calibrated TSC frequency");
    }

    // Use bases well above zero so both samples are valid.
    // current_tsc = 10_000 so min comes from the samples.
    let at_threshold = [(0usize, 10_000 - threshold), (1, 10_000)];
    let report = drift_from_samples(9, 10_000, &at_threshold, 1_000_000_000)
        .ok_or("drift report missing at threshold")?;
    if report.drift_ns != threshold || report.exceeds_threshold {
        return Err("drift at the threshold must not warn");
    }

    let above_threshold = [(0usize, 10_000 - threshold - 1), (1, 10_000)];
    let report = drift_from_samples(9, 10_000, &above_threshold, 1_000_000_000)
        .ok_or("drift report missing above threshold")?;
    if report.drift_ns != threshold + 1 || !report.exceeds_threshold {
        return Err("drift above the threshold must warn");
    }
    Ok(())
}

pub fn register() {
    selftest::register("vdso:seqlock_write_protocol", test_seqlock_write_protocol);
    selftest::register("vdso:seqlock_read_consistent", test_seqlock_read_consistent);
    selftest::register(
        "vdso:seqlock_read_retries_concurrent_write",
        test_seqlock_read_retries_concurrent_write,
    );
    selftest::register(
        "vdso:seqlock_read_irq_safe_contract",
        test_seqlock_read_irq_safe_contract,
    );
    selftest::register("vdso:tsc_conversion_exact", test_tsc_conversion_exact);
    selftest::register("vdso:tsc_conversion_accuracy", test_tsc_conversion_accuracy);
    selftest::register(
        "vdso:tsc_conversion_reference",
        test_tsc_conversion_reference,
    );
    selftest::register("vdso:tsc_scalar_helpers", test_tsc_scalar_helpers);
    selftest::register("vdso:address_arithmetic", test_vdso_address_arithmetic);
    selftest::register("vdso:page_info_invariants", test_vdso_page_info_invariants);
    selftest::register("vdso:abi_reserved_zeroed", test_vdso_abi_reserved_zeroed);
    selftest::register(
        "vdso:map_rejects_invalid_cpu",
        test_vdso_map_rejects_invalid_cpu,
    );
    selftest::register(
        "vdso:update_rejects_invalid_cpu",
        test_vdso_update_rejects_invalid_cpu,
    );
    selftest::register("vdso:update_roundtrip", test_vdso_update_roundtrip);
    selftest::register("vdso:tsc_base_refresh", test_vdso_tsc_base_refresh);
    selftest::register("vdso:tsc_update_paths", test_vdso_tsc_update_paths);
    selftest::register("vdso:update_time_snapshot", test_vdso_update_time_snapshot);
    selftest::register("vdso:cached_rtc_publish", test_vdso_cached_rtc_publish);
    selftest::register("vdso:clock_id_contract", test_vdso_clock_id_contract);
    selftest::register("vdso:drift_math", test_vdso_drift_math);
    selftest::register("vdso:kernel_flag_bits", test_vdso_kernel_flag_bits);
}

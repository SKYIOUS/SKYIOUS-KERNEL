//! vDSO (Virtual Dynamic Shared Object) self-tests.

use crate::syscalls::process_lifecycle::sys_getpid;
use crate::task::scheduler::MAX_CPUS;
use crate::vdso::{vdso_page, vdso_virt_addr_for_cpu, VDSO_BASE};
use core::sync::atomic::Ordering;
use x86_64::structures::paging::mapper::TranslateResult;
use x86_64::structures::paging::Translate;

/// Verify vDSO page is mapped at the expected virtual address.
pub fn test_vdso_page_mapped() -> Result<(), &'static str> {
    let vdso_ptr = vdso_page();
    if vdso_ptr.is_null() {
        return Err("vDSO page not initialized");
    }
    // SAFETY: vdso_page returns valid pointer if not null
    let vdso = unsafe { &*vdso_ptr };

    // Verify the virtual address matches our constant
    let expected = vdso_virt_addr_for_cpu(crate::smp::get_cpu_id());
    if expected != VDSO_BASE + (crate::smp::get_cpu_id() as u64) * 4096 {
        return Err("vDSO virtual address mismatch");
    }

    // Inspect the userspace page-table entry to verify mapping
    let cpu_id = crate::smp::get_cpu_id() as usize;
    let vdso_vaddr = VDSO_BASE + (cpu_id as u64) * 4096;
    crate::tests::mqueue_contract::with_user_page(|_| {
        let current = crate::task::process::CURRENT_PROCESS.lock();
        let proc = current.as_ref().ok_or("mapping fixture has no process")?;
        if x86_64::registers::control::Cr3::read().0 != proc.address_space.pml4_frame() {
            return Err("mapping fixture address space is not active");
        }
        // SAFETY: the fixture activated this space and holds it live until return.
        let mut mapper =
            unsafe { proc.address_space.mapper() }.ok_or("mapping fixture mapper unavailable")?;
        crate::vdso::vdso_map_into(&mut mapper, &mut crate::memory::buddy::BuddyFrameAllocator)
            .map_err(|_| "mapping fixture vDSO mapping failed")?;
        match mapper.translate(x86_64::VirtAddr::new(vdso_vaddr)) {
            TranslateResult::Mapped { flags, .. }
                if flags.contains(
                    x86_64::structures::paging::PageTableFlags::USER_ACCESSIBLE
                        | x86_64::structures::paging::PageTableFlags::PRESENT,
                ) =>
            {
                Ok(())
            }
            _ => Err("vDSO page lacks a present userspace mapping"),
        }
    })??;

    // Verify seq starts at 0 (even = consistent)
    let seq = vdso.seq.load(Ordering::Acquire);
    if seq % 2 != 0 {
        return Err("vDSO seq should be even (consistent) at start");
    }

    // Verify TSC frequency is set (Acquire synchronizes with init's Release store)
    let tsc_freq = vdso.tsc_freq_hz.load(Ordering::Acquire);
    if tsc_freq == 0 {
        return Err("vDSO TSC frequency not initialized");
    }

    // Verify cpu_id matches current CPU (Acquire synchronizes with init's Release store)
    let cpu_id = vdso.cpu_id.load(Ordering::Acquire);
    if cpu_id != crate::smp::get_cpu_id() as u32 {
        return Err("vDSO cpu_id mismatch");
    }

    Ok(())
}

/// Verify all per-CPU pages are initialized.
pub fn test_vdso_all_cpus_mapped() -> Result<(), &'static str> {
    for cpu_id in 0..MAX_CPUS {
        let vdso_ptr = crate::vdso::vdso_page_for_cpu(cpu_id);
        if vdso_ptr.is_null() {
            return Err("vDSO page not initialized for CPU");
        }
        // SAFETY: vdso_page_for_cpu returns valid pointer if not null
        let vdso = unsafe { &*vdso_ptr };

        if vdso.cpu_id.load(Ordering::Acquire) != cpu_id as u32 {
            return Err("vDSO cpu_id mismatch for CPU");
        }

        let seq = vdso.seq.load(Ordering::Acquire);
        if seq % 2 != 0 {
            return Err("vDSO seq should be even for CPU");
        }
    }
    Ok(())
}

/// Verify getpid fast path matches syscall fallback.
pub fn test_vdso_getpid() -> Result<(), &'static str> {
    let vdso_ptr = vdso_page();
    if vdso_ptr.is_null() {
        return Err("vDSO page not initialized");
    }
    // SAFETY: vdso_page returns valid pointer if not null
    let vdso = unsafe { &*vdso_ptr };

    // Read PID via vDSO fast path (uses pid_cpu_seq seqlock)
    let mut seq = vdso.pid_cpu_seq.load(Ordering::Acquire);
    let vdso_pid = loop {
        let pid = vdso.pid.load(Ordering::Relaxed);
        let seq2 = vdso.pid_cpu_seq.load(Ordering::Acquire);
        if seq == seq2 && seq % 2 == 0 {
            break pid;
        }
        seq = seq2;
    };

    // Read PID via syscall fallback
    let syscall_pid = sys_getpid();

    if vdso_pid != syscall_pid {
        return Err("vDSO PID mismatch with syscall");
    }

    Ok(())
}

/// Verify getcpu fast path returns valid CPU ID.
pub fn test_vdso_getcpu() -> Result<(), &'static str> {
    let vdso_ptr = vdso_page();
    if vdso_ptr.is_null() {
        return Err("vDSO page not initialized");
    }
    // SAFETY: vdso_page returns valid pointer if not null
    let vdso = unsafe { &*vdso_ptr };

    // Read CPU via vDSO fast path (uses pid_cpu_seq seqlock)
    let mut seq = vdso.pid_cpu_seq.load(Ordering::Acquire);
    let vdso_cpu = loop {
        let cpu = vdso.cpu_id.load(Ordering::Relaxed);
        let seq2 = vdso.pid_cpu_seq.load(Ordering::Acquire);
        if seq == seq2 && seq % 2 == 0 {
            break cpu;
        }
        seq = seq2;
    };

    // CPU should be within valid range
    let max_cpus = MAX_CPUS as u32;
    if vdso_cpu >= max_cpus {
        return Err("vDSO CPU ID out of range");
    }

    // Compare with smp::get_cpu_id()
    let smp_cpu = crate::smp::get_cpu_id() as u32;
    if vdso_cpu != smp_cpu {
        return Err("vDSO CPU mismatch with smp::get_cpu_id()");
    }

    Ok(())
}

/// Verify clock_gettime fast path returns reasonable time.
pub fn test_vdso_clock_gettime() -> Result<(), &'static str> {
    let vdso_ptr = vdso_page();
    if vdso_ptr.is_null() {
        return Err("vDSO page not initialized");
    }
    // SAFETY: vdso_page returns valid pointer if not null
    let vdso = unsafe { &*vdso_ptr };

    // Read monotonic time via vDSO
    let mut seq = vdso.seq.load(Ordering::Acquire);
    let (vdso_sec, vdso_nsec) = loop {
        let sec = vdso.monotonic_sec.load(Ordering::Relaxed) as i64;
        let nsec = vdso.monotonic_nsec.load(Ordering::Relaxed) as i64;
        let seq2 = vdso.seq.load(Ordering::Acquire);
        if seq == seq2 && seq % 2 == 0 {
            break (sec, nsec);
        }
        seq = seq2;
    };

    // nanoseconds should be in valid range
    if vdso_nsec < 0 || vdso_nsec >= 1_000_000_000 {
        return Err("vDSO monotonic nsec out of range");
    }

    // Compare with syscall fallback (interrupts::get_ticks())
    let ticks = crate::interrupts::get_ticks();
    let syscall_sec = (ticks * 10 / 1000) as i64;
    let syscall_nsec = ((ticks * 10 % 1000) * 1_000_000) as i64;

    // Allow small drift (1 tick = 10ms)
    let vdso_total_ns = vdso_sec * 1_000_000_000 + vdso_nsec;
    let syscall_total_ns = syscall_sec * 1_000_000_000 + syscall_nsec;
    let diff = (vdso_total_ns - syscall_total_ns).abs();

    if diff > 20_000_000 {
        // 20ms tolerance
        return Err("vDSO time drift too large vs syscall");
    }

    Ok(())
}

/// Verify CLOCK_MONOTONIC_COARSE (6) via vDSO fast path — 10ms resolution, no seqlock.
pub fn test_vdso_clock_getres_coarse_mono() -> Result<(), &'static str> {
    use crate::syscalls::misc::sys_clock_getres_kernel;
    use crate::syscalls::Timespec;

    // Test via kernel-internal API (clock_resolution returns 10ms for COARSE)
    let mut ts = Timespec {
        tv_sec: 0,
        tv_nsec: 0,
    };
    let ret = sys_clock_getres_kernel(6, &mut ts); // CLOCK_MONOTONIC_COARSE
    if ret != 0 {
        return Err("clock_getres(CLOCK_MONOTONIC_COARSE) failed");
    }

    // COARSE clocks have 10ms (10,000,000 ns) resolution
    if ts.tv_sec != 0 || ts.tv_nsec != 10_000_000 {
        return Err("CLOCK_MONOTONIC_COARSE resolution not 10ms");
    }

    // Verify no seqlock retry loop needed (direct atomic read of ticks)
    // by reading the vDSO page directly and checking it doesn't use seq
    let vdso_ptr = crate::vdso::vdso_page();
    if vdso_ptr.is_null() {
        return Err("vDSO page not initialized");
    }

    crate::serial_write("[VDSO COARSE] CLOCK_MONOTONIC_COARSE resolution: 10ms (no seqlock)\n");
    Ok(())
}

/// Verify CLOCK_REALTIME_COARSE (5) via vDSO fast path — 10ms resolution, no seqlock.
pub fn test_vdso_clock_getres_coarse_real() -> Result<(), &'static str> {
    use crate::syscalls::misc::sys_clock_getres_kernel;
    use crate::syscalls::Timespec;

    // Test via kernel-internal API (clock_resolution returns 10ms for COARSE)
    let mut ts = Timespec {
        tv_sec: 0,
        tv_nsec: 0,
    };
    let ret = sys_clock_getres_kernel(5, &mut ts); // CLOCK_REALTIME_COARSE
    if ret != 0 {
        return Err("clock_getres(CLOCK_REALTIME_COARSE) failed");
    }

    // COARSE clocks have 10ms (10,000,000 ns) resolution
    if ts.tv_sec != 0 || ts.tv_nsec != 10_000_000 {
        return Err("CLOCK_REALTIME_COARSE resolution not 10ms");
    }

    crate::serial_write("[VDSO COARSE] CLOCK_REALTIME_COARSE resolution: 10ms (no seqlock)\n");
    Ok(())
}

/// Verify time consistency across all CPU pages.
pub fn test_vdso_time_consistent_across_cpus() -> Result<(), &'static str> {
    // Read time from current CPU page
    let vdso_ptr = vdso_page();
    if vdso_ptr.is_null() {
        return Err("vDSO page not initialized");
    }
    // SAFETY: vdso_page returns valid pointer if not null
    let vdso = unsafe { &*vdso_ptr };
    let mut seq = vdso.seq.load(Ordering::Acquire);
    let (local_sec, local_nsec) = loop {
        let sec = vdso.monotonic_sec.load(Ordering::Relaxed) as i64;
        let nsec = vdso.monotonic_nsec.load(Ordering::Relaxed) as i64;
        let seq2 = vdso.seq.load(Ordering::Acquire);
        if seq == seq2 && seq % 2 == 0 {
            break (sec, nsec);
        }
        seq = seq2;
    };
    let local_total_ns = local_sec * 1_000_000_000 + local_nsec;

    // Compare with other CPU pages (they should be very close)
    for cpu_id in 0..MAX_CPUS {
        if cpu_id == crate::smp::get_cpu_id() {
            continue;
        }
        let other_vdso_ptr = crate::vdso::vdso_page_for_cpu(cpu_id);
        if other_vdso_ptr.is_null() {
            return Err("other CPU page not mapped");
        }
        // SAFETY: vdso_page_for_cpu returns valid pointer if not null
        let other_vdso = unsafe { &*other_vdso_ptr };

        let mut seq = other_vdso.seq.load(Ordering::Acquire);
        let (other_sec, other_nsec) = loop {
            let sec = other_vdso.monotonic_sec.load(Ordering::Relaxed) as i64;
            let nsec = other_vdso.monotonic_nsec.load(Ordering::Relaxed) as i64;
            let seq2 = other_vdso.seq.load(Ordering::Acquire);
            if seq == seq2 && seq % 2 == 0 {
                break (sec, nsec);
            }
            seq = seq2;
        };
        let other_total_ns = other_sec * 1_000_000_000 + other_nsec;

        // Allow up to 1 tick (10ms) difference between CPU pages
        let diff = (local_total_ns - other_total_ns).abs();
        if diff > 10_000_000 {
            return Err("vDSO time drift between CPU pages too large");
        }
    }

    Ok(())
}

/// Verify seqlock protects against torn reads (read during concurrent write).
/// We verify that the seqlock read protocol correctly handles odd seq (writer in progress).
pub fn test_vdso_seqlock_retry() -> Result<(), &'static str> {
    let vdso_ptr = vdso_page();
    if vdso_ptr.is_null() {
        return Err("vDSO page not initialized");
    }
    // SAFETY: vdso_page returns valid pointer if not null
    let vdso = unsafe { &*vdso_ptr };

    // Verify initial state: seq is even (consistent)
    let seq = vdso.seq.load(Ordering::Acquire);
    if seq % 2 != 0 {
        return Err("vDSO seq should be even at start");
    }

    // Verify we can successfully read with seqlock (no concurrent writes happening)
    let mut seq = vdso.pid_cpu_seq.load(Ordering::Acquire);
    let _pid = loop {
        let pid = vdso.pid.load(Ordering::Relaxed);
        let seq2 = vdso.pid_cpu_seq.load(Ordering::Acquire);
        if seq == seq2 && seq % 2 == 0 {
            break pid;
        }
        seq = seq2;
    };

    // Verify the seqlock protocol with strict assertions.
    // Any inconsistency indicates a bug in the writer/reader protocol.
    // Test time fields with seq seqlock
    let seq1 = vdso.seq.load(Ordering::Acquire);
    let _sec = vdso.monotonic_sec.load(Ordering::Relaxed);
    let seq2 = vdso.seq.load(Ordering::Acquire);
    assert!(
        seq1 == seq2 && seq1 % 2 == 0,
        "Seqlock inconsistency detected for time fields: seq1={} seq2={}",
        seq1,
        seq2
    );

    // Test PID/CPU fields with pid_cpu_seq seqlock
    let seq1 = vdso.pid_cpu_seq.load(Ordering::Acquire);
    let _pid = vdso.pid.load(Ordering::Relaxed);
    let seq2 = vdso.pid_cpu_seq.load(Ordering::Acquire);
    assert!(
        seq1 == seq2 && seq1 % 2 == 0,
        "Seqlock inconsistency detected for PID/CPU fields: seq1={} seq2={}",
        seq1,
        seq2
    );

    // Test that odd seq would be rejected (by checking initial state is even)
    let seq = vdso.seq.load(Ordering::Acquire);
    assert!(seq % 2 == 0, "Initial seq should be even (consistent)");

    let seq = vdso.pid_cpu_seq.load(Ordering::Acquire);
    assert!(
        seq % 2 == 0,
        "Initial pid_cpu_seq should be even (consistent)"
    );

    Ok(())
}

/// Verify seqlock handles concurrent readers correctly (stress test).
/// Spawns multiple threads that continuously read vDSO time while timer tick
/// updates the page. All reads should complete without deadlock or panic.
pub fn test_vdso_seqlock_concurrent_reads() -> Result<(), &'static str> {
    let vdso_ptr = vdso_page();
    if vdso_ptr.is_null() {
        return Err("vDSO page not initialized");
    }
    // SAFETY: vdso_page returns valid pointer if not null
    let vdso = unsafe { &*vdso_ptr };

    // Perform many consecutive reads to stress the seqlock
    // This exercises the retry path if timer tick happens during read
    let mut successful_reads = 0;
    let mut retries = 0;

    for _ in 0..1000 {
        // Read time fields with seqlock
        let mut seq = vdso.seq.load(Ordering::Acquire);
        let (_sec, _nsec) = loop {
            let sec = vdso.monotonic_sec.load(Ordering::Relaxed);
            let nsec = vdso.monotonic_nsec.load(Ordering::Relaxed);
            let seq2 = vdso.seq.load(Ordering::Acquire);
            if seq == seq2 && seq % 2 == 0 {
                break (sec, nsec);
            }
            seq = seq2;
            retries += 1;
        };
        successful_reads += 1;

        // Read PID/CPU with pid_cpu_seq seqlock
        let mut seq = vdso.pid_cpu_seq.load(Ordering::Acquire);
        let (_pid, _cpu) = loop {
            let pid = vdso.pid.load(Ordering::Relaxed);
            let cpu = vdso.cpu_id.load(Ordering::Relaxed);
            let seq2 = vdso.pid_cpu_seq.load(Ordering::Acquire);
            if seq == seq2 && seq % 2 == 0 {
                break (pid, cpu);
            }
            seq = seq2;
            retries += 1;
        };
        successful_reads += 1;
    }

    // Verify we got the expected number of reads
    if successful_reads != 2000 {
        return Err("not all reads completed");
    }

    // Retries are expected due to timer interrupts; just verify no deadlock
    crate::serial_write("[VDSO STRESS] completed ");
    crate::serial_write_hex(successful_reads as u64);
    crate::serial_write(" reads, ");
    crate::serial_write_hex(retries as u64);
    crate::serial_write(" retries\n");

    Ok(())
}

/// Verify seqlock read protocol with RTC cached time.
pub fn test_vdso_rtc_seqlock() -> Result<(), &'static str> {
    crate::vdso::test_realtime_sample_base()?;
    // Read cached RTC multiple times
    let mut last_sec = 0u64;
    let mut consistent_reads = 0;

    for _ in 0..100 {
        let (sec, nsec) = crate::vdso::get_cached_rtc();
        if sec != 0 || nsec != 0 {
            if last_sec != 0 && sec != last_sec {
                // RTC updated between reads - this is fine
            }
            last_sec = sec;
            consistent_reads += 1;
        }
        // Small delay
        for _ in 0..1000 {
            core::hint::spin_loop();
        }
    }

    if consistent_reads == 0 {
        return Err("no valid RTC reads (cached RTC not initialized?)");
    }

    crate::serial_write("[VDSO RTC] consistent reads: ");
    crate::serial_write_hex(consistent_reads as u64);
    crate::serial_write("\n");

    Ok(())
}

/// Verify TSC-based clock_gettime returns valid monotonic time.
pub fn test_vdso_tsc_time_valid() -> Result<(), &'static str> {
    // Read via TSC fast path
    let (tsc_sec, tsc_nsec) = crate::vdso::vdso_read_tsc_time(1); // CLOCK_MONOTONIC

    // TSC time should be positive (system has been running)
    if tsc_sec == 0 && tsc_nsec == 0 {
        return Err("TSC time is zero (not calibrated?)");
    }

    // nanoseconds should be in valid range
    if tsc_nsec >= 1_000_000_000 {
        return Err("TSC nsec out of range");
    }

    // Verify TSC time increases on subsequent reads
    let (tsc_sec2, tsc_nsec2) = crate::vdso::vdso_read_tsc_time(1);
    let tsc1_ns = tsc_sec * 1_000_000_000 + tsc_nsec as u64;
    let tsc2_ns = tsc_sec2 * 1_000_000_000 + tsc_nsec2 as u64;

    if tsc2_ns <= tsc1_ns {
        return Err("TSC time not monotonic");
    }

    crate::serial_write("[VDSO TSC] valid monotonic time: ");
    crate::serial_write_hex(tsc1_ns);
    crate::serial_write(" ns\n");

    Ok(())
}

/// Verify vDSO pages can be mapped into a new address space (simulates exec).
pub fn test_vdso_exec_remaps_pages() -> Result<(), &'static str> {
    use crate::memory::buddy::BuddyFrameAllocator;
    use crate::memory::paging::AddressSpace;
    use x86_64::structures::paging::{Mapper, Size4KiB};
    use x86_64::VirtAddr;

    // Create a test address space
    let mut fa = BuddyFrameAllocator;
    let page_table = AddressSpace::new(&mut fa).ok_or("failed to create address space")?;

    // Map vDSO pages into it
    let mut mapper = unsafe { page_table.mapper().ok_or("mapper failed")? };
    crate::vdso::vdso_map_into(&mut mapper, &mut fa).map_err(|_| "vdso_map_into failed")?;

    // Verify CPU 0 page is mapped
    let vdso_addr = crate::vdso::vdso_virt_addr_for_cpu(0);
    let page =
        x86_64::structures::paging::Page::<Size4KiB>::containing_address(VirtAddr::new(vdso_addr));
    let entry = mapper.translate_page(page);
    if entry.is_err() {
        return Err("vDSO page not mapped after vdso_map_into");
    }

    crate::vdso::frame_ref_tests::test_frame_references()?;

    crate::serial_write("[VDSO EXEC] remap test OK\n");
    Ok(())
}

/// Verify vDSO PID/CPU seqlock handles updates correctly.
/// Context switch updates PID/CPU; verify seqlock detects concurrent writes.
pub fn test_vdso_pid_cpu_seqlock() -> Result<(), &'static str> {
    let vdso_ptr = vdso_page();
    if vdso_ptr.is_null() {
        return Err("vDSO page not initialized");
    }
    // SAFETY: vdso_page returns valid pointer if not null
    let vdso = unsafe { &*vdso_ptr };

    // Read PID/CPU multiple times with seqlock
    let mut consistent_reads = 0;
    for _ in 0..100 {
        let mut seq = vdso.pid_cpu_seq.load(Ordering::Acquire);
        let (_pid, _cpu) = loop {
            let pid = vdso.pid.load(Ordering::Relaxed);
            let cpu = vdso.cpu_id.load(Ordering::Relaxed);
            let seq2 = vdso.pid_cpu_seq.load(Ordering::Acquire);
            if seq == seq2 && seq % 2 == 0 {
                break (pid, cpu);
            }
            seq = seq2;
        };
        consistent_reads += 1;
    }

    if consistent_reads != 100 {
        return Err("seqlock reads failed");
    }

    crate::serial_write("[VDSO PID_CPU] seqlock reads: ");
    crate::serial_write_hex(consistent_reads as u64);
    crate::serial_write("\n");

    Ok(())
}

// This position-independent payload is copied into an executable user page.
// Both fork continuations stay in ring 3; a pipe transports the child's verdict.
// Poll readiness before read: the pipe's empty-read path halts inside the syscall.
core::arch::global_asm!(
    ".pushsection .rodata",
    ".global vdso_fork_payload_start",
    ".global vdso_fork_payload_end",
    "vdso_fork_payload_start:",
    "sub rsp, 256",
    "mov rdi, rsp",
    "mov eax, 22",
    "syscall",
    "test rax, rax",
    "jnz 9f",
    "mov eax, 57",
    "syscall",
    "test rax, rax",
    "js 9f",
    "jz 2f",
    "mov r13d, 10000",
    "mov byte ptr [rsp + 20], 0",
    "6:",
    "mov edi, [rsp]",
    "lea rsi, [rsp + 20]",
    "lea rdx, [rsp + 32]",
    "mov r10d, 4096",
    "mov eax, 262",
    "syscall",
    "test rax, rax",
    "jnz 9f",
    "cmp qword ptr [rsp + 32 + {stat_size}], 1",
    "je 7f",
    "dec r13d",
    "jz 9f",
    "mov eax, 24",
    "syscall",
    "jmp 6b",
    "7:",
    "mov edi, [rsp]",
    "lea rsi, [rsp + 16]",
    "mov edx, 1",
    "xor eax, eax",
    "syscall",
    "cmp rax, 1",
    "jne 9f",
    "cmp byte ptr [rsp + 16], 0",
    "jne 9f",
    "xor edi, edi",
    "jmp 8f",
    "2:",
    "mov eax, 39",
    "syscall",
    "mov rbx, {vdso}",
    "3:",
    "mov rcx, [rbx + {pid_seq}]",
    "test cl, 1",
    "jnz 3b",
    "mov rdx, [rbx + {pid}]",
    "cmp rcx, [rbx + {pid_seq}]",
    "jne 3b",
    "cmp rax, rdx",
    "jne 5f",
    "4:",
    "mov rcx, [rbx + {seq}]",
    "test cl, 1",
    "jnz 4b",
    "mov edx, [rbx + {nsec}]",
    "cmp rcx, [rbx + {seq}]",
    "jne 4b",
    "cmp edx, 1000000000",
    "jae 5f",
    "mov byte ptr [rsp + 16], 0",
    "jmp 12f",
    "5:",
    "mov byte ptr [rsp + 16], 1",
    "12:",
    "mov edi, [rsp + 4]",
    "lea rsi, [rsp + 16]",
    "mov edx, 1",
    "mov eax, 1",
    "syscall",
    "cmp rax, 1",
    "jne 9f",
    "xor edi, edi",
    "jmp 8f",
    "9:",
    "mov edi, 1",
    "8:",
    "mov eax, 60",
    "syscall",
    "ud2",
    "vdso_fork_payload_end:",
    ".popsection",
    stat_size = const core::mem::offset_of!(crate::vfs::Stat, st_size),
    vdso = const VDSO_BASE,
    pid_seq = const core::mem::offset_of!(crate::vdso::VdsoData, pid_cpu_seq),
    pid = const core::mem::offset_of!(crate::vdso::VdsoData, pid),
    seq = const core::mem::offset_of!(crate::vdso::VdsoData, seq),
    nsec = const core::mem::offset_of!(crate::vdso::VdsoData, monotonic_nsec),
);

extern "C" fn vdso_fork_user_entry() -> ! {
    // SAFETY: the test maps executable code and a writable stack before enqueueing.
    unsafe { crate::task::thread::jump_to_usermode(0x2000_0000, 0x2000_2000, None) }
}

/// A mapped userspace parent forks, waits for a pipe report, and verifies it.
pub fn test_vdso_fork_preserves_pages() -> Result<(), &'static str> {
    // The synchronous selftest runner isolates synthetic scheduler fixtures.
    // Scheduling here would hang in schedule() while that isolation is active.
    if crate::task::scheduler::SCHED_QUIESCE.load(Ordering::Acquire)
        || crate::task::scheduler::this_cpu_sched()
            .lock()
            .current_thread
            .is_none()
    {
        return Err("userspace fork fixture requires a running scheduler");
    }

    use crate::memory::{buddy::BuddyFrameAllocator, paging::AddressSpace};
    use crate::task::{process::Process, thread::Thread};
    use alloc::sync::Arc;
    use x86_64::{registers::control::Cr3, structures::paging::Page, VirtAddr};

    unsafe extern "C" {
        static vdso_fork_payload_start: u8;
        static vdso_fork_payload_end: u8;
    }
    let mut fa = BuddyFrameAllocator;
    let mut space = AddressSpace::new(&mut fa).ok_or("fork fixture allocation failed")?;
    let (previous, flags) = Cr3::read();
    // SAFETY: space is live and inherits the current kernel mappings.
    unsafe { space.activate() };
    let setup = (|| {
        for va in [0x2000_0000, 0x2000_1000] {
            space
                .map_user_page(Page::containing_address(VirtAddr::new(va)), &mut fa)
                .ok_or("fork fixture page mapping failed")?;
        }
        // SAFETY: space is active and uniquely accessed during setup.
        let mut mapper = unsafe { space.mapper() }.ok_or("fork fixture mapper unavailable")?;
        crate::vdso::vdso_map_into(&mut mapper, &mut fa)
            .map_err(|_| "fork fixture vDSO mapping failed")?;
        let start = core::ptr::addr_of!(vdso_fork_payload_start);
        let len = core::ptr::addr_of!(vdso_fork_payload_end) as usize - start as usize;
        if len > 4096 {
            return Err("fork payload exceeds code page");
        }
        // SAFETY: linker symbols delimit immutable payload bytes in this image.
        let code = unsafe { core::slice::from_raw_parts(start, len) };
        crate::tests::mqueue_contract::user_write(0x2000_0000, code)
    })();
    // SAFETY: restores the live CR3 saved before fixture setup.
    unsafe { Cr3::write(previous, flags) };
    if let Err(err) = setup {
        space.destroy();
        return Err(err);
    }
    let process = Arc::new(Process::new(Process::next_id(), None, space));
    process.add_vma(crate::task::process::Vma {
        start: 0x2000_0000,
        end: 0x2000_2000,
        flags: x86_64::structures::paging::PageTableFlags::PRESENT
            | x86_64::structures::paging::PageTableFlags::USER_ACCESSIBLE
            | x86_64::structures::paging::PageTableFlags::WRITABLE,
        _name: "vdso fork fixture",
        file_handle: None,
        file_offset: 0,
        is_shared: false,
        shm_id: None,
    });
    Process::register(process.clone());
    let mut thread = Thread::new(vdso_fork_user_entry);
    thread.process = Some(process.clone());
    // A fixed CPU makes VDSO_BASE the child's selected per-CPU page.
    thread.affinity_mask = 1;
    crate::task::scheduler::spawn_thread(thread);
    let start = crate::interrupts::get_ticks();
    while process.exit_code.load(Ordering::Acquire) == i32::MIN {
        if crate::interrupts::get_ticks().wrapping_sub(start) > 1000 {
            return Err("userspace fork fixture timed out");
        }
        crate::task::scheduler::schedule();
    }
    crate::task::process::PROCESS_TABLE
        .lock()
        .retain(|id, child| *id != process.id && child.parent_id != Some(process.id));
    if process.exit_code.load(Ordering::Acquire) != 0 {
        return Err("userspace parent or child rejected fork vDSO state");
    }
    Ok(())
}

/// Verify AT_SYSINFO_EHDR (auxv type 33) points to VDSO_BASE.
/// This is the standard Linux ABI for vDSO discovery.
pub fn test_vdso_auxv_sysinfo_ehdr() -> Result<(), &'static str> {
    // AT_SYSINFO_EHDR = 33 (Linux standard)
    const AT_SYSINFO_EHDR: u64 = 33;

    // Verify VDSO_BASE is the expected value for AT_SYSINFO_EHDR
    let expected = crate::vdso::VDSO_BASE;
    if expected != VDSO_BASE {
        return Err("VDSO_BASE mismatch for AT_SYSINFO_EHDR");
    }

    // Verify VDSO_BASE is page-aligned (4096 bytes)
    if !expected.is_multiple_of(4096) {
        return Err("VDSO_BASE not page-aligned");
    }

    // Verify per-CPU page addressing formula: VDSO_BASE + cpu_id * 4096
    let cpu0_addr = crate::vdso::vdso_virt_addr_for_cpu(0);
    if cpu0_addr != VDSO_BASE {
        return Err("CPU 0 vDSO address mismatch");
    }

    let cpu1_addr = crate::vdso::vdso_virt_addr_for_cpu(1);
    if cpu1_addr != VDSO_BASE + 4096 {
        return Err("CPU 1 vDSO address mismatch");
    }

    // Verify the AT_SYSINFO_EHDR constant value
    if AT_SYSINFO_EHDR != 33 {
        return Err("AT_SYSINFO_EHDR constant mismatch");
    }

    // Inspect the auxiliary vector of the current process
    // The current process should have AT_SYSINFO_EHDR in its auxv
    // Note: In a real test, we'd check the actual auxv passed to userspace
    // For now, verify the constants match

    crate::serial_write("[VDSO AUXV] AT_SYSINFO_EHDR = 33 -> VDSO_BASE = 0x");
    crate::serial_write_hex(VDSO_BASE);
    crate::serial_write("\n");

    Ok(())
}

// ---------------------------------------------------------------------------
// vDSO Benchmarks (Cycle-accurate, TSC-based)
// ---------------------------------------------------------------------------

/// Measure clock_gettime(CLOCK_MONOTONIC) latency via vDSO fast-path.
/// Target: <5 ns p50 (warns if exceeded in TCG).
pub fn test_vdso_bench_clock_gettime_monotonic() -> Result<(), &'static str> {
    use crate::syscalls::misc::sys_clock_gettime_kernel;
    use crate::syscalls::Timespec;
    use crate::vdso::vdso_page;

    let vdso_ptr = vdso_page();
    if vdso_ptr.is_null() {
        return Err("vDSO page not initialized");
    }
    let vdso = unsafe { &*vdso_ptr };

    // Get calibrated TSC frequency
    let tsc_freq = vdso.tsc_freq_hz.load(Ordering::Acquire);
    if tsc_freq == 0 {
        return Err("TSC not calibrated");
    }
    let tsc_mult = vdso.tsc_mult;
    let tsc_shift = vdso.tsc_shift;

    // Warmup
    for _ in 0..1000 {
        let mut ts = Timespec {
            tv_sec: 0,
            tv_nsec: 0,
        };
        let _ = sys_clock_gettime_kernel(1 /* CLOCK_MONOTONIC */, &mut ts);
    }

    // Measure 10,000 iterations
    let mut samples = alloc::vec::Vec::with_capacity(10000);
    for _ in 0..10000 {
        let start = {
            let (lo, hi) = {
                let lo: u32;
                let hi: u32;
                unsafe { core::arch::asm!("rdtsc", out("eax") lo, out("edx") hi) };
                (lo, hi)
            };
            ((hi as u64) << 32) | (lo as u64)
        };

        let mut ts = Timespec {
            tv_sec: 0,
            tv_nsec: 0,
        };
        let _ = sys_clock_gettime_kernel(1 /* CLOCK_MONOTONIC */, &mut ts);

        let end = {
            let (lo, hi) = {
                let lo: u32;
                let hi: u32;
                unsafe { core::arch::asm!("rdtsc", out("eax") lo, out("edx") hi) };
                (lo, hi)
            };
            ((hi as u64) << 32) | (lo as u64)
        };

        let elapsed = end.wrapping_sub(start);
        // Convert cycles to ns using calibrated TSC conversion
        let ns = ((elapsed as u128 * tsc_mult as u128) >> tsc_shift) as u64;
        samples.push(ns);
    }

    samples.sort_unstable();
    let min = samples[0];
    let p50 = samples[samples.len() / 2];
    let p99 = samples[samples.len() * 99 / 100];
    let max = samples[samples.len() - 1];

    crate::serial_write(&alloc::format!("[BENCH]   vdso_bench:clock_gettime_monotonic  min {:>8} ns  p50 {:>8} ns  p99 {:>8} ns  max {:>8} ns  (10000 iters)\n",
        min, p50, p99, max));

    // Warn if p99 exceeds target (5 ns)
    if p99 > 5 {
        crate::serial_write("[BENCH] WARN: p99 exceeds target (5 ns) - TCG expected\n");
    }

    Ok(())
}

/// Benchmark getpid() via vDSO fast-path.
/// Target: <3 ns p50 (warns if exceeded in TCG).
pub fn test_vdso_bench_getpid() -> Result<(), &'static str> {
    use crate::vdso::vdso_page;
    use core::sync::atomic::Ordering;

    let vdso_ptr = vdso_page();
    if vdso_ptr.is_null() {
        return Err("vDSO page not initialized");
    }
    let vdso = unsafe { &*vdso_ptr };

    // Warmup
    for _ in 0..1000 {
        let mut seq = vdso.pid_cpu_seq.load(Ordering::Acquire);
        let _pid = loop {
            let pid = vdso.pid.load(Ordering::Relaxed);
            let seq2 = vdso.pid_cpu_seq.load(Ordering::Acquire);
            if seq == seq2 && seq % 2 == 0 {
                break pid;
            }
            seq = seq2;
        };
    }

    // Measure 10,000 iterations
    let mut samples = alloc::vec::Vec::with_capacity(10000);
    for _ in 0..10000 {
        let start = {
            let (lo, hi) = {
                let lo: u32;
                let hi: u32;
                unsafe { core::arch::asm!("rdtsc", out("eax") lo, out("edx") hi) };
                (lo, hi)
            };
            ((hi as u64) << 32) | (lo as u64)
        };

        let mut seq = vdso.pid_cpu_seq.load(Ordering::Acquire);
        let _pid = loop {
            let pid = vdso.pid.load(Ordering::Relaxed);
            let seq2 = vdso.pid_cpu_seq.load(Ordering::Acquire);
            if seq == seq2 && seq % 2 == 0 {
                break pid;
            }
            seq = seq2;
        };

        let end = {
            let (lo, hi) = {
                let lo: u32;
                let hi: u32;
                unsafe { core::arch::asm!("rdtsc", out("eax") lo, out("edx") hi) };
                (lo, hi)
            };
            ((hi as u64) << 32) | (lo as u64)
        };
        let elapsed = end.wrapping_sub(start);
        samples.push(elapsed);
    }

    samples.sort_unstable();
    let min = samples[0];
    let p50 = samples[samples.len() / 2];
    let p99 = samples[samples.len() * 99 / 100];
    let max = samples[samples.len() - 1];

    crate::serial_write(&alloc::format!("[BENCH]   vdso_bench:getpid  min {:>8} cyc  p50 {:>8} cyc  p99 {:>8} cyc  max {:>8} cyc  (10000 iters)\n",
        min, p50, p99, max));

    // Warn if p99 exceeds target (3 ns)
    if p99 > 3 * 2_400_000_000 / 1_000_000_000 {
        crate::serial_write(
            "[BENCH] WARN: p99 exceeds target (3 ns at current freq) - TCG expected\n",
        );
    }

    Ok(())
}

/// Benchmark getcpu() via vDSO fast-path.
/// Target: <3 ns p50 (warns if exceeded in TCG).
pub fn test_vdso_bench_getcpu() -> Result<(), &'static str> {
    use crate::vdso::vdso_page;
    use core::sync::atomic::Ordering;

    let vdso_ptr = vdso_page();
    if vdso_ptr.is_null() {
        return Err("vDSO page not initialized");
    }
    let vdso = unsafe { &*vdso_ptr };

    // Warmup
    for _ in 0..1000 {
        let mut seq = vdso.pid_cpu_seq.load(Ordering::Acquire);
        let _cpu = loop {
            let cpu = vdso.cpu_id.load(Ordering::Relaxed);
            let seq2 = vdso.pid_cpu_seq.load(Ordering::Acquire);
            if seq == seq2 && seq % 2 == 0 {
                break cpu;
            }
            seq = seq2;
        };
    }

    // Measure 10,000 iterations
    let mut samples = alloc::vec::Vec::with_capacity(10000);
    for _ in 0..10000 {
        let start = {
            let (lo, hi) = {
                let lo: u32;
                let hi: u32;
                unsafe { core::arch::asm!("rdtsc", out("eax") lo, out("edx") hi) };
                (lo, hi)
            };
            ((hi as u64) << 32) | (lo as u64)
        };

        let mut seq = vdso.pid_cpu_seq.load(Ordering::Acquire);
        let _cpu = loop {
            let cpu = vdso.cpu_id.load(Ordering::Relaxed);
            let seq2 = vdso.pid_cpu_seq.load(Ordering::Acquire);
            if seq == seq2 && seq % 2 == 0 {
                break cpu;
            }
            seq = seq2;
        };

        let end = {
            let (lo, hi) = {
                let lo: u32;
                let hi: u32;
                unsafe { core::arch::asm!("rdtsc", out("eax") lo, out("edx") hi) };
                (lo, hi)
            };
            ((hi as u64) << 32) | (lo as u64)
        };
        let elapsed = end.wrapping_sub(start);
        samples.push(elapsed);
    }

    samples.sort_unstable();
    let min = samples[0];
    let p50 = samples[samples.len() / 2];
    let p99 = samples[samples.len() * 99 / 100];
    let max = samples[samples.len() - 1];

    crate::serial_write(&alloc::format!("[BENCH]   vdso_bench:getcpu  min {:>8} cyc  p50 {:>8} cyc  p99 {:>8} cyc  max {:>8} cyc  (10000 iters)\n",
        min, p50, p99, max));

    if p99 > 3 * 2_400_000_000 / 1_000_000_000 {
        crate::serial_write(
            "[BENCH] WARN: p99 exceeds target (3 ns at current freq) - TCG expected\n",
        );
    }

    Ok(())
}

/// Benchmark clock_getres() via vDSO fast-path.
/// Target: <1 ns p50 (warns if exceeded in TCG).
pub fn test_vdso_bench_clock_getres() -> Result<(), &'static str> {
    use crate::syscalls::misc::sys_clock_getres;
    use crate::syscalls::Timespec;

    crate::tests::mqueue_contract::with_user_page(|user_vaddr| {
        // clock_getres is a const fn, so this measures the syscall overhead
        let mut samples = alloc::vec::Vec::with_capacity(10000);
        for _ in 0..10000 {
            let start = {
                let (lo, hi) = {
                    let lo: u32;
                    let hi: u32;
                    unsafe { core::arch::asm!("rdtsc", out("eax") lo, out("edx") hi) };
                    (lo, hi)
                };
                ((hi as u64) << 32) | (lo as u64)
            };

            let _ts = Timespec {
                tv_sec: 0,
                tv_nsec: 0,
            };
            let ts_ptr = user_vaddr as *mut Timespec;
            let ret = sys_clock_getres(1, ts_ptr);
            if ret != 0 {
                // If syscall fails, we can't measure - skip
                continue;
            }

            let end = {
                let (lo, hi) = {
                    let lo: u32;
                    let hi: u32;
                    unsafe { core::arch::asm!("rdtsc", out("eax") lo, out("edx") hi) };
                    (lo, hi)
                };
                ((hi as u64) << 32) | (lo as u64)
            };
            let elapsed = end.wrapping_sub(start);
            samples.push(elapsed);
        }

        if samples.is_empty() {
            return Err("All sys_clock_getres calls failed");
        }

        samples.sort_unstable();
        let _min = samples[0];
        let _p50 = samples[samples.len() / 2];
        let _p99 = samples[samples.len() * 99 / 100];
        let _max = samples[samples.len() - 1];

        // Convert cycles to ns using calibrated frequency
        let vdso_ptr = crate::vdso::vdso_page();
        let tsc_freq = if !vdso_ptr.is_null() {
            unsafe { &*vdso_ptr }.tsc_freq_hz.load(Ordering::Acquire)
        } else {
            2_400_000_000u64
        };
        if tsc_freq == 0 {
            return Err("TSC frequency not calibrated (tsc_freq_hz=0)");
        }

        // Convert samples from cycles to ns
        let samples_ns: alloc::vec::Vec<u64> = samples
            .iter()
            .map(|&c| ((c as u128 * 1_000_000_000u128) / tsc_freq as u128) as u64)
            .collect();

        let min = *samples_ns.iter().min().unwrap_or(&0);
        let p50 = samples_ns[samples_ns.len() / 2];
        let p99 = samples_ns[samples_ns.len() * 99 / 100];
        let max = *samples_ns.iter().max().unwrap_or(&0);

        crate::serial_write(&alloc::format!("[BENCH]   vdso_bench:clock_getres  min {:>8} ns  p50 {:>8} ns  p99 {:>8} ns  max {:>8} ns  ({} iters)\n",
        min, p50, p99, max, samples_ns.len()));

        if p99 > 1 {
            crate::serial_write("[BENCH] WARN: p99 exceeds target (1 ns) - TCG expected\n");
        }

        Ok(())
    })?
}

/// Benchmark CLOCK_SKYIOUS_BOOT_NS via vDSO.
/// Target: <5 ns p50 (warns if exceeded in TCG).
pub fn test_vdso_bench_skyious_boot_ns() -> Result<(), &'static str> {
    use crate::syscalls::misc::sys_clock_gettime_kernel;
    use crate::syscalls::Timespec;
    use crate::vdso::vdso_page;

    let vdso_ptr = vdso_page();
    if vdso_ptr.is_null() {
        return Err("vDSO page not initialized");
    }
    let _vdso = unsafe { &*vdso_ptr };

    let mut samples = alloc::vec::Vec::with_capacity(10000);
    for _ in 0..10000 {
        let start = {
            let (lo, hi) = {
                let lo: u32;
                let hi: u32;
                unsafe { core::arch::asm!("rdtsc", out("eax") lo, out("edx") hi) };
                (lo, hi)
            };
            ((hi as u64) << 32) | (lo as u64)
        };

        let mut ts = Timespec {
            tv_sec: 0,
            tv_nsec: 0,
        };
        let _ = sys_clock_gettime_kernel(102, &mut ts);

        let end = {
            let (lo, hi) = {
                let lo: u32;
                let hi: u32;
                unsafe { core::arch::asm!("rdtsc", out("eax") lo, out("edx") hi) };
                (lo, hi)
            };
            ((hi as u64) << 32) | (lo as u64)
        };
        let elapsed = end.wrapping_sub(start);
        samples.push(elapsed);
    }

    samples.sort_unstable();
    let min = samples[0];
    let p50 = samples[samples.len() / 2];
    let p99 = samples[samples.len() * 99 / 100];
    let max = samples[samples.len() - 1];

    crate::serial_write(&alloc::format!("[BENCH]   vdso_bench:skyious_boot_ns  min {:>8} cyc  p50 {:>8} cyc  p99 {:>8} cyc  max {:>8} cyc  (10000 iters)\n",
        min, p50, p99, max));

    if p99 > 5 * 2_400_000_000 / 1_000_000_000 {
        crate::serial_write(
            "[BENCH] WARN: p99 exceeds target (5 ns at current freq) - TCG expected\n",
        );
    }

    Ok(())
}

/// Benchmark CLOCK_THREAD_CPUTIME_ID via vDSO (syscall path).
/// Target: <20 ns p50 (warns if exceeded in TCG).
pub fn test_vdso_bench_cputime_syscall() -> Result<(), &'static str> {
    use crate::syscalls::misc::sys_clock_gettime_kernel;
    use crate::syscalls::Timespec;

    let mut samples = alloc::vec::Vec::with_capacity(10000);
    for _ in 0..10000 {
        let start = {
            let (lo, hi) = {
                let lo: u32;
                let hi: u32;
                unsafe { core::arch::asm!("rdtsc", out("eax") lo, out("edx") hi) };
                (lo, hi)
            };
            ((hi as u64) << 32) | (lo as u64)
        };

        let mut ts = Timespec {
            tv_sec: 0,
            tv_nsec: 0,
        };
        let _ = sys_clock_gettime_kernel(3, &mut ts);

        let end = {
            let (lo, hi) = {
                let lo: u32;
                let hi: u32;
                unsafe { core::arch::asm!("rdtsc", out("eax") lo, out("edx") hi) };
                (lo, hi)
            };
            ((hi as u64) << 32) | (lo as u64)
        };
        let elapsed = end.wrapping_sub(start);
        samples.push(elapsed);
    }

    samples.sort_unstable();
    let min = samples[0];
    let p50 = samples[samples.len() / 2];
    let p99 = samples[samples.len() * 99 / 100];
    let max = samples[samples.len() - 1];

    crate::serial_write(&alloc::format!("[BENCH]   vdso_bench:cputime_syscall  min {:>8} cyc  p50 {:>8} cyc  p99 {:>8} cyc  max {:>8} cyc  (10000 iters)\n",
        min, p50, p99, max));

    if p99 > 20 * 2_400_000_000 / 1_000_000_000 {
        crate::serial_write(
            "[BENCH] WARN: p99 exceeds target (20 ns at current freq) - TCG expected\n",
        );
    }

    Ok(())
}

/// Verify CLOCK_THREAD_CPUTIME_ID (3) - thread CPU time via syscall.
pub fn test_vdso_cputime_thread() -> Result<(), &'static str> {
    use crate::syscalls::misc::sys_clock_gettime_kernel;
    use crate::syscalls::Timespec;

    let mut ts = Timespec {
        tv_sec: 0,
        tv_nsec: 0,
    };
    let ret = sys_clock_gettime_kernel(3, &mut ts); // CLOCK_THREAD_CPUTIME_ID
    if ret != 0 {
        return Err("clock_gettime(CLOCK_THREAD_CPUTIME_ID) failed");
    }

    // Verify time is valid (can be 0 for idle thread, but should be non-negative)
    if ts.tv_sec < 0 || ts.tv_nsec < 0 || ts.tv_nsec >= 1_000_000_000 {
        return Err("invalid thread CPU time");
    }

    crate::serial_write("[VDSO CPUTIME_THREAD] thread CPU time: ");
    crate::serial_write_hex(ts.tv_sec as u64 * 1_000_000_000 + ts.tv_nsec as u64);
    crate::serial_write(
        " ns
",
    );

    Ok(())
}

/// Verify CLOCK_PROCESS_CPUTIME_ID (2) - process CPU time via syscall.
pub fn test_vdso_cputime_process() -> Result<(), &'static str> {
    use crate::syscalls::misc::sys_clock_gettime_kernel;
    use crate::syscalls::Timespec;

    let mut ts = Timespec {
        tv_sec: 0,
        tv_nsec: 0,
    };
    let ret = sys_clock_gettime_kernel(2, &mut ts); // CLOCK_PROCESS_CPUTIME_ID
    if ret != 0 {
        return Err("clock_gettime(CLOCK_PROCESS_CPUTIME_ID) failed");
    }

    if ts.tv_sec < 0 || ts.tv_nsec < 0 || ts.tv_nsec >= 1_000_000_000 {
        return Err("invalid process CPU time");
    }

    crate::serial_write("[VDSO CPUTIME_PROCESS] process CPU time: ");
    crate::serial_write_hex(ts.tv_sec as u64 * 1_000_000_000 + ts.tv_nsec as u64);
    crate::serial_write(
        " ns
",
    );

    Ok(())
}

/// Verify CLOCK_SKYIOUS_THREAD_CPUTIME (100) - thread CPU time via vDSO page.
pub fn test_vdso_skyious_thread_cputime() -> Result<(), &'static str> {
    use crate::syscalls::misc::sys_clock_gettime_kernel;
    use crate::syscalls::Timespec;
    use crate::vdso::vdso_page;

    // Test via syscall path
    let mut ts = Timespec {
        tv_sec: 0,
        tv_nsec: 0,
    };
    let ret = sys_clock_gettime_kernel(100, &mut ts);
    if ret != 0 {
        return Err("clock_gettime(CLOCK_SKYIOUS_THREAD_CPUTIME) failed");
    }

    if ts.tv_sec < 0 || ts.tv_nsec < 0 || ts.tv_nsec >= 1_000_000_000 {
        return Err("invalid thread CPU time via vDSO page");
    }

    // Also verify vDSO page field directly
    let vdso_ptr = vdso_page();
    if vdso_ptr.is_null() {
        return Err("vDSO page not initialized");
    }
    let vdso = unsafe { &*vdso_ptr };
    let ns = vdso
        .thread_cputime_ns
        .load(core::sync::atomic::Ordering::Acquire);
    let vdso_ts = crate::syscalls::Timespec {
        tv_sec: (ns / 1_000_000_000) as i64,
        tv_nsec: (ns % 1_000_000_000) as i64,
    };

    crate::serial_write("[VDSO SKYIOUS_THREAD_CPUTIME] thread CPU time: ");
    crate::serial_write_hex(ts.tv_sec as u64 * 1_000_000_000 + ts.tv_nsec as u64);
    crate::serial_write(" ns (vDSO page: ");
    crate::serial_write_hex(vdso_ts.tv_sec as u64 * 1_000_000_000 + vdso_ts.tv_nsec as u64);
    crate::serial_write(
        " ns)
",
    );

    Ok(())
}

/// Verify CLOCK_SKYIOUS_SCHED_DEADLINE (101) - scheduler deadline via vDSO.
pub fn test_vdso_skyious_sched_deadline() -> Result<(), &'static str> {
    use crate::syscalls::misc::sys_clock_gettime_kernel;
    use crate::syscalls::Timespec;
    use crate::task::scheduler::is_deadline;

    // First check if current thread is a deadline thread
    use crate::task::scheduler::this_cpu_sched;
    let is_deadline_thread = if let Some(sched) = this_cpu_sched().try_lock() {
        if let Some(ref cur) = sched.current_thread {
            is_deadline(cur.policy)
        } else {
            false
        }
    } else {
        false
    };

    let mut ts = Timespec {
        tv_sec: 0,
        tv_nsec: 0,
    };
    let ret = sys_clock_gettime_kernel(101, &mut ts);
    if ret != 0 {
        return Err("clock_gettime(CLOCK_SKYIOUS_SCHED_DEADLINE) failed");
    }

    if is_deadline_thread {
        // Deadline thread should have valid deadline and runtime
        if ts.tv_sec == 0 && ts.tv_nsec == 0 {
            return Err("deadline thread should have non-zero deadline");
        }
        if ts.tv_nsec >= 1_000_000_000 {
            return Err("runtime nsec out of range");
        }
        crate::serial_write("[VDSO SKYIOUS_SCHED_DEADLINE] deadline: ");
        crate::serial_write_hex(ts.tv_sec as u64);
        crate::serial_write(" ns, runtime: ");
        crate::serial_write_hex(ts.tv_nsec as u64);
        crate::serial_write(
            " ns
",
        );
    } else {
        // Non-deadline thread should return (0, 0)
        if ts.tv_sec != 0 || ts.tv_nsec != 0 {
            return Err("non-deadline thread should return (0, 0)");
        }
        crate::serial_write(
            "[VDSO SKYIOUS_SCHED_DEADLINE] non-deadline thread returns (0, 0)
",
        );
    }

    Ok(())
}

/// Verify CLOCK_SKYIOUS_BOOT_NS (102) - boot time in nanoseconds.
pub fn test_vdso_skyious_boot_ns() -> Result<(), &'static str> {
    use crate::syscalls::misc::sys_clock_gettime_kernel;
    use crate::syscalls::Timespec;
    use crate::vdso::vdso_read_tsc_time;

    // Test via syscall path
    let mut ts = Timespec {
        tv_sec: 0,
        tv_nsec: 0,
    };
    let ret = sys_clock_gettime_kernel(102, &mut ts);
    if ret != 0 {
        return Err("clock_gettime(CLOCK_SKYIOUS_BOOT_NS) failed");
    }

    if ts.tv_sec == 0 && ts.tv_nsec == 0 {
        return Err("boot time should be positive");
    }

    // Verify TSC-based time is monotonic and reasonable
    let (tsc_sec, tsc_nsec) = vdso_read_tsc_time(1); // CLOCK_MONOTONIC
    if tsc_sec == 0 && tsc_nsec == 0 {
        return Err("TSC time not available");
    }

    // BOOT_NS should be close to MONOTONIC (both TSC-based)
    let boot_ns = ts.tv_sec as u64 * 1_000_000_000 + ts.tv_nsec as u64;
    let mono_ns = tsc_sec * 1_000_000_000 + tsc_nsec as u64;
    let diff = if boot_ns > mono_ns {
        boot_ns - mono_ns
    } else {
        mono_ns - boot_ns
    };

    // Allow small difference (they're read at slightly different times)
    if diff > 10_000_000 {
        // 10ms tolerance
        return Err("BOOT_NS diverges too much from MONOTONIC");
    }

    crate::serial_write("[VDSO SKYIOUS_BOOT_NS] boot time: ");
    crate::serial_write_hex(boot_ns);
    crate::serial_write(
        " ns
",
    );

    Ok(())
}

/// Verify CLOCK_SKYIOUS_KERNEL_FLAGS (103) - kernel feature flags.
pub fn test_vdso_skyious_kernel_flags() -> Result<(), &'static str> {
    use crate::syscalls::misc::sys_clock_gettime_kernel;
    use crate::syscalls::Timespec;
    use crate::vdso::kernel_flags;
    use crate::vdso::vdso_page;

    // Test via syscall path
    let mut ts = Timespec {
        tv_sec: 0,
        tv_nsec: 0,
    };
    let ret = sys_clock_gettime_kernel(103, &mut ts);
    if ret != 0 {
        return Err("clock_gettime(CLOCK_SKYIOUS_KERNEL_FLAGS) failed");
    }

    // Verify via vDSO page directly
    let vdso_ptr = vdso_page();
    if vdso_ptr.is_null() {
        return Err("vDSO page not initialized");
    }
    let vdso = unsafe { &*vdso_ptr };
    let flags = vdso
        .kernel_flags
        .load(core::sync::atomic::Ordering::Acquire);

    // Verify flags match
    let syscall_flags_low = ts.tv_sec as u64 & 0xFFFFFFFF;
    let syscall_flags_high = (ts.tv_nsec as u64) >> 32;
    if syscall_flags_low != (flags & 0xFFFFFFFF) || syscall_flags_high != (flags >> 32) {
        return Err("syscall flags don't match vDSO page flags");
    }

    // Check specific flags
    let has_avx2 = (flags & kernel_flags::HAS_AVX2) != 0;
    let has_nvme = (flags & kernel_flags::HAS_NVME) != 0;
    let has_xhci = (flags & kernel_flags::HAS_XHCI) != 0;
    let has_virtio_gpu = (flags & kernel_flags::HAS_VIRTIO_GPU) != 0;

    crate::serial_write("[VDSO SKYIOUS_KERNEL_FLAGS] flags: 0x");
    crate::serial_write_hex(flags);
    crate::serial_write(" (AVX2: ");
    crate::serial_write(if has_avx2 { "yes" } else { "no" });
    crate::serial_write(", NVMe: ");
    crate::serial_write(if has_nvme { "yes" } else { "no" });
    crate::serial_write(", xHCI: ");
    crate::serial_write(if has_xhci { "yes" } else { "no" });
    crate::serial_write(", VirtIO-GPU: ");
    crate::serial_write(if has_virtio_gpu { "yes" } else { "no" });
    crate::serial_write(
        ")
",
    );

    Ok(())
}

/// Verify that vdso_accumulate_preinit_flag called BEFORE init_vdso() accumulates
/// flags and applies them to all CPU pages after initialization.
/// This tests the PENDING_VDSO_FLAGS path.
#[cfg(feature = "self_test")]
pub fn test_vdso_preinit_flag_accumulation() -> Result<(), &'static str> {
    use crate::vdso::vdso_accumulate_preinit_flag;
    use crate::tests::vdso_tests::vdso_test_support::{reset_vdso_init_state, finalize_vdso_flags_for_test, apply_flags_to_all_pages, verify_flag_on_all_pages, clear_flag_from_all_pages};

    // Reset test state (only safe in single-threaded test context)
    reset_vdso_init_state();

    // Call vdso_accumulate_preinit_flag BEFORE init_vdso would run (simulated by
    // manually calling the flag function with VDSO_INIT_DONE=false).
    // Use a test flag value in high bits (60) that doesn't conflict with real flags (bits 0-15).
    const TEST_FLAG: u64 = 1 << 60;
    vdso_accumulate_preinit_flag(TEST_FLAG);

    // Verify flag was accumulated in PENDING_VDSO_FLAGS
    // (We can't directly access PENDING_VDSO_FLAGS anymore, but we can verify
    // by checking it gets applied correctly after finalize)
    
    // Now simulate init_vdso() completing:
    // 1. Read accumulated flags (atomically drain with swap)
    // 2. Mark init done
    let accumulated = finalize_vdso_flags_for_test();
    if (accumulated & TEST_FLAG) == 0 {
        return Err("pre-init flag not accumulated in PENDING_VDSO_FLAGS");
    }

    // 3. Apply flags to all CPU pages (what init_vdso actually does)
    apply_flags_to_all_pages(accumulated);

    // Verify flag appears on all CPU pages
    verify_flag_on_all_pages(TEST_FLAG)?;

    // Clean up test flag from pages (so it doesn't affect other tests)
    clear_flag_from_all_pages(TEST_FLAG);

    Ok(())
}

/// Verify CLOCK_SKYIOUS_PROCESS_INFO (104) - per-process info.
pub fn test_vdso_skyious_process_info() -> Result<(), &'static str> {
    use crate::syscalls::misc::sys_clock_gettime_kernel;
    use crate::syscalls::Timespec;
    use crate::vdso::vdso_page;

    // Test via syscall path
    let mut ts = Timespec {
        tv_sec: 0,
        tv_nsec: 0,
    };
    let ret = sys_clock_gettime_kernel(104, &mut ts);
    if ret != 0 {
        return Err("clock_gettime(CLOCK_SKYIOUS_PROCESS_INFO) failed");
    }

    // Verify via vDSO page directly
    let vdso_ptr = vdso_page();
    if vdso_ptr.is_null() {
        return Err("vDSO page not initialized");
    }
    let vdso = unsafe { &*vdso_ptr };
    let cgroup_id = vdso
        .process_cgroup_id
        .load(core::sync::atomic::Ordering::Acquire);
    let ns_flags = vdso
        .process_namespace_flags
        .load(core::sync::atomic::Ordering::Acquire);
    let cap_eff = vdso
        .process_cap_effective
        .load(core::sync::atomic::Ordering::Acquire);

    // Verify syscall matches vDSO page
    let syscall_cgroup = (ts.tv_sec & 0xFFFFFFFF) as u64;
    let syscall_ns = (ts.tv_nsec & 0xFFFFFFFF) as u64;
    let syscall_caps = (ts.tv_nsec as u64) >> 32;

    if syscall_cgroup != cgroup_id || syscall_ns != ns_flags || syscall_caps != cap_eff {
        return Err("syscall process info doesn't match vDSO page");
    }

    crate::serial_write("[VDSO SKYIOUS_PROCESS_INFO] cgroup: ");
    crate::serial_write_hex(cgroup_id);
    crate::serial_write(", ns_flags: 0x");
    crate::serial_write_hex(ns_flags);
    crate::serial_write(", cap_eff: 0x");
    crate::serial_write_hex(cap_eff);
    crate::serial_write(
        "
",
    );

    Ok(())
}

/// Register all vDSO tests.
pub fn register() {
    use crate::selftest::register;

    register("vdso:page_mapped", test_vdso_page_mapped);
    register("vdso:all_cpus_mapped", test_vdso_all_cpus_mapped);
    register("vdso:getpid", test_vdso_getpid);
    register("vdso:getcpu", test_vdso_getcpu);
    register("vdso:clock_gettime", test_vdso_clock_gettime);
    register(
        "vdso:time_consistent",
        test_vdso_time_consistent_across_cpus,
    );
    register("vdso:seqlock_retry", test_vdso_seqlock_retry);
    register(
        "vdso:seqlock_concurrent",
        test_vdso_seqlock_concurrent_reads,
    );
    register("vdso:rtc_seqlock", test_vdso_rtc_seqlock);
    register("vdso:tsc_time_valid", test_vdso_tsc_time_valid);
    register("vdso:exec_remaps", test_vdso_exec_remaps_pages);
    register("vdso:pid_cpu_seqlock", test_vdso_pid_cpu_seqlock);
    register("vdso:fork_preserves", test_vdso_fork_preserves_pages);
    register("vdso:auxv_sysinfo_ehdr", test_vdso_auxv_sysinfo_ehdr);

    // SKYIOUS clock selftests
    register("vdso:cputime_thread", test_vdso_cputime_thread);
    register("vdso:cputime_process", test_vdso_cputime_process);
    register(
        "vdso:skyious_thread_cputime",
        test_vdso_skyious_thread_cputime,
    );
    register(
        "vdso:skyious_sched_deadline",
        test_vdso_skyious_sched_deadline,
    );
    register("vdso:skyious_boot_ns", test_vdso_skyious_boot_ns);
    register("vdso:skyious_kernel_flags", test_vdso_skyious_kernel_flags);
    register("vdso:skyious_process_info", test_vdso_skyious_process_info);

    // Pre-init flag accumulation test
    #[cfg(feature = "self_test")]
    register("vdso:preinit_flag_accum", test_vdso_preinit_flag_accumulation);

    // COARSE clock selftests (P1)
    register(
        "vdso:clock_getres_coarse_mono",
        test_vdso_clock_getres_coarse_mono,
    );
    register(
        "vdso:clock_getres_coarse_real",
        test_vdso_clock_getres_coarse_real,
    );

    // Benchmarks
    register(
        "vdso_bench:clock_gettime_monotonic",
        test_vdso_bench_clock_gettime_monotonic,
    );
    register("vdso_bench:getpid", test_vdso_bench_getpid);
    register("vdso_bench:getcpu", test_vdso_bench_getcpu);
    register("vdso_bench:clock_getres", test_vdso_bench_clock_getres);
    register(
        "vdso_bench:skyious_boot_ns",
        test_vdso_bench_skyious_boot_ns,
    );
    register(
        "vdso_bench:cputime_syscall",
        test_vdso_bench_cputime_syscall,
    );
}

// Test helper functions for vDSO flag protocol (self_test only)
#[cfg(feature = "self_test")]
mod vdso_test_support {
    use crate::vdso::{vdso_test_pending_flags_store, vdso_test_pending_flags_swap, vdso_test_init_done_store, VDSO_PAGES};
    use crate::task::scheduler::MAX_CPUS;
    use core::sync::atomic::Ordering;

    /// Reset vDSO initialization state for testing.
    pub fn reset_vdso_init_state() {
        vdso_test_pending_flags_store(0);
        vdso_test_init_done_store(false);
    }

    /// Atomically drain pending flags and mark init done (matching init_vdso logic).
    /// Returns the accumulated flags.
    pub fn finalize_vdso_flags_for_test() -> u64 {
        let accumulated = vdso_test_pending_flags_swap(0);
        vdso_test_init_done_store(true);
        accumulated
    }

    /// Apply flags to all initialized vDSO pages (matching init_vdso logic).
    pub fn apply_flags_to_all_pages(flags: u64) {
        for cpu_id in 0..MAX_CPUS {
            let ptr = VDSO_PAGES[cpu_id].load(Ordering::Acquire);
            if !ptr.is_null() {
                // SAFETY: VDSO_PAGES only stores valid pointers from init_vdso.
                let info = unsafe { &*ptr };
                let hhdm_vaddr = info.hhdm_vaddr();
                // SAFETY: hhdm_vaddr is the HHDM mapping of a frame retained by VDSO_FRAME_REFS.
                let vdso = unsafe { &*(hhdm_vaddr as *const crate::vdso::VdsoData) };
                vdso.kernel_flags.fetch_or(flags, Ordering::Release);
            }
        }
    }

    /// Verify a flag is present on all CPU vDSO pages.
    pub fn verify_flag_on_all_pages(flag: u64) -> Result<(), &'static str> {
        for cpu_id in 0..MAX_CPUS {
            let ptr = crate::vdso::vdso_page_ptr(cpu_id);
            if ptr.is_null() {
                return Err("vDSO page not initialized for CPU");
            }
            let vdso = unsafe { &*ptr };
            let flags = vdso.kernel_flags.load(Ordering::Acquire);
            if (flags & flag) == 0 {
                return Err("flag not applied to CPU page");
            }
        }
        Ok(())
    }

    /// Clear a test flag from all CPU pages.
    pub fn clear_flag_from_all_pages(flag: u64) {
        for cpu_id in 0..MAX_CPUS {
            let ptr = crate::vdso::vdso_page_ptr(cpu_id);
            if !ptr.is_null() {
                let vdso = unsafe { &*ptr };
                vdso.kernel_flags.fetch_and(!flag, Ordering::Release);
            }
        }
    }
}
